//! The command line contract of `cidd deliver` and `cidd rollback`: one mode, inputs from the job's
//! environment. Nothing here reaches a network: every case ends before the first request.

use std::process::{Command, Output};

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

const URL: &str = "ssh://git@forge.invalid:2222/owner/decl.git";

fn base(subcommand: &str) -> Command {
    base_with(subcommand, URL)
}

fn base_with(subcommand: &str, permit_repo: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cidd"));
    command
        .arg(subcommand)
        .args(["--forge", "https://forge.invalid"])
        .args(["--repo", "owner/repo"])
        .args(["--commit", COMMIT])
        .args(["--target", "site"])
        .args(["--run", "run-1"])
        .args(["--permit-repo", permit_repo])
        .env_remove("CIDD_CLOUDFLARE_TOKEN")
        .env_remove("CIDD_FORGE_TOKEN")
        .env_remove("GIT_SSH_COMMAND")
        .env_remove("GITHUB_EVENT_NAME")
        .env_remove("GITHUB_REF")
        .env_remove("CREDENTIALS_DIRECTORY");
    command
}

fn deliver() -> Command {
    let mut command = base("deliver");
    command.args(["--expect-sums", "/nonexistent/SHA256SUMS"]);
    command
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn the_operator_options_are_gone() {
    for (flag, value) in [
        ("--state-dir", "/state"),
        ("--forge-token-file", "/token"),
        ("--permit", "/permit.json"),
        ("--mode", "ci"),
    ] {
        let output = deliver().args([flag, value]).output().unwrap();
        assert!(!output.status.success(), "{flag}");
        assert!(
            stderr(&output).contains("unexpected argument"),
            "{flag}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn the_sums_of_the_release_job_are_an_option_not_a_requirement() {
    // Without --expect-sums the run is not a usage error: it goes on to read its environment.
    let output = base("deliver").output().unwrap();
    assert!(!output.status.success());
    let text = stderr(&output);
    assert!(!text.contains("--expect-sums"), "{text}");
    assert!(text.contains("GIT_SSH_COMMAND"), "{text}");
}

#[test]
fn the_declarations_repository_is_required() {
    let output = Command::new(env!("CARGO_BIN_EXE_cidd"))
        .args([
            "deliver",
            "--forge",
            "https://forge.invalid",
            "--repo",
            "owner/repo",
        ])
        .args(["--commit", COMMIT, "--target", "site", "--run", "run-1"])
        .args(["--expect-sums", "/nonexistent/SHA256SUMS"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("--permit-repo"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn without_a_job_event_the_run_still_starts_but_needs_its_fetch_key() {
    // A delivery unit has no GITHUB_EVENT_NAME or GITHUB_REF: they are optional, the fetch key is not.
    let output = deliver().output().unwrap();
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("GIT_SSH_COMMAND"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn without_the_fetch_key_nothing_runs() {
    let output = deliver()
        .env("GITHUB_EVENT_NAME", "push")
        .env("GITHUB_REF", "refs/heads/main")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("GIT_SSH_COMMAND"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn the_declarations_repository_must_be_an_ssh_url() {
    for url in [
        "owner/decl",
        "https://forge.invalid/owner/decl.git",
        "git@forge.invalid:owner/decl.git",
        "file:///tmp/decl",
        "ssh://-oProxyCommand=x/decl",
        "ssh://git@forge.invalid",
    ] {
        let output = base_with("deliver", url)
            .args(["--expect-sums", "/nonexistent/SHA256SUMS"])
            .env("GITHUB_EVENT_NAME", "push")
            .env("GITHUB_REF", "refs/heads/main")
            .env("GIT_SSH_COMMAND", "ssh -i /nonexistent")
            .env("CIDD_FORGE_TOKEN", "t")
            .output()
            .unwrap();
        assert!(!output.status.success(), "{url}");
        assert!(
            stderr(&output).contains("ssh:// URL"),
            "{url}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn without_the_forge_token_nothing_runs_and_no_value_is_printed() {
    let output = deliver()
        .env("GITHUB_EVENT_NAME", "push")
        .env("GITHUB_REF", "refs/heads/main")
        .env("GIT_SSH_COMMAND", "ssh -i /nonexistent")
        .env("CIDD_CLOUDFLARE_TOKEN", "cf-secret-value-123")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let text = stderr(&output);
    assert!(text.contains("CIDD_FORGE_TOKEN"), "{text}");
    assert!(!text.contains("cf-secret-value-123"), "{text}");
}

#[test]
fn a_rollback_takes_the_same_contract() {
    let output = base("rollback")
        .args(["--to-version", "v1"])
        .args(["--state-dir", "/state"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("unexpected argument"),
        "{}",
        stderr(&output)
    );
    let output = base("rollback")
        .args(["--to-version", "v1"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("GIT_SSH_COMMAND"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_credentials_directory_is_read_without_any_fallback_to_the_environment() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    // The directory has no forge-token: the environment variable must not stand in for it.
    let output = deliver()
        .args(["--credentials-dir", dir.path().to_str().unwrap()])
        .env("GIT_SSH_COMMAND", "ssh -i /nonexistent")
        .env("CIDD_FORGE_TOKEN", "forge-secret-value-456")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let text = stderr(&output);
    assert!(text.contains("forge-token"), "{text}");
    assert!(!text.contains("forge-secret-value-456"), "{text}");

    // A token file that group or others can read is refused, and its value is never printed.
    let file = dir.path().join("forge-token");
    std::fs::write(&file, "file-secret-value-789\n").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let output = deliver()
        .args(["--credentials-dir", dir.path().to_str().unwrap()])
        .env("GIT_SSH_COMMAND", "ssh -i /nonexistent")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let text = stderr(&output);
    assert!(text.contains("group or others"), "{text}");
    assert!(!text.contains("file-secret-value-789"), "{text}");
}

#[test]
fn the_credentials_directory_of_a_unit_is_taken_from_the_environment() {
    let dir = tempfile::tempdir().unwrap();
    let output = deliver()
        .env("CREDENTIALS_DIRECTORY", dir.path())
        .env("GIT_SSH_COMMAND", "ssh -i /nonexistent")
        .env("CIDD_FORGE_TOKEN", "forge-secret-value-456")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("forge-token"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn the_spool_options_go_together() {
    for args in [
        vec!["--bundle-dir", "/spool"],
        vec!["--bundle-owner", "build"],
    ] {
        let output = deliver().args(&args).output().unwrap();
        assert!(!output.status.success(), "{args:?}");
        assert!(
            stderr(&output).contains("required arguments"),
            "{args:?}: {}",
            stderr(&output)
        );
    }
}
