//! Declaration check for a repository checkout: no forge, credential or provider network access.

use std::collections::HashSet;
use std::path::Path;

use crate::decl::{Approved, Declaration, Target};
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
        // 3. target names are unique.
        let mut names = HashSet::new();
        for target in &delivery.targets {
            if !names.insert(target.name.as_str()) {
                problems.push(format!("target {}: duplicate target name", target.name));
            }
        }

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
                                    if resolved.name != target.worker {
                                        problems.push(format!(
                                            "target {}: resolved worker name {:?} does not match target worker {:?}",
                                            target.name, resolved.name, target.worker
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

            // 5. approval fields are non-empty and on is a YYYY-MM-DD date.
            if let Some(approved) = &target.approved {
                check_approved(target, approved, &mut problems);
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

fn check_approved(target: &Target, approved: &Approved, problems: &mut Vec<String>) {
    for (label, value) in [
        ("by", approved.by.as_str()),
        ("on", approved.on.as_str()),
        ("register", approved.register.as_str()),
    ] {
        if value.trim().is_empty() {
            problems.push(format!(
                "target {}: approved.{} must not be empty",
                target.name, label
            ));
        }
    }
    if !approved.on.trim().is_empty() && !is_iso_date(&approved.on) {
        problems.push(format!(
            "target {}: approved.on {:?} must be a date YYYY-MM-DD",
            target.name, approved.on
        ));
    }
}

fn is_iso_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    if !bytes
        .iter()
        .enumerate()
        .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
    {
        return false;
    }
    let Ok(year) = value[0..4].parse::<u32>() else {
        return false;
    };
    let Ok(month) = value[5..7].parse::<u32>() else {
        return false;
    };
    let Ok(day) = value[8..10].parse::<u32>() else {
        return false;
    };
    if !(1..=12).contains(&month) || day == 0 {
        return false;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    day <= days
}

/// TODO: check `[[target.migration]]` once the declaration schema gains it.
///
/// The schema gains `[[target.migration]]` later: each entry names a migration
/// file that must exist and records its sha256. The current schema has no
/// migrations, so there is nothing to check yet.
pub fn check_migrations(_repo_root: &Path, _target: &Target) -> Vec<String> {
    Vec::new()
}
