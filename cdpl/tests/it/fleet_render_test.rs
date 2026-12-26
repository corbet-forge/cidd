//! `nixdeploy fleet-render` with the built binary: a local repository, a stand-in `nix`, no key.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

const NIX: &str = r#"#!/bin/sh
case "$1 $2" in
  "config show") exit 0 ;;
  "run .#nixidy")
    echo "nixidy $*" >> "$FAKE_LOG"
    if [ -n "$FAKE_SLEEP" ]; then : > "$FAKE_LOG.started"; sleep "$FAKE_SLEEP"; fi ;;
  "run .#render-heal") echo "heal $*" >> "$FAKE_LOG"; exit "${FAKE_HEAL:-0}" ;;
  "build --no-link") echo /fake/gnupg ;;
  *) exit 99 ;;
esac
"#;

struct Job(PathBuf);

impl Drop for Job {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Job {
    fn new(name: &str) -> Job {
        let dir = std::env::temp_dir().join(format!("fleet-render-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for sub in ["origin", "credentials", "tmp", "bin"] {
            fs::create_dir_all(dir.join(sub)).expect("dir");
        }
        let job = Job(dir);
        fs::write(job.0.join("bin/nix"), NIX).expect("nix");
        fs::set_permissions(job.0.join("bin/nix"), fs::Permissions::from_mode(0o755))
            .expect("mode");
        fs::write(job.0.join("credentials/forgejo-token"), "made-up\n").expect("token");
        fs::write(job.0.join("credentials/input-key"), "not a key\n").expect("key");
        let origin = job.0.join("origin");
        fs::write(
            origin.join("publish.sh"),
            "echo \"publish ${WORKLOADS_SIGNING_KEY_FILE##*/} ${PATH%%:*}\" >> \"$FAKE_LOG\"\n",
        )
        .expect("publish");
        fs::write(origin.join("publish-on"), "").expect("marker");
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&origin)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .expect("git");
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "-A"]);
        git(&["commit", "-qm", "render me"]);
        let head = git(&["rev-parse", "HEAD"]);
        fs::write(
            job.0.join("landed.json"),
            format!(r#"{{"sourceRevision":"{head}"}}"#),
        )
        .expect("record");
        job
    }

    fn command(&self, extra: &[(&str, &str)]) -> Command {
        let at = |name: &str| self.0.join(name).display().to_string();
        let mut command = Command::new(env!("CARGO_BIN_EXE_nixdeploy"));
        command
            .arg("fleet-render")
            .current_dir(&self.0)
            .env_clear()
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    at("bin"),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("HOME", &self.0)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("NIX_REMOTE", "daemon")
            .env("CI_PIPELINE_EVENT", "tag")
            .env("CI_MIN_AVAILABLE_MB", "1")
            .env("CI_CREDENTIALS_DIR", at("credentials"))
            .env("TMPDIR", at("tmp"))
            .env("FAKE_LOG", at("log"))
            .env("FLEET_RENDER_REPO", format!("file://{}", at("origin")))
            .env("FLEET_RENDER_ENV", "demo")
            .env("FLEET_RENDER_MARKER", "publish-on")
            .env("FLEET_RENDER_PUBLISH_SCRIPT", "publish.sh")
            .env("FLEET_FORGE_HOSTS", "git.example.invalid")
            .env("FORGEJO_GIT_USERNAME", "someone")
            .env("FLEET_INPUT_SSH_ALIAS", "input")
            .env("FLEET_INPUT_SSH_HOST", "forge.example.invalid")
            .env("FLEET_INPUT_SSH_KEY", "input-key")
            .env("FLEET_RENDER_LOCK", at("locks/render"))
            .env("FLEET_LANDED_RECORD", at("landed.json"));
        for (name, value) in extra {
            command.env(name, value);
        }
        command
    }

    fn run(&self, extra: &[(&str, &str)]) -> (Option<i32>, String) {
        said(self.command(extra).output().expect("run"))
    }

    fn log(&self) -> String {
        fs::read_to_string(self.0.join("log")).unwrap_or_default()
    }

    fn exists(&self, path: &str) -> bool {
        Path::new(&self.0).join(path).exists()
    }

    fn scratch_left(&self) -> usize {
        fs::read_dir(self.0.join("tmp")).expect("tmp").count()
    }
}

