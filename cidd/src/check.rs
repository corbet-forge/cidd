//! Declaration check for a repository checkout: no forge, credential or provider network access.

use std::path::Path;

use crate::decl::{Declaration, Target};
use crate::Result;

/// Outcome of checking `.ci/delivery.toml` and `.ci/release.toml` in a repository checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReport {
    /// Whether `.ci/delivery.toml` exists.
    pub delivery_present: bool,
    /// Every problem found, one line each.
    pub problems: Vec<String>,
    /// Number of delivery targets read.
    pub targets: usize,
    /// Number of release programs read.
    pub programs: usize,
}

/// Check the declarations under `repo_root` using only files in the checkout and the config reader.
pub fn check_repo(repo_root: &Path) -> Result<CheckReport> {
    let delivery_path = repo_root.join(".ci").join("delivery.toml");
    let delivery_bytes = match std::fs::read(&delivery_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CheckReport {
                delivery_present: false,
                problems: Vec::new(),
                targets: 0,
                programs: 0,
            });
        }
        Err(err) => {
            return Err(crate::Error::Declaration(format!(
                "cannot read .ci/delivery.toml: {err}"
            )));
        }
    };

    let mut problems = Vec::new();

    // 1. delivery.toml parses with decl.rs, collecting every schema and target problem.
    let delivery = match Declaration::parse_collecting(&delivery_bytes) {
        Ok((declaration, found)) => {
            for problem in found {
                problems.push(format!("delivery.toml: {problem}"));
            }
            Some(declaration)
        }
        Err(message) => {
            problems.push(format!("delivery.toml: {message}"));
            None
        }
    };

    // 2. release.toml parses with cidr's reader.
    let release = match cidr::decl::load(repo_root) {
        Ok(release) => Some(release),
        Err(err) => {
            problems.push(format!("release.toml: {err}"));
            None
        }
    };

    let targets = delivery.as_ref().map(|d| d.targets.len()).unwrap_or(0);
    let programs = release.as_ref().map(|r| r.programs.len()).unwrap_or(0);

    if let Some(delivery) = &delivery {
        // Unique target names are checked by the declaration parser.
        for target in &delivery.targets {
            // 3. every target's program is declared with kind "worker".
            if let Some(release) = &release {
                match release
                    .programs
                    .iter()
                    .find(|program| program.name == target.program)
                {
                    None => {
                        problems.push(format!(
                            "target {}: program {:?} is not declared in .ci/release.toml",
                            target.name, target.program
                        ));
                    }
                    Some(program) if program.kind != "worker" => {
                        problems.push(format!(
                            "target {}: program {:?} has kind {:?}, not \"worker\"",
                            target.name, target.program, program.kind
                        ));
                    }
                    Some(program) => {
                        // 4. resolve the worker config and compare the resolved name.
                        match &program.worker {
                            Some(worker) => match cidr::worker::resolve(repo_root, worker) {
                                Ok(resolved) => {
                                    // The permit binds the Worker; here only what the product controls is checked.
                                    if !crate::permit::is_worker_name(&resolved.name) {
                                        problems.push(format!(
                                            "target {}: resolved worker name {:?} must match ^[a-z][a-z0-9-]{{0,62}}$",
                                            target.name, resolved.name
                                        ));
                                    }
                                    let has_assets = resolved.flat.get("assets").is_some();
                                    if !has_assets
                                        && target.identity == crate::decl::DEFAULT_IDENTITY
                                    {
                                        problems.push(format!(
                                            "target {}: program {:?} has no assets, so {} does not exist; declare `identity`, a path its code answers with its version id or commit",
                                            target.name, target.program, crate::decl::DEFAULT_IDENTITY
                                        ));
                                    }
                                    // Apply delivery's binding gates with a permit that allows every
                                    // resource, so only shapes and refused keys can fail.
                                    if let Err(err) = crate::permit::permitted_bindings(
                                        &resolved.flat,
                                        &crate::permit::Bindings::allow_all(),
                                    ) {
                                        problems.push(format!(
                                            "target {}: program {:?}: {err}",
                                            target.name, target.program
                                        ));
                                    }
                                    match crate::release::upload_shape(&resolved.flat) {
                                        Ok((_main, compatibility_date, _flags, _assets)) => {
                                            if compatibility_date
                                                .as_deref()
                                                .map(str::trim)
                                                .unwrap_or("")
                                                .is_empty()
                                            {
                                                problems.push(format!(
                                                    "target {}: program {:?} has no compatibility_date; the uploader requires one",
                                                    target.name, target.program
                                                ));
                                            }
                                        }
                                        Err(err) => problems.push(format!(
                                            "target {}: program {:?}: {err}",
                                            target.name, target.program
                                        )),
                                    }
                                    match configured_assets_directory(repo_root, worker) {
                                        Ok(Some(directory)) => check_assets_tree(
                                            &repo_root.join(&worker.dir).join(directory),
                                            target,
                                            &mut problems,
                                        ),
                                        Ok(None) => {}
                                        Err(err) => problems.push(format!(
                                            "target {}: cannot determine the assets directory for program {:?}: {err}",
                                            target.name, target.program
                                        )),
                                    }
                                }
                                Err(err) => {
                                    problems.push(format!(
                                        "target {}: resolving program {:?} failed: {err}",
                                        target.name, target.program
                                    ));
                                }
                            },
                            None => {
                                problems.push(format!(
                                    "target {}: program {:?} could not be read as a worker",
                                    target.name, target.program
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(CheckReport {
        delivery_present: true,
        problems,
        targets,
        programs,
    })
}

const READ_CONFIG_MJS: &str = r#"// Resolve a wrangler configuration using wrangler's own reader.
import { createRequire } from "node:module";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

const config = process.argv[2] ?? "wrangler.toml";
const envArg = process.argv[3];
const env = envArg ? envArg : undefined;

const require = createRequire(join(process.cwd(), "package.json"));
let modulePath;
try {
  modulePath = require.resolve("wrangler");
} catch (error) {
  const fallback = process.env.CIDR_WRANGLER_MODULE;
  if (!fallback) throw error;
  modulePath = fallback;
}

const mod = await import(pathToFileURL(modulePath).href);
const readConfig = mod.unstable_readConfig ?? mod.default?.unstable_readConfig;
if (typeof readConfig !== "function") {
  throw new Error("wrangler does not export unstable_readConfig");
}
const resolved = readConfig({ config, env }, {});
process.stdout.write(JSON.stringify(resolved) + "\n");
"#;

/// Read the resolved wrangler configuration again to learn the configured assets directory:
/// `cidr` rewrites it to `assets` in the flat config shipped in the release.
fn configured_assets_directory(
    repo_root: &Path,
    worker: &cidr::WorkerDecl,
) -> std::result::Result<Option<String>, String> {
    let dir = repo_root.join(&worker.dir);
    let tmp =
        tempfile::tempdir().map_err(|err| format!("cannot make a temporary directory: {err}"))?;
    let script = tmp.path().join("read-config.mjs");
    std::fs::write(&script, READ_CONFIG_MJS)
        .map_err(|err| format!("cannot write the config reader: {err}"))?;
    let node = std::env::var("CIDR_NODE")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "node".to_owned());
    let env_arg = worker.env.clone().unwrap_or_default();
    #[cfg(test)]
    let _exec_guard = crate::exec_lock();
    let output = std::process::Command::new(&node)
        .current_dir(&dir)
        .env_remove("CLOUDFLARE_API_TOKEN")
        .env_remove("CLOUDFLARE_API_KEY")
        .env_remove("CLOUDFLARE_EMAIL")
        .env_remove("CF_API_TOKEN")
        .env_remove("CF_API_KEY")
        .env_remove("CF_EMAIL")
        .env("CI", "1")
        .env("WRANGLER_SEND_METRICS", "false")
        .env("WRANGLER_HIDE_BANNER", "true")
        .arg(&script)
        .arg(&worker.config)
        .arg(&env_arg)
        .output()
        .map_err(|err| format!("cannot run {node}: {err}"))?;
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "resolving wrangler config failed with {}: {}{}",
            output.status,
            stdout.trim(),
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let text = stdout.trim();
    let resolved: serde_json::Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(first) => {
            if let Some(last) = text.lines().rev().find(|line| !line.trim().is_empty()) {
                serde_json::from_str(last.trim())
                    .map_err(|_| format!("wrangler config reader did not print JSON: {first}"))?
            } else {
                return Err(format!(
                    "wrangler config reader did not print JSON: {first}"
                ));
            }
        }
    };
    assets_directory_of(&resolved)
}

fn assets_directory_of(
    resolved: &serde_json::Value,
) -> std::result::Result<Option<String>, String> {
    match resolved.get("assets") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(directory)) if !directory.is_empty() => {
            Ok(Some(directory.clone()))
        }
        Some(serde_json::Value::Object(map)) => match map.get("directory") {
            Some(serde_json::Value::String(directory)) if !directory.is_empty() => {
                Ok(Some(directory.clone()))
            }
            Some(serde_json::Value::String(_)) => Err("assets.directory must not be empty".into()),
            Some(_) => Err("assets.directory must be a string".into()),
            None => Ok(None),
        },
        _ => Ok(None),
    }
}

/// Refuse dot-prefixed files under a program's assets directory, except `.well-known`.
fn check_assets_tree(assets: &Path, target: &Target, problems: &mut Vec<String>) {
    if !assets.is_dir() {
        return;
    }
    check_assets_dir(assets, Path::new(""), target, problems);
}

fn check_assets_dir(root: &Path, relative: &Path, target: &Target, problems: &mut Vec<String>) {
    let directory = if relative.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(relative)
    };
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(err) => {
            problems.push(format!(
                "target {}: cannot read assets directory {}: {err}",
                target.name,
                directory.display()
            ));
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                problems.push(format!(
                    "target {}: cannot read assets directory {}: {err}",
                    target.name,
                    directory.display()
                ));
                continue;
            }
        };
        let relative_path = relative.join(entry.file_name());
        let mut refused = false;
        for component in relative_path.components() {
            let Some(name) = component.as_os_str().to_str() else {
                continue;
            };
            if name.starts_with('.') && !crate::release::allowed_dot_component(name, true) {
                problems.push(format!(
                    "target {}: refusing asset with a dot-prefixed path component: {}",
                    target.name,
                    relative_path.display()
                ));
                refused = true;
                break;
            }
        }
        if refused {
            continue;
        }
        let metadata = match std::fs::symlink_metadata(entry.path()) {
            Ok(metadata) => metadata,
            Err(err) => {
                problems.push(format!(
                    "target {}: cannot inspect {}: {err}",
                    target.name,
                    entry.path().display()
                ));
                continue;
            }
        };
        if metadata.file_type().is_dir() {
            check_assets_dir(root, &relative_path, target, problems);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::sync::Mutex;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn test_lock() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn tree(root: &Path, extra: &str) -> std::path::PathBuf {
        fs::create_dir_all(root.join(".ci")).unwrap();
        fs::create_dir_all(root.join("apps/site")).unwrap();
        fs::write(
            root.join(".ci/release.toml"),
            "schema = 1\n\n[[program]]\nname = \"site\"\nkind = \"worker\"\ndir = \"apps/site\"\n",
        )
        .unwrap();
        fs::write(
            root.join(".ci/delivery.toml"),
            "schema = 1\n\n[[target]]\nname = \"site\"\ndriver = \"cloudflare-worker\"\nprogram = \"site\"\nidentity = \"/version\"\n\n[[target.check]]\nurl = \"https://site.example.com/\"\nexpect = 200\n",
        )
        .unwrap();
        let node = root.join("fake-node");
        crate::install_exec(
            &node,
            format!(
                "#!/bin/sh\ncat <<'JSON'\n{{\"name\":\"site\",\"main\":\"src/index.js\",\"workers_dev\":false,\"preview_urls\":false{extra}}}\nJSON\n"
            )
            .as_bytes(),
        );
        node
    }

    #[test]
    fn check_refuses_configurations_delivery_refuses() {
        let _guard = test_lock();
        let cases = [
            (
                "observability",
                r#","compatibility_date":"2026-12-01","observability":{"enabled":true}"#,
            ),
            (
                "cron trigger",
                r#","compatibility_date":"2026-12-01","triggers":{"crons":["*/5 * * * *"]}"#,
            ),
            (
                "upload_source_maps",
                r#","compatibility_date":"2026-12-01","upload_source_maps":true"#,
            ),
            (
                "placement",
                r#","compatibility_date":"2026-12-01","placement":{"mode":"smart"}"#,
            ),
            (
                "limits",
                r#","compatibility_date":"2026-12-01","limits":{"cpu_ms":50}"#,
            ),
            (
                "module rules",
                r#","compatibility_date":"2026-12-01","rules":[{"type":"Text","globs":["**/*.sql"]}]"#,
            ),
            (
                "kv preview_id",
                r#","compatibility_date":"2026-12-01","kv_namespaces":[{"binding":"KV","id":"kv","preview_id":"kv-preview"}]"#,
            ),
            (
                "d1 preview_database_id",
                r#","compatibility_date":"2026-12-01","d1_databases":[{"binding":"DB","database_id":"db","database_name":"x","preview_database_id":"p"}]"#,
            ),
            (
                "durable object environment",
                r#","compatibility_date":"2026-12-01","durable_objects":{"bindings":[{"name":"ROOM","class_name":"Room","environment":"production"}]}"#,
            ),
            (
                "service environment",
                r#","compatibility_date":"2026-12-01","services":[{"binding":"API","service":"api","environment":"production"}]"#,
            ),
            ("no compatibility_date", ""),
        ];
        for (label, extra) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let node = tree(tmp.path(), extra);
            std::env::set_var("CIDR_NODE", &node);
            let report = check_repo(tmp.path()).unwrap();
            assert!(
                !report.problems.is_empty(),
                "{label}: cidd check passed a configuration delivery refuses"
            );
            if label == "no compatibility_date" {
                assert!(
                    report
                        .problems
                        .iter()
                        .any(|problem| problem.contains("compatibility_date")),
                    "{label}: {:?}",
                    report.problems
                );
            }
        }
    }

    /// Delivery runs no migrations, so a declaration of one must not pass as if it were checked.
    #[test]
    fn check_refuses_a_declared_migration() {
        let _guard = test_lock();
        let tmp = tempfile::tempdir().unwrap();
        let node = tree(tmp.path(), r#","compatibility_date":"2026-12-01""#);
        std::env::set_var("CIDR_NODE", &node);
        let path = tmp.path().join(".ci/delivery.toml");
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str("\n[[target.migration]]\nfile = \"0001.sql\"\n");
        fs::write(&path, text).unwrap();
        let report = check_repo(tmp.path()).unwrap();
        assert!(
            report.problems.iter().any(|p| p.contains("migration")),
            "{:?}",
            report.problems
        );
    }

    #[test]
    fn check_passes_a_good_worker_configuration() {
        let _guard = test_lock();
        let tmp = tempfile::tempdir().unwrap();
        let node = tree(tmp.path(), r#","compatibility_date":"2026-12-01""#);
        std::env::set_var("CIDR_NODE", &node);
        let report = check_repo(tmp.path()).unwrap();
        assert!(report.problems.is_empty(), "{:?}", report.problems);
        assert_eq!(report.targets, 1);
        assert_eq!(report.programs, 1);
    }

    #[test]
    fn check_applies_the_assets_dotfile_rule_but_allows_dot_well_known() {
        let _guard = test_lock();
        let tmp = tempfile::tempdir().unwrap();
        let node = tree(
            tmp.path(),
            r#","compatibility_date":"2026-12-01","assets":{"directory":"assets"}"#,
        );
        std::env::set_var("CIDR_NODE", &node);
        let assets = tmp.path().join("apps/site/assets");
        fs::create_dir_all(assets.join(".well-known")).unwrap();
        fs::write(assets.join(".well-known/security.txt"), b"Contact: x").unwrap();
        let report = check_repo(tmp.path()).unwrap();
        assert!(report.problems.is_empty(), "{:?}", report.problems);

        fs::write(assets.join(".env"), b"secret").unwrap();
        let report = check_repo(tmp.path()).unwrap();
        assert!(
            report
                .problems
                .iter()
                .any(|problem| problem.contains(".env") && problem.contains("dot-prefixed")),
            "{:?}",
            report.problems
        );
    }

    #[test]
    fn check_scans_the_configured_assets_directory() {
        let _guard = test_lock();
        let tmp = tempfile::tempdir().unwrap();
        let node = tree(
            tmp.path(),
            r#","compatibility_date":"2026-12-01","assets":{"directory":"public"}"#,
        );
        std::env::set_var("CIDR_NODE", &node);
        let public = tmp.path().join("apps/site/public");
        fs::create_dir_all(public.join(".well-known")).unwrap();
        fs::write(public.join(".well-known/security.txt"), b"Contact: x").unwrap();
        let report = check_repo(tmp.path()).unwrap();
        assert!(report.problems.is_empty(), "{:?}", report.problems);

        fs::write(public.join(".env"), b"secret").unwrap();
        let report = check_repo(tmp.path()).unwrap();
        assert!(
            report
                .problems
                .iter()
                .any(|problem| problem.contains(".env") && problem.contains("dot-prefixed")),
            "{:?}",
            report.problems
        );
    }
}
