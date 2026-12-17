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

            // 6. migrations.
            problems.extend(check_migrations(repo_root, target));
        }
    }

    Ok(CheckReport {
        delivery_present: true,
        problems,
        targets,
        programs,
    })
}

/// TODO: check `[[target.migration]]` once the declaration schema gains it.
///
/// The schema gains `[[target.migration]]` later: each entry names a migration
/// file that must exist and records its sha256. The current schema has no
/// migrations, so there is nothing to check yet.
pub fn check_migrations(_repo_root: &Path, _target: &Target) -> Vec<String> {
    Vec::new()
}
