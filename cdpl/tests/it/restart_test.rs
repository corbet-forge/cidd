//! The restart as a state and an action.

use std::fs;
use std::path::Path;

use nixdeploy::receive::restart::{self, RestartOutcome, RestartPhase};
use nixdeploy::{Outcome, Stage};

use crate::pipeline_test::{Fixture, TestEnv, NEW_PATH, OLD_PATH};
use crate::safety_test::patch_config;

/// A converged machine whose new system has another kernel than the booted old one.
struct Machine {
    fixture: Fixture,
    config: std::path::PathBuf,
    env: TestEnv,
}

impl Machine {
    fn new(tag: &str) -> Machine {
        let fixture = Fixture::new(tag, None);
        let config = fixture.config(Some(10_000), None, false);
        let dir = fixture.dir.display().to_string();
        patch_config(&config, |doc| {
            doc["restart"] = serde_json::json!({
                "command": format!("touch {dir}/restarted"),
                "armed": format!("test ! -e {dir}/unarmed"),
                "gate": format!("test ! -e {dir}/closed"),
                "confirmed": format!("test ! -e {dir}/unconfirmed"),
            });
        });
        let env = fixture.env(None);
        env.kernels.borrow_mut().insert(NEW_PATH.to_string(), 2);
        Machine {
            fixture,
            config,
            env,
        }
    }

    fn receive(&self) -> Outcome {
        nixdeploy::receive::run_with(&self.config, &self.env)
    }

    fn restart(&self) -> RestartOutcome {
        restart::run_with(&self.config, &self.env)
    }

    fn phase(&self) -> Option<RestartPhase> {
        let cfg = nixdeploy::receive::load_config(&self.config).unwrap();
        restart::load(&cfg).unwrap().phase
    }

    fn file(&self, name: &str) -> std::path::PathBuf {
        self.fixture.dir.join(name)
    }

    /// The machine comes up again, running `system`.
    fn boot(&mut self, id: &str, system: &str) {
        self.env.boot_id = id.to_string();
        *self.env.booted.borrow_mut() = system.to_string();
        fs::write(&self.fixture.state, system).unwrap();
    }
}

fn exists(path: &Path) -> bool {
    path.exists()
}

#[test]
fn a_new_kernel_is_owed_a_restart_sent_and_then_verified() {
    let mut machine = Machine::new("restart-good");
    assert!(matches!(machine.receive(), Outcome::Converged { .. }));
    assert_eq!(machine.phase(), Some(RestartPhase::RestartRequired));

    assert_eq!(
        machine.restart(),
        RestartOutcome::Sent {
            system: NEW_PATH.to_string()
        }
    );
    assert!(exists(&machine.file("restarted")));
    assert_eq!(machine.phase(), Some(RestartPhase::RestartSent));

    machine.boot("second", NEW_PATH);
    fs::write(machine.file("unconfirmed"), "").unwrap();
    machine.receive();
    assert_eq!(
        machine.phase(),
        Some(RestartPhase::RestartSent),
        "a boot that may still fall back is not verified"
    );
    fs::remove_file(machine.file("unconfirmed")).unwrap();
    machine.receive();
    assert_eq!(machine.phase(), Some(RestartPhase::StartVerified));
    assert_eq!(machine.restart(), RestartOutcome::NotNeeded);
}

#[test]
fn a_start_that_fell_back_pins_the_target_and_its_kernel_is_not_tried_again() {
    let mut machine = Machine::new("restart-failed");
    machine.receive();
    machine.restart();
    fs::remove_file(machine.file("restarted")).unwrap();

    machine.boot("second", OLD_PATH);
    assert!(matches!(
        machine.receive(),
        Outcome::Failed {
            stage: Stage::RejectedTarget,
            ..
        }
    ));
    assert_eq!(
        machine.fixture.current_path(),
        OLD_PATH,
        "not switched to it again"
    );
    assert_eq!(machine.phase(), Some(RestartPhase::StartFailed));

    // Even with the pin lifted by hand, that kernel is not restarted into again.
    fs::remove_file(
        nixdeploy::receive::load_config(&machine.config)
            .unwrap()
            .state_directory
            .join("rejected-target-nixos.json"),
    )
    .unwrap();
    machine.receive();
    assert_eq!(machine.phase(), Some(RestartPhase::StartFailed));
    match machine.restart() {
        RestartOutcome::Waiting { reason } => assert!(reason.contains("did not start"), "{reason}"),
        other => panic!("want Waiting, got {other:?}"),
    }
    assert!(!exists(&machine.file("restarted")));
}

#[test]
fn nothing_armed_or_a_closed_gate_means_no_restart_and_it_says_why() {
    let machine = Machine::new("restart-refused");
    machine.receive();
    for (file, word) in [("unarmed", "armed"), ("closed", "gate")] {
        fs::write(machine.file(file), "").unwrap();
        match machine.restart() {
            RestartOutcome::Waiting { reason } => assert!(reason.contains(word), "{reason}"),
            other => panic!("want Waiting, got {other:?}"),
        }
        assert_eq!(machine.phase(), Some(RestartPhase::RestartRequired));
        fs::remove_file(machine.file(file)).unwrap();
    }
    assert!(!exists(&machine.file("restarted")));
}

#[test]
fn a_system_that_has_not_passed_its_gate_is_not_restarted_into() {
    let machine = Machine::new("restart-unjudged");
    // Switched by hand: no run of this receiver has judged it.
    fs::write(&machine.fixture.state, NEW_PATH).unwrap();
    match machine.restart() {
        RestartOutcome::Waiting { reason } => assert!(reason.contains("health gate"), "{reason}"),
        other => panic!("want Waiting, got {other:?}"),
    }
}

#[test]
fn a_failing_restart_command_leaves_the_restart_owed() {
    let machine = Machine::new("restart-command");
    machine.receive();
    patch_config(&machine.config, |doc| {
        doc["restart"]["command"] = "false".into();
    });
    machine.receive();
    assert!(matches!(machine.restart(), RestartOutcome::Failed { .. }));
    assert_eq!(machine.phase(), Some(RestartPhase::RestartRequired));
}

#[test]
fn a_target_that_needs_a_restart_to_be_reached_is_held_not_pinned() {
    let machine = Machine::new("restart-inhibited");
    patch_config(&machine.config, |doc| {
        doc["activation"]["inhibited"] = "false".into();
    });
    assert!(matches!(machine.receive(), Outcome::Held { .. }));
    assert_eq!(machine.fixture.current_path(), OLD_PATH);
}