fn said(out: Output) -> (Option<i32>, String) {
    let text = [out.stdout, out.stderr].concat();
    (
        out.status.code(),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

#[test]
fn renders_publishes_and_cleans_up() {
    let job = Job::new("whole");
    let (code, out) = job.run(&[]);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("== fleet-render complete =="), "{out}");
    let log = job.log();
    assert!(
        log.contains("switch .#demo") && log.contains("--rendered --push"),
        "{log}"
    );
    assert!(
        log.contains("publish workloads-signing-key /fake/gnupg/bin"),
        "{log}"
    );
    assert!(!job.exists("credentials/input-key") && !job.exists("credentials/ssh"));
    assert!(!job.exists("locks/render") && job.scratch_left() == 0);
}

#[test]
fn a_failed_step_publishes_nothing() {
    let job = Job::new("heal");
    let (code, out) = job.run(&[("FAKE_HEAL", "5")]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("render-heal exit 5"), "{out}");
    assert!(!job.log().contains("publish"));
    assert!(!job.exists("locks/render") && job.scratch_left() == 0);
}

#[test]
fn a_refusal_releases_the_lease_and_a_missing_setting_starts_nothing() {
    let job = Job::new("refused");
    let (code, out) = job.run(&[("CI_MIN_AVAILABLE_MB", "999999999")]);
    assert_eq!(code, Some(75), "{out}");
    assert!(!job.exists("locks/render") && job.exists("credentials/input-key"));
    let (code, out) = job.run(&[("FLEET_RENDER_MARKER", "")]);
    assert_eq!(code, Some(2), "{out}");
    assert!(out.contains("FLEET_RENDER_MARKER is not set"), "{out}");
    let off_slot = [
        ("CI_PIPELINE_EVENT", "cron"),
        ("CI_PIPELINE_CREATED", "1700000000"),
    ];
    let (code, out) = job.run(&off_slot);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.starts_with("FLEET_RENDER_SKIPPED"), "{out}");
    assert_eq!(job.log(), "");
}

#[test]
fn a_termination_waits_for_the_step_and_keeps_its_directory() {
    let job = Job::new("term");
    let child = job
        .command(&[("FAKE_SLEEP", "1")])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    for _ in 0..1000 {
        if job.exists("log.started") {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    rustix::process::kill_process(
        rustix::process::Pid::from_child(&child),
        rustix::process::Signal::TERM,
    )
    .expect("signal the child");
    let (code, out) = said(child.wait_with_output().expect("wait"));
    assert_eq!(code, Some(143), "{out}");
    assert!(out.contains("retaining interrupted job scratch"), "{out}");
    assert!(!job.log().contains("heal"));
    assert!(!job.exists("locks/render") && job.exists("credentials/input-key"));
    assert_eq!(job.scratch_left(), 1);
}

#[test]
fn a_key_outside_the_credential_directory_is_refused_and_left_alone() {
    let job = Job::new("outside");
    let outside = job.0.join("outside-key");
    fs::write(&outside, "not a key\n").expect("key");
    for key in [outside.display().to_string(), "../outside-key".to_string()] {
        let (code, out) = job.run(&[("FLEET_INPUT_SSH_KEY", &key)]);
        assert_eq!(code, Some(2), "{out}");
        assert!(out.contains("below the credential directory"), "{out}");
    }
    let (code, out) = job.run(&[("FORGEJO_GIT_USERNAME", "")]);
    assert_eq!(code, Some(2), "{out}");
    assert!(out.contains("FORGEJO_GIT_USERNAME is not set"), "{out}");
    assert!(outside.exists() && !job.exists("locks/render"));
    assert_eq!(job.log(), "");
}

#[test]
fn a_termination_between_two_steps_starts_no_further_step() {
    let job = Job::new("between");
    // Asked between the render and the heal: the job asks git for its push address there.
    let path = std::env::var_os("PATH").expect("PATH");
    let git = std::env::split_paths(&path)
        .map(|dir| dir.join("git"))
        .find(|file| file.is_file())
        .expect("git");
    let stand_in = job.0.join("bin/git");
    fs::write(
        &stand_in,
        format!(
            "#!/bin/sh\ncase \"$*\" in *get-url*) kill -TERM $PPID ;; esac\nexec {} \"$@\"\n",
            git.display()
        ),
    )
    .expect("git");
    fs::set_permissions(&stand_in, fs::Permissions::from_mode(0o755)).expect("mode");
    let (code, out) = job.run(&[]);
    assert_eq!(code, Some(143), "{out}");
    let log = job.log();
    assert!(log.contains("nixidy") && !log.contains("heal"), "{log}");
    assert!(!job.exists("locks/render"));
}
