//! The restart as a state and an action.

use std::fs;
use std::path::Path;

use nixdeploy::receive::restart::{self, RestartOutcome, RestartPhase};
use nixdeploy::{HeldReason, Outcome, Stage};

use crate::pipeline_test::{republish, sh, Fixture, TestEnv, NEW_PATH, OLD_PATH};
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

/// The target cannot be switched to live; installing it for the next boot is logged.
fn inhibit(machine: &Machine, code: u8) {
    let dir = machine.fixture.dir.display().to_string();
    patch_config(&machine.config, |doc| {
        doc["activation"]["inhibited"] = sh(&format!("exit {code}")).into();
        doc["activation"]["installForBoot"] = sh(&format!("echo $0 >>{dir}/installed")).into();
    });
}

fn installs(machine: &Machine) -> Vec<String> {
    fs::read_to_string(machine.file("installed"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

const WAITING: Outcome = Outcome::Held {
    units: Vec::new(),
    reason: HeldReason::RestartRequired,
};

#[test]
fn equal_inhibitors_switch_live() {
    let machine = Machine::new("inhibit-equal");
    inhibit(&machine, 0);
    assert!(matches!(machine.receive(), Outcome::Converged { .. }));
    assert!(installs(&machine).is_empty());
}

#[test]
fn changed_inhibitors_install_for_the_next_boot_once() {
    let machine = Machine::new("inhibit-changed");
    machine.env.kernels.borrow_mut().remove(NEW_PATH);
    inhibit(&machine, 10);
    assert_eq!(machine.receive(), WAITING);
    assert_eq!(machine.receive(), WAITING);
    assert_eq!(installs(&machine), vec![NEW_PATH.to_string()], "once");
    assert_eq!(machine.fixture.current_path(), OLD_PATH);
    assert_eq!(machine.phase(), Some(RestartPhase::RestartRequired));

    // Same kernel: a restart is owed for the inhibitors alone, but never over a system that has
    // not passed this receiver's gate.
    assert!(matches!(machine.restart(), RestartOutcome::Waiting { .. }));
}

/// The record a machine has when the update arrives: its running system passed the gate.
fn converged_on_old(machine: &Machine) {
    let state = nixdeploy::receive::load_config(&machine.config)
        .unwrap()
        .state_directory;
    fs::create_dir_all(&state).unwrap();
    fs::write(
        state.join("converged-nixos.json"),
        serde_json::json!({"version": 1, "plane": "nixos", "target": OLD_PATH, "recordedAt": 1})
            .to_string(),
    )
    .unwrap();
}

#[test]
fn a_new_kernel_and_changed_inhibitors_in_one_target_take_one_restart() {
    let mut machine = Machine::new("inhibit-and-kernel");
    inhibit(&machine, 10);
    converged_on_old(&machine);
    assert_eq!(machine.receive(), WAITING);
    assert_eq!(machine.fixture.current_path(), OLD_PATH, "no live switch");
    assert!(matches!(machine.restart(), RestartOutcome::Sent { .. }));
    machine.boot("second", NEW_PATH);
    machine.receive();
    assert_eq!(machine.phase(), Some(RestartPhase::StartVerified));
    assert_eq!(machine.restart(), RestartOutcome::NotNeeded);
}

#[test]
fn the_restart_into_an_installed_target_is_verified() {
    let mut machine = Machine::new("inhibit-verified");
    machine.env.kernels.borrow_mut().remove(NEW_PATH);
    inhibit(&machine, 10);
    converged_on_old(&machine);
    assert_eq!(machine.receive(), WAITING);
    assert_eq!(
        machine.restart(),
        RestartOutcome::Sent {
            system: NEW_PATH.to_string()
        }
    );
    machine.boot("second", NEW_PATH);
    machine.receive();
    assert_eq!(machine.phase(), Some(RestartPhase::StartVerified));
}

#[test]
fn an_installed_target_that_does_not_boot_is_pinned_and_its_running_kernel_is_not_blamed() {
    let mut machine = Machine::new("inhibit-failed");
    machine.env.kernels.borrow_mut().remove(NEW_PATH);
    inhibit(&machine, 10);
    machine.receive();
    // A person restarted, and the machine came up with the old system.
    machine.boot("second", OLD_PATH);
    assert!(matches!(
        machine.receive(),
        Outcome::Failed {
            stage: Stage::RejectedTarget,
            ..
        }
    ));
    let cfg = nixdeploy::receive::load_config(&machine.config).unwrap();
    assert!(restart::load(&cfg).unwrap().failed_kernels.is_empty());
}

#[test]
fn inhibitors_that_cannot_be_compared_are_an_error_and_nothing_changes() {
    let machine = Machine::new("inhibit-unreadable");
    for code in [1, 2, 127] {
        inhibit(&machine, code);
        assert!(matches!(
            machine.receive(),
            Outcome::Failed {
                stage: Stage::Compatibility,
                ..
            }
        ));
    }
    assert!(installs(&machine).is_empty());
    assert_eq!(machine.fixture.current_path(), OLD_PATH);
    assert_eq!(machine.phase(), None);
}

#[test]
fn a_machine_that_never_restarts_itself_reports_the_waiting_target() {
    let mut machine = Machine::new("inhibit-no-restart");
    patch_config(&machine.config, |doc| {
        doc.as_object_mut().unwrap().remove("restart");
    });
    inhibit(&machine, 10);
    assert_eq!(machine.receive(), WAITING);
    assert_eq!(machine.phase(), Some(RestartPhase::RestartRequired));
    machine.boot("second", NEW_PATH);
    assert!(matches!(machine.receive(), Outcome::AlreadyCurrent { .. }));
    assert_eq!(machine.phase(), Some(RestartPhase::StartVerified));
}

const NEWER: &str = "/nix/store/22222222222222222222222222222222-system-newer";

fn publish_next(machine: &mut Machine, target: &str) {
    machine.env.present.insert(target.to_string());
    republish(&machine.fixture.dir, &machine.fixture.manifest, target);
}

/// NEW waits installed, then `NEWER` is published: `inhibited` answers `code` for it, and the
/// command under `failing` fails for it.
fn installed_then_newer(tag: &str, code: u8, failing: &str) -> Machine {
    let mut machine = Machine::new(tag);
    inhibit(&machine, 10);
    converged_on_old(&machine);
    assert_eq!(machine.receive(), WAITING);
    let state = machine.fixture.state.display().to_string();
    patch_config(&machine.config, |doc| {
        doc["retryFailedActivation"] = false.into();
        doc["activation"]["inhibited"] =
            sh(&format!("case $0 in *newer) exit {code};; esac; exit 10")).into();
        doc["activation"][failing] = sh(&format!(
            "case $0 in *newer) exit 1;; esac; printf %s $0 >{state}"
        ))
        .into();
    });
    publish_next(&mut machine, NEWER);
    machine
}

fn nothing_is_blamed_on_the_installed_one(machine: &Machine) {
    assert_eq!(machine.restart(), RestartOutcome::NotNeeded);
    let cfg = nixdeploy::receive::load_config(&machine.config).unwrap();
    assert!(restart::load(&cfg).unwrap().failed_kernels.is_empty());
    let pin = fs::read_to_string(cfg.state_directory.join("rejected-target-nixos.json"))
        .unwrap_or_default();
    assert!(!pin.contains(NEW_PATH), "{pin}");
}

#[test]
fn a_failed_switch_after_an_install_leaves_nothing_installed() {
    let machine = installed_then_newer("lost-by-switch", 0, "activate");
    assert!(matches!(machine.receive(), Outcome::Failed { .. }));
    nothing_is_blamed_on_the_installed_one(&machine);
}

#[test]
fn a_failed_install_after_an_install_leaves_nothing_installed() {
    let machine = installed_then_newer("lost-by-install", 10, "installForBoot");
    assert!(matches!(machine.receive(), Outcome::Failed { .. }));
    nothing_is_blamed_on_the_installed_one(&machine);
}

#[test]
fn an_installed_target_the_publication_dropped_is_not_restarted_into() {
    let machine = installed_then_newer("withdrawn", 0, "activate");
    patch_config(&machine.config, |doc| {
        doc["holdWhile"] = "false".into();
    });
    assert!(matches!(machine.receive(), Outcome::Held { .. }));
    match machine.restart() {
        RestartOutcome::Waiting { reason } => assert!(reason.contains("no longer"), "{reason}"),
        other => panic!("want Waiting, got {other:?}"),
    }
}

#[test]
fn a_power_cut_before_the_declared_hour_is_judged_too() {
    let mut machine = Machine::new("cut-before-hour");
    fs::write(machine.file("unarmed"), "").unwrap();
    machine.receive();
    assert!(matches!(machine.restart(), RestartOutcome::Waiting { .. }));
    machine.boot("second", OLD_PATH);
    assert!(matches!(
        machine.receive(),
        Outcome::Failed {
            stage: Stage::RejectedTarget,
            ..
        }
    ));
    assert_eq!(machine.phase(), Some(RestartPhase::StartFailed));
}

#[test]
fn another_system_with_the_same_kernel_is_not_an_arrival() {
    let mut machine = Machine::new("menu-choice");
    machine.receive();
    machine.restart();
    machine
        .env
        .kernels
        .borrow_mut()
        .insert(NEWER.to_string(), 2);
    machine.boot("second", NEWER);
    machine.receive();
    assert_eq!(machine.phase(), Some(RestartPhase::StartFailed));
    assert_eq!(machine.fixture.current_path(), NEWER);
}

#[test]
fn a_failed_start_is_cleared_when_the_publication_goes_back() {
    let mut machine = Machine::new("failed-then-back");
    machine.receive();
    machine.restart();
    machine.boot("second", OLD_PATH);
    machine.receive();
    assert_eq!(machine.phase(), Some(RestartPhase::StartFailed));
    republish(&machine.fixture.dir, &machine.fixture.manifest, OLD_PATH);
    assert!(matches!(machine.receive(), Outcome::AlreadyCurrent { .. }));
    assert_eq!(machine.phase(), None);
    assert_eq!(
        pinned(&machine).as_deref(),
        Some(NEW_PATH),
        "nothing new has arrived: what did not start stays refused"
    );
}

/// A power cut starts the new system, it does not become healthy, and its deadline brings the old
/// one back: the first arrival must not have closed the account.
fn arrives_unconfirmed_then_falls_back(machine: &mut Machine) {
    machine.boot("second", NEW_PATH);
    fs::write(machine.file("unconfirmed"), "").unwrap();
    machine.receive();
    assert_eq!(machine.phase(), Some(RestartPhase::RestartRequired));
    machine.boot("third", OLD_PATH);
    assert!(matches!(
        machine.receive(),
        Outcome::Failed {
            stage: Stage::RejectedTarget,
            ..
        }
    ));
    assert_eq!(machine.phase(), Some(RestartPhase::StartFailed));
    assert_eq!(machine.fixture.current_path(), OLD_PATH);
}

#[test]
fn an_unsent_start_that_is_never_confirmed_and_falls_back_is_judged() {
    let mut machine = Machine::new("unsent-unconfirmed");
    machine.receive();
    arrives_unconfirmed_then_falls_back(&mut machine);
}

#[test]
fn an_unsent_start_of_an_installed_target_that_falls_back_is_judged() {
    let mut machine = Machine::new("unsent-installed");
    inhibit(&machine, 10);
    converged_on_old(&machine);
    assert_eq!(machine.receive(), WAITING);
    arrives_unconfirmed_then_falls_back(&mut machine);
}

#[test]
fn an_unsent_start_is_verified_like_a_sent_one() {
    let mut machine = Machine::new("unsent-good");
    machine.receive();
    machine.boot("second", NEW_PATH);
    assert_eq!(machine.restart(), RestartOutcome::NotNeeded);
    machine.receive();
    assert_eq!(machine.phase(), Some(RestartPhase::StartVerified));
}

#[test]
fn a_failed_start_is_cleared_on_a_machine_that_never_restarts_itself() {
    let mut machine = Machine::new("failed-then-back-no-restart");
    patch_config(&machine.config, |doc| {
        doc.as_object_mut().unwrap().remove("restart");
    });
    inhibit(&machine, 10);
    assert_eq!(machine.receive(), WAITING);
    machine.boot("second", OLD_PATH);
    machine.receive();
    assert_eq!(machine.phase(), Some(RestartPhase::StartFailed));
    republish(&machine.fixture.dir, &machine.fixture.manifest, OLD_PATH);
    assert!(matches!(machine.receive(), Outcome::AlreadyCurrent { .. }));
    assert_eq!(machine.phase(), None);
}

#[test]
fn a_restart_that_did_not_happen_keeps_the_age_of_the_debt() {
    let machine = Machine::new("sent-not-happened");
    machine.receive();
    assert!(matches!(machine.restart(), RestartOutcome::Sent { .. }));
    let cfg = nixdeploy::receive::load_config(&machine.config).unwrap();
    let path = cfg.state_directory.join("restart-nixos.json");
    let mut state: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["since"] = 5.into();
    fs::write(&path, state.to_string()).unwrap();
    // Still the same boot: the machine did not go down.
    fs::write(machine.file("closed"), "").unwrap();
    assert!(matches!(machine.restart(), RestartOutcome::Waiting { .. }));
    assert_eq!(restart::load(&cfg).unwrap().since, 5);
}

/// The target this plane refuses.
fn pinned(machine: &Machine) -> Option<String> {
    let cfg = nixdeploy::receive::load_config(&machine.config).unwrap();
    let pin = fs::read(cfg.state_directory.join("rejected-target-nixos.json")).ok()?;
    let pin: serde_json::Value = serde_json::from_slice(&pin).unwrap();
    Some(pin["target"].as_str().unwrap().to_string())
}

fn record(machine: &Machine) -> restart::RestartState {
    restart::load(&nixdeploy::receive::load_config(&machine.config).unwrap()).unwrap()
}

#[test]
fn a_target_that_arrived_through_a_restart_lifts_the_pin_of_an_older_one() {
    let mut machine = Machine::new("pin-lifted-by-a-start");
    converged_on_old(&machine);
    let gates = machine.file("gates");
    let ill = machine.file("ill");
    let state = machine.fixture.state.display().to_string();
    patch_config(&machine.config, |doc| {
        doc["healthGate"] = serde_json::json!([sh(&format!(
            "test ! -e {} && printf x >>{}",
            ill.display(),
            gates.display()
        ))]);
        doc["retryFailedActivation"] = false.into();
        doc["activation"]["activate"] = "false".into();
        doc["activation"]["rollback"] = sh(&format!("printf %s $0 >{state}")).into();
    });
    assert!(matches!(machine.receive(), Outcome::Failed { .. }));
    assert_eq!(pinned(&machine).as_deref(), Some(NEW_PATH));

    inhibit(&machine, 10);
    publish_next(&mut machine, NEWER);
    assert_eq!(machine.receive(), WAITING);
    assert!(matches!(machine.restart(), RestartOutcome::Sent { .. }));
    machine.boot("second", NEWER);
    fs::write(&ill, "").unwrap();
    assert!(matches!(machine.receive(), Outcome::Failed { .. }));
    assert_eq!(pinned(&machine).as_deref(), Some(NEW_PATH), "not yet");
    fs::remove_file(&ill).unwrap();
    for _ in 0..4 {
        assert!(matches!(machine.receive(), Outcome::AlreadyCurrent { .. }));
    }
    assert_eq!(pinned(&machine), None);
    assert_eq!(
        fs::read_to_string(&gates).unwrap(),
        "x",
        "judged once, then the check stands"
    );
}

#[test]
fn an_install_that_keeps_failing_is_pinned_and_not_tried_again() {
    for (retry, tries) in [(true, "xx"), (false, "x")] {
        let mut machine = Machine::new(&format!("install-fails-{retry}"));
        converged_on_old(&machine);
        inhibit(&machine, 10);
        let log = machine.file("tries");
        patch_config(&machine.config, |doc| {
            doc["retryFailedActivation"] = retry.into();
            doc["activation"]["installForBoot"] =
                sh(&format!("printf x >>{}; exit 1", log.display())).into();
        });
        match machine.receive() {
            Outcome::Failed {
                stage: Stage::Activate,
                detail,
            } => assert!(detail.contains("will not be installed again"), "{detail}"),
            other => panic!("want the failed install, got {other:?}"),
        }
        for _ in 0..3 {
            assert!(matches!(
                machine.receive(),
                Outcome::Failed {
                    stage: Stage::RejectedTarget,
                    ..
                }
            ));
        }
        assert_eq!(fs::read_to_string(&log).unwrap(), tries);
        assert_eq!(pinned(&machine).as_deref(), Some(NEW_PATH));
        assert_eq!(machine.fixture.current_path(), OLD_PATH);
        assert_eq!(machine.restart(), RestartOutcome::NotNeeded);

        // The next target is taken as ever.
        inhibit(&machine, 10);
        publish_next(&mut machine, NEWER);
        assert_eq!(machine.receive(), WAITING);
        assert_eq!(installs(&machine), vec![NEWER.to_string()]);
    }
}

#[test]
fn an_install_that_works_at_the_second_try_is_not_pinned() {
    let machine = Machine::new("install-second-try");
    converged_on_old(&machine);
    inhibit(&machine, 10);
    let dir = machine.fixture.dir.display().to_string();
    patch_config(&machine.config, |doc| {
        doc["activation"]["installForBoot"] = sh(&format!(
            "test -e {dir}/failed-once || {{ touch {dir}/failed-once; exit 1; }}; echo $0 >>{dir}/installed"
        ))
        .into();
    });
    assert_eq!(machine.receive(), WAITING);
    assert_eq!(installs(&machine), vec![NEW_PATH.to_string()]);
    assert_eq!(pinned(&machine), None);
}

/// NEW waits installed, the publication returns to the running system, and that one can not be made
/// the next boot again: nobody knows then which of the two the loader holds.
fn put_back_failed(tag: &str) -> Machine {
    let machine = Machine::new(tag);
    inhibit(&machine, 10);
    converged_on_old(&machine);
    assert_eq!(machine.receive(), WAITING);
    patch_config(&machine.config, |doc| {
        doc["activation"]["installForBoot"] = "false".into();
    });
    republish(&machine.fixture.dir, &machine.fixture.manifest, OLD_PATH);
    not_put_back(&machine);
    machine
}

fn not_put_back(machine: &Machine) {
    match machine.receive() {
        Outcome::Failed {
            stage: Stage::Activate,
            detail,
        } => assert!(detail.contains("next boot again"), "{detail}"),
        other => panic!("want the failed put-back, got {other:?}"),
    }
}

#[test]
fn a_failed_put_back_blames_nobody_and_is_tried_until_it_works() {
    let mut machine = put_back_failed("put-back-fails");
    match machine.restart() {
        RestartOutcome::Waiting { reason } => assert!(reason.contains("no longer"), "{reason}"),
        other => panic!("want Waiting, got {other:?}"),
    }
    machine.boot("second", OLD_PATH);
    not_put_back(&machine);
    assert_eq!(pinned(&machine), None);
    assert!(record(&machine).failed_kernels.is_empty());

    inhibit(&machine, 10);
    assert!(matches!(machine.receive(), Outcome::AlreadyCurrent { .. }));
    assert_eq!(installs(&machine), vec![NEW_PATH, OLD_PATH]);
    assert!(!record(&machine).installed);
    assert_eq!(machine.phase(), None);
}

#[test]
fn after_a_failed_put_back_the_target_counts_as_not_installed() {
    let machine = put_back_failed("put-back-then-again");
    inhibit(&machine, 10);
    republish(&machine.fixture.dir, &machine.fixture.manifest, NEW_PATH);
    let hold = |command: serde_json::Value| {
        patch_config(&machine.config, |doc| doc["holdWhile"] = command);
    };
    hold("false".into());
    assert!(matches!(machine.receive(), Outcome::Held { .. }));
    assert!(matches!(machine.restart(), RestartOutcome::Waiting { .. }));
    hold("true".into());
    assert_eq!(machine.receive(), WAITING);
    assert_eq!(installs(&machine), vec![NEW_PATH, NEW_PATH]);
    assert_eq!(machine.phase(), Some(RestartPhase::RestartRequired));
}

#[test]
fn a_kernel_that_failed_once_and_runs_now_is_no_longer_a_failed_one() {
    let mut machine = Machine::new("listed-kernel-runs");
    machine.receive();
    machine.restart();
    machine.boot("second", OLD_PATH);
    machine.receive();
    machine
        .env
        .kernels
        .borrow_mut()
        .insert(NEWER.to_string(), 2);
    publish_next(&mut machine, NEWER);
    assert!(matches!(machine.receive(), Outcome::Converged { .. }));
    assert_eq!(machine.phase(), Some(RestartPhase::StartFailed));

    // Somebody restarts it, and it is fine.
    machine.boot("third", NEWER);
    fs::write(machine.file("unconfirmed"), "").unwrap();
    machine.receive();
    assert_eq!(
        machine.phase(),
        Some(RestartPhase::StartFailed),
        "it may still fall back"
    );
    fs::remove_file(machine.file("unconfirmed")).unwrap();
    machine.receive();
    assert_eq!(machine.phase(), None);
    assert!(record(&machine).failed_kernels.is_empty());
}

/// The kernel of NEW did not start here. Then NEWER is published, with that kernel.
fn a_failed_kernel_is_published_again(tag: &str, restart: serde_json::Value) -> Machine {
    let mut machine = Machine::new(tag);
    patch_config(&machine.config, |doc| doc["restart"] = restart);
    converged_on_old(&machine);
    inhibit(&machine, 10);
    assert_eq!(machine.receive(), WAITING);
    machine.boot("second", OLD_PATH);
    machine.receive();
    assert_eq!(pinned(&machine).as_deref(), Some(NEW_PATH));
    assert_eq!(record(&machine).failed_kernels.len(), 1);
    machine
        .env
        .kernels
        .borrow_mut()
        .insert(NEWER.to_string(), 2);
    publish_next(&mut machine, NEWER);
    machine
}

#[test]
fn without_a_way_back_a_kernel_that_failed_here_is_not_taken_again() {
    let no_counting = serde_json::json!({"command": "true", "armed": "true"});
    for (restart, tag) in [(serde_json::Value::Null, "never"), (no_counting, "armed")] {
        for code in [0, 10] {
            let mut machine = a_failed_kernel_is_published_again(
                &format!("failed-kernel-{tag}-{code}"),
                restart.clone(),
            );
            inhibit(&machine, code);
            for _ in 0..3 {
                match machine.receive() {
                    Outcome::Failed {
                        stage: Stage::Compatibility,
                        detail,
                    } => assert!(detail.contains("did not start here before"), "{detail}"),
                    other => panic!("want the refusal, got {other:?}"),
                }
            }
            assert_eq!(machine.fixture.current_path(), OLD_PATH);
            assert_eq!(installs(&machine), vec![NEW_PATH, OLD_PATH], "OLD is kept");
            assert_eq!(pinned(&machine).as_deref(), Some(NEW_PATH), "not pinned");
            let state = record(&machine);
            assert_eq!(state.phase, Some(RestartPhase::StartFailed));
            assert_eq!(state.system, NEWER);
            assert!(state.reason.unwrap().contains("no boot counting"));

            // The same target with another kernel ends it.
            machine
                .env
                .kernels
                .borrow_mut()
                .insert(NEWER.to_string(), 3);
            if code == 10 {
                assert_eq!(machine.receive(), WAITING);
                machine.boot("third", NEWER);
                assert!(matches!(machine.receive(), Outcome::AlreadyCurrent { .. }));
            } else {
                assert!(matches!(machine.receive(), Outcome::Converged { .. }));
            }
            assert_ne!(machine.phase(), Some(RestartPhase::StartFailed));
            assert!(!record(&machine)
                .reason
                .is_some_and(|reason| reason.contains("no boot counting")));
        }
    }
}

#[test]
fn a_failed_kernel_that_was_started_by_hand_is_taken_again_and_leaves_the_list() {
    let no_counting = serde_json::json!({"command": "true", "armed": "true"});
    let refused = |outcome: &Outcome| {
        matches!(outcome, Outcome::Failed { stage: Stage::Compatibility, detail }
            if detail.contains("did not start here before"))
    };
    for (restart, tag) in [(serde_json::Value::Null, "never"), (no_counting, "armed")] {
        for code in [0, 10] {
            let tag = format!("failed-kernel-by-hand-{tag}-{code}");
            let mut machine = a_failed_kernel_is_published_again(&tag, restart.clone());
            machine.env.present.insert(NEW_PATH.to_string());

            // It runs, but no run passes: the kernel stays on the list.
            machine.boot("third", NEW_PATH);
            inhibit(&machine, 1);
            let outcome = machine.receive();
            assert!(matches!(outcome, Outcome::Failed { .. }), "{tag}");
            assert!(!refused(&outcome), "{tag}: {outcome:?}");
            assert_eq!(record(&machine).failed_kernels.len(), 1, "{tag}");

            // Another kernel runs again: refused as before.
            machine.boot("fourth", OLD_PATH);
            inhibit(&machine, code);
            let outcome = machine.receive();
            assert!(refused(&outcome), "{tag}: {outcome:?}");
            assert_eq!(installs(&machine), vec![NEW_PATH, OLD_PATH], "{tag}");

            machine.boot("fifth", NEW_PATH);
            if code == 10 {
                assert_eq!(machine.receive(), WAITING, "{tag}");
                assert_eq!(installs(&machine), vec![NEW_PATH, OLD_PATH, NEWER], "{tag}");
                machine.boot("sixth", NEWER);
                assert!(matches!(machine.receive(), Outcome::AlreadyCurrent { .. }));
            } else {
                let outcome = machine.receive();
                assert!(
                    matches!(outcome, Outcome::Converged { .. }),
                    "{tag}: {outcome:?}"
                );
            }
            assert_eq!(machine.fixture.current_path(), NEWER, "{tag}");
            assert!(record(&machine).failed_kernels.is_empty(), "{tag}");
            let phase = machine.phase();
            assert!(
                matches!(phase, None | Some(RestartPhase::StartVerified)),
                "{tag}: {phase:?}"
            );
        }
    }
}

#[test]
fn with_boot_counting_a_kernel_that_failed_here_is_still_installed() {
    let counting = serde_json::json!({"command": "true", "armed": "true", "confirmed": "true"});
    let machine = a_failed_kernel_is_published_again("failed-kernel-counting", counting);
    assert_eq!(machine.receive(), WAITING);
    assert_eq!(installs(&machine), vec![NEW_PATH, NEWER]);
}

/// OLD ran, NEW was to start next (installed for it: 10, switched to live: 0), somebody chose OLD.
fn chosen_by_hand(tag: &str, code: u8, restart: serde_json::Value) -> Machine {
    let mut machine = Machine::new(tag);
    patch_config(&machine.config, |doc| doc["restart"] = restart);
    machine.env.present.insert(NEW_PATH.to_string());
    converged_on_old(&machine);
    inhibit(&machine, code);
    machine.receive();
    assert_eq!(machine.phase(), Some(RestartPhase::RestartRequired));
    machine.boot("second", OLD_PATH);
    machine
}

/// The systems written to the loader after NEW was.
fn kept(machine: &Machine) -> Vec<String> {
    let mut all = installs(machine);
    all.retain(|system| system != NEW_PATH);
    all
}

#[test]
fn the_system_chosen_by_hand_becomes_the_next_boot_once_it_passed_its_gate() {
    for code in [0, 10] {
        let mut machine = chosen_by_hand(&format!("kept-{code}"), code, serde_json::Value::Null);
        machine.receive();
        assert_eq!(pinned(&machine).as_deref(), Some(NEW_PATH), "{code}");
        assert_eq!(kept(&machine), vec![OLD_PATH], "{code}");
        assert_eq!(record(&machine).loader_holds, None, "{code}");
        assert_eq!(machine.phase(), Some(RestartPhase::StartFailed), "{code}");

        // Written once, and a second power cut starts it.
        machine.receive();
        machine.boot("third", OLD_PATH);
        machine.receive();
        assert_eq!(kept(&machine), vec![OLD_PATH], "{code}");
        assert_eq!(machine.fixture.current_path(), OLD_PATH, "{code}");
    }
}

#[test]
fn a_next_boot_that_cannot_be_written_is_tried_again() {
    let machine = chosen_by_hand("kept-retry", 0, serde_json::Value::Null);
    patch_config(&machine.config, |doc| {
        doc["activation"]["installForBoot"] = "false".into();
    });
    for _ in 0..2 {
        machine.receive();
        assert_eq!(record(&machine).loader_holds.as_deref(), Some(NEW_PATH));
    }
    inhibit(&machine, 0);
    machine.receive();
    assert_eq!(kept(&machine), vec![OLD_PATH]);
    assert_eq!(record(&machine).loader_holds, None);
}

#[test]
fn a_system_that_does_not_pass_or_a_closed_guard_is_not_made_the_next_boot() {
    let machine = chosen_by_hand("kept-guard", 0, serde_json::Value::Null);
    patch_config(&machine.config, |doc| {
        doc["holdWhile"] = "false".into();
    });
    machine.receive();
    assert!(kept(&machine).is_empty());

    let machine = chosen_by_hand("kept-gate", 0, serde_json::Value::Null);
    patch_config(&machine.config, |doc| {
        doc["healthGate"] = serde_json::json!(["false"]);
    });
    machine.receive();
    assert!(kept(&machine).is_empty());
    assert_eq!(record(&machine).loader_holds.as_deref(), Some(NEW_PATH));
}

#[test]
fn the_failed_system_started_after_all_or_a_newer_one_ends_the_debt_to_the_loader() {
    // Its gate is closed when OLD runs, so that the debt is still there.
    let owed = |tag: &str| {
        let machine = chosen_by_hand(tag, 0, serde_json::Value::Null);
        patch_config(&machine.config, |doc| {
            doc["holdWhile"] = "false".into();
        });
        machine.receive();
        assert_eq!(record(&machine).loader_holds.as_deref(), Some(NEW_PATH));
        machine
    };
    let mut machine = owed("kept-started");
    machine.boot("third", NEW_PATH);
    machine.receive();
    assert_eq!(record(&machine).loader_holds, None);
    assert!(kept(&machine).is_empty());

    let mut machine = owed("kept-newer");
    publish_next(&mut machine, NEWER);
    machine
        .env
        .kernels
        .borrow_mut()
        .insert(NEWER.to_string(), 3);
    patch_config(&machine.config, |doc| {
        doc["holdWhile"] = "true".into();
    });
    assert!(matches!(machine.receive(), Outcome::Converged { .. }));
    assert_eq!(record(&machine).loader_holds, None);
    assert!(kept(&machine).is_empty(), "its switch wrote the loader");
}

#[test]
fn boot_counting_needs_no_other_next_boot() {
    let counting = serde_json::json!({"command": "true", "armed": "true", "confirmed": "true"});
    let machine = chosen_by_hand("kept-counting", 0, counting);
    machine.receive();
    assert_eq!(pinned(&machine).as_deref(), Some(NEW_PATH));
    assert!(kept(&machine).is_empty());
    assert_eq!(record(&machine).loader_holds, None);
}

#[test]
fn a_new_kernel_is_a_record_on_a_machine_that_never_restarts_itself() {
    let mut machine = Machine::new("record-only");
    patch_config(&machine.config, |doc| {
        doc["restart"] = serde_json::Value::Null
    });
    inhibit(&machine, 0);
    assert!(matches!(machine.receive(), Outcome::Converged { .. }));
    assert_eq!(machine.phase(), Some(RestartPhase::RestartRequired));
    assert!(matches!(machine.receive(), Outcome::AlreadyCurrent { .. }));
    assert!(matches!(machine.restart(), RestartOutcome::Failed { .. }));

    // Back to the old kernel before any restart: nothing is owed.
    machine.env.present.insert(NEW_PATH.to_string());
    republish(&machine.fixture.dir, &machine.fixture.manifest, OLD_PATH);
    assert!(matches!(machine.receive(), Outcome::Converged { .. }));
    assert_eq!(machine.phase(), None);
    assert_eq!(record(&machine).since, 0);
    machine.boot("second", OLD_PATH);
    assert!(matches!(machine.receive(), Outcome::AlreadyCurrent { .. }));
    assert_eq!(pinned(&machine), None);
}

#[test]
fn a_plane_without_a_next_boot_of_its_own_records_nothing() {
    let machine = Machine::new("record-none");
    patch_config(&machine.config, |doc| {
        doc["restart"] = serde_json::Value::Null
    });
    assert!(matches!(machine.receive(), Outcome::Converged { .. }));
    assert!(!nixdeploy::receive::load_config(&machine.config)
        .unwrap()
        .state_directory
        .join("restart-nixos.json")
        .exists());
}
