use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

const ACCOUNT: &str = "0123456789abcdef0123456789abcdef";

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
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

fn target_block(name: &str, program: &str, worker: &str, approved_on: Option<&str>) -> String {
    let approved = match approved_on {
        Some(on) => format!(
            "approved = {{ by = \"owner\", on = \"{on}\", register = \"decisions/2026-12-17.md#{name}\" }}\n"
        ),
        None => String::new(),
    };
    format!(
        r#"[[target]]
name = "{name}"
driver = "cloudflare-worker"
program = "{program}"
account = "{ACCOUNT}"
worker = "{worker}"
credential = "cloudflare-deploy"
ring = "direct"
{approved}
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
    write_delivery(
        tmp.path(),
        &target_block("site", "site", "site-prod", Some("2026-12-17")),
    );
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
    write_delivery(
        tmp.path(),
        &target_block("site", "ghost", "site-prod", Some("2026-12-17")),
    );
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
fn worker_name_mismatch_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let node = fixture(tmp.path(), "site-prod");
    write_delivery(
        tmp.path(),
        &target_block("site", "site", "site", Some("2026-12-17")),
    );
    let output = run_check(tmp.path(), &node);
    assert!(!output.status.success());
    let text = stderr(&output);
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(
        text.contains("site-prod") && text.contains("does not match") && text.contains("\"site\""),
        "{text}"
    );
}

#[test]
fn duplicate_target_name_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let node = fixture(tmp.path(), "site-prod");
    let mut targets = target_block("site", "site", "site-prod", Some("2026-12-17"));
    targets.push_str(&target_block(
        "site",
        "site",
        "site-prod",
        Some("2026-12-17"),
    ));
    write_delivery(tmp.path(), &targets);
    let output = run_check(tmp.path(), &node);
    assert!(!output.status.success());
    let text = stderr(&output);
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("duplicate target name"), "{text}");
}

#[test]
fn bad_approved_date_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let node = fixture(tmp.path(), "site-prod");
    write_delivery(
        tmp.path(),
        &target_block("site", "site", "site-prod", Some("2026-02-30")),
    );
    let output = run_check(tmp.path(), &node);
    assert!(!output.status.success());
    let text = stderr(&output);
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(
        text.contains("approved.on") && text.contains("YYYY-MM-DD"),
        "{text}"
    );
}

#[test]
fn several_problems_are_reported_in_one_run() {
    let tmp = tempfile::tempdir().unwrap();
    let node = fixture(tmp.path(), "site-prod");
    let mut targets = target_block("site", "site", "wrong-worker", Some("2026-99-99"));
    targets.push_str(&target_block(
        "site",
        "ghost",
        "site-prod",
        Some("2026-12-17"),
    ));
    write_delivery(tmp.path(), &targets);
    let output = run_check(tmp.path(), &node);
    assert!(!output.status.success());
    let text = stderr(&output);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4, "{text}");
    assert!(lines.iter().any(|l| l.contains("duplicate target name")));
    assert!(lines
        .iter()
        .any(|l| l.contains("resolved worker name") && l.contains("wrong-worker")));
    assert!(lines
        .iter()
        .any(|l| l.contains("approved.on") && l.contains("YYYY-MM-DD")));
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
    write_delivery(
        tmp.path(),
        &target_block("site", "site", "site-prod", Some("2026-12-17")),
    );
    let output = run_check(tmp.path(), &node);
    assert!(!output.status.success());
    let text = stderr(&output);
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("workers_dev must be off"), "{text}");
}
