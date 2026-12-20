use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Mutex, MutexGuard};

/// Held while a test writes an executable and while it forks a child. Tests run as threads of one
/// process: a child forked by one test while another test still has its stub open for writing
/// inherits that descriptor until its exec, and the stub then cannot be run (`ETXTBSY`). With this
/// lock no fork overlaps an open stub.
static EXEC_LOCK: Mutex<()> = Mutex::new(());

pub fn exec_lock() -> MutexGuard<'static, ()> {
    EXEC_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Write `bytes` to `path` as an executable (mode 0755) under the exec lock.
pub fn install_exec(path: &Path, bytes: &[u8]) {
    let _guard = exec_lock();
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn write_executable(path: &Path, body: &str) {
    install_exec(path, body.as_bytes());
}

fn fixture(root: &Path, node_name: &str) -> std::path::PathBuf {
    fs::create_dir_all(root.join(".ci")).unwrap();
    fs::create_dir_all(root.join("apps/site")).unwrap();
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::write(
        root.join(".ci/release.toml"),
        r#"schema = 1

[[program]]
name = "site"
kind = "worker"
dir = "apps/site"
"#,
    )
    .unwrap();
    let fake_node = root.join("bin/fake-node");
    write_executable(
        &fake_node,
        &format!(
            r#"#!/bin/sh
cat <<'JSON'
{{
  "name": "{node_name}",
  "main": "src/index.js",
  "compatibility_date": "2026-11-01",
  "workers_dev": false,
  "preview_urls": false,
  "configPath": "wrangler.toml"
}}
JSON
"#
        ),
    );
    fake_node
}

/// A target as the product declares it. Where it goes (account, Worker) is the permit in the declarations repository, not here.
fn target_block(name: &str, program: &str, identity: Option<&str>) -> String {
    let identity = identity
        .map(|path| format!("identity = \"{path}\"\n"))
        .unwrap_or_default();
    format!(
        r#"[[target]]
name = "{name}"
driver = "cloudflare-worker"
program = "{program}"
{identity}
[[target.check]]
url = "https://site.example.com/"
expect = 200
contains = "<title>"
"#
    )
}

fn write_delivery(root: &Path, targets: &str) {
    fs::write(
        root.join(".ci/delivery.toml"),
        format!("schema = 1\n\n{targets}"),
    )
    .unwrap();
}

fn run_check(root: &Path, fake_node: &Path) -> Output {
    let _guard = exec_lock();
    Command::new(env!("CARGO_BIN_EXE_cidd"))
        .args(["check", "--repo-root"])
        .arg(root)
        .env("CIDR_NODE", fake_node)
        .output()
        .unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn good_tree_passes() {
    let tmp = tempfile::tempdir().unwrap();
    let node = fixture(tmp.path(), "site-prod");
    write_delivery(tmp.path(), &target_block("site", "site", Some("/version")));
    let output = run_check(tmp.path(), &node);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), "ok: 1 targets, 1 programs");
    assert!(stderr(&output).is_empty());
}

#[test]
fn missing_delivery_declaration_is_ok() {
    let tmp = tempfile::tempdir().unwrap();
    let node = fixture(tmp.path(), "site-prod");
    let output = run_check(tmp.path(), &node);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), "ok: no delivery targets");
}

#[test]
fn undeclared_program_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let node = fixture(tmp.path(), "site-prod");
    write_delivery(tmp.path(), &target_block("site", "ghost", Some("/version")));
    let output = run_check(tmp.path(), &node);
    assert!(!output.status.success());
    let text = stderr(&output);
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(
        text.contains("ghost") && text.contains("not declared"),
        "{text}"
    );
}

#[test]
fn worker_name_starting_with_a_digit_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let node = fixture(tmp.path(), "2fa-api");
    write_delivery(tmp.path(), &target_block("site", "site", Some("/version")));
    let output = run_check(tmp.path(), &node);
    assert!(!output.status.success());
    let text = stderr(&output);
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(
        text.contains("2fa-api") && text.contains("must match"),
        "{text}"
    );
}

#[test]
fn worker_without_assets_must_declare_identity() {
    let tmp = tempfile::tempdir().unwrap();
    let node = fixture(tmp.path(), "site-prod");
    write_delivery(tmp.path(), &target_block("site", "site", None));
    let output = run_check(tmp.path(), &node);
    assert!(!output.status.success());
    let text = stderr(&output);
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(
        text.contains("has no assets") && text.contains("identity"),
        "{text}"
    );
}

#[test]
fn operator_keys_in_the_product_declaration_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let node = fixture(tmp.path(), "site-prod");
    let block = target_block("site", "site", Some("/version")).replace(
        "program = \"site\"\n",
        "program = \"site\"\nworker = \"billing-api\"\n",
    );
    write_delivery(tmp.path(), &block);
    let output = run_check(tmp.path(), &node);
    assert!(!output.status.success());
    let text = stderr(&output);
    assert!(text.contains("worker"), "{text}");
}

#[test]
fn duplicate_target_name_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let node = fixture(tmp.path(), "site-prod");
    let mut targets = target_block("site", "site", Some("/version"));
    targets.push_str(&target_block("site", "site", Some("/version")));
    write_delivery(tmp.path(), &targets);
    let output = run_check(tmp.path(), &node);
    assert!(!output.status.success());
    let text = stderr(&output);
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("duplicate target name"), "{text}");
}

#[test]
fn several_problems_are_reported_in_one_run() {
    let tmp = tempfile::tempdir().unwrap();
    let node = fixture(tmp.path(), "site-prod");
    let mut targets = target_block("site", "site", None);
    targets.push_str(&target_block("site", "ghost", Some("/version")));
    write_delivery(tmp.path(), &targets);
    let output = run_check(tmp.path(), &node);
    assert!(!output.status.success());
    let text = stderr(&output);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "{text}");
    assert!(lines.iter().any(|l| l.contains("duplicate target name")));
    assert!(lines.iter().any(|l| l.contains("has no assets")));
    assert!(lines
        .iter()
        .any(|l| l.contains("ghost") && l.contains("not declared")));
}

#[test]
fn workers_dev_true_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let node = fixture(tmp.path(), "site-prod");
    write_executable(
        &node,
        r#"#!/bin/sh
cat <<'JSON'
{
  "name": "site-prod",
  "compatibility_date": "2026-11-01",
  "workers_dev": true
}
JSON
"#,
    );
    write_delivery(tmp.path(), &target_block("site", "site", Some("/version")));
    let output = run_check(tmp.path(), &node);
    assert!(!output.status.success());
    let text = stderr(&output);
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("workers_dev must be off"), "{text}");
}
