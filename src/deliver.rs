//! The delivery and rollback runs as ordered steps over the traits.

use crate::checks;
use crate::cloudflare::{Deployment, Provider};
use crate::decl::{self, Target};
use crate::journal::{self, Journal, Step};
use crate::release;
use crate::secret::Secret;
use crate::wrangler::{self, WranglerUpload};
use crate::{Error, Result};
use cidf::http::Http;
use cidf::model::{NewStatus, StatusState};
use cidf::{Api, PackageFile, RepoId};
use fs2::FileExt;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// An exclusive, blocking lock on one target's lock file. Released when dropped.
pub struct TargetLock {
    file: File,
    path: PathBuf,
}

impl TargetLock {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TargetLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

/// Take the exclusive lock `<state-dir>/<owner>__<name>__<target>.lock`, blocking until it is free.
pub fn acquire_lock(path: &Path) -> Result<TargetLock> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| Error::Lock(format!("cannot create {}: {e}", parent.display())))?;
        }
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| Error::Lock(format!("cannot open {}: {e}", path.display())))?;
    FileExt::lock_exclusive(&file)
        .map_err(|e| Error::Lock(format!("cannot lock {}: {e}", path.display())))?;
    Ok(TargetLock {
        file,
        path: path.to_owned(),
    })
}

/// The traits a delivery or rollback run works over.
pub struct Dependencies<'a> {
    pub api: &'a dyn Api,
    pub http: &'a dyn Http,
}

#[derive(Debug, Clone)]
pub struct DeliverRequest {
    pub repo: RepoId,
    pub commit: String,
    pub target: String,
    pub run: String,
    pub wrangler: PathBuf,
    pub credentials_dir: PathBuf,
    pub state_dir: PathBuf,
    pub dry_run: bool,
    pub expect_sums: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct RollbackRequest {
    pub repo: RepoId,
    pub commit: String,
    pub target: String,
    pub run: String,
    pub credentials_dir: PathBuf,
    pub state_dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct RunResult {
    pub journal: Journal,
    pub ok: bool,
    pub dry_run: bool,
}

struct Runner<'a> {
    deps: &'a Dependencies<'a>,
    repo: &'a RepoId,
    commit: &'a str,
    run: &'a str,
    target: &'a Target,
    dry_run: bool,
    provider: Option<Box<dyn Provider>>,
    journal: Journal,
    _lock: TargetLock,
}

impl<'a> Runner<'a> {
    fn ok(&mut self, step: &str, detail: impl Into<String>) {
        self.journal.steps.push(Step::ok(step, detail));
    }

    fn fail(&mut self, step: &str, detail: impl Into<String>) {
        self.journal.steps.push(Step::failed(step, detail));
    }

    fn provider(&self) -> &dyn Provider {
        self.provider.as_deref().expect("provider is installed")
    }

    fn finish(
        &mut self,
        outcome: &str,
        old: Option<String>,
        new: Option<String>,
        status: Option<(StatusState, String)>,
    ) -> Result<RunResult> {
        self.journal.finish(outcome, old, new);
        let ok = matches!(
            outcome,
            "delivered"
                | "awaiting_first_activation"
                | "dry_run"
                | "rolled_back_by_hand"
                | "already_live"
                | "superseded"
        );
        if !self.dry_run {
            if let Some((state, description)) = status {
                let new_status = NewStatus {
                    state,
                    context: journal::status_context(&self.target.name),
                    description,
                    target_url: None,
                };
                self.deps
                    .api
                    .set_status(self.repo, self.commit, &new_status)?;
            }
            let bytes = serde_json::to_vec_pretty(&self.journal)?;
            let file = journal::file_name(&self.target.name, self.run);
            let package_file =
                PackageFile::new(&self.repo.owner, &self.target.program, self.commit, file)?;
            self.deps.api.package_put(&package_file, &bytes)?;
        }
        Ok(RunResult {
            journal: self.journal.clone(),
            ok,
            dry_run: self.dry_run,
        })
    }

    /// A failure at verify/promote/after promote: deploy the old version at 100% if there is one.
    fn after_failure(
        &mut self,
        old: &Option<String>,
        new: &str,
        outcome: &str,
    ) -> Result<RunResult> {
        if let Some(old_id) = old {
            let versions = [(old_id.clone(), 100u8)];
            let deployed = self.provider().deploy(
                &self.target.account,
                &self.target.worker,
                &versions,
                self.run,
            );
            match deployed {
                Ok(()) => self.ok("rollback", format!("deployed {old_id} at 100%")),
                Err(e) => self.fail("rollback", e.to_string()),
            }
            self.finish(
                outcome,
                old.clone(),
                Some(new.to_owned()),
                Some((StatusState::Failure, outcome.to_owned())),
            )
        } else {
            self.fail("rollback", "no previous version to roll back to");
            self.finish(
                "failed_no_previous",
                None,
                Some(new.to_owned()),
                Some((StatusState::Failure, "failed_no_previous".to_owned())),
            )
        }
    }
}

fn is_commit(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn short_version(id: &str) -> String {
    id.chars().take(8).collect()
}

/// The version at 100% of one deployment, or an error if the deployment splits traffic.
pub fn version_at_100(deployment: &Deployment) -> std::result::Result<String, String> {
    let positive: Vec<_> = deployment
        .versions
        .iter()
        .filter(|v| v.percentage > 0)
        .collect();
    let split = deployment
        .versions
        .iter()
        .any(|v| v.percentage > 0 && v.percentage < 100)
        || positive.len() > 1;
    if split {
        return Err("a gradual deployment is in progress".into());
    }
    match positive.as_slice() {
        [only] if only.percentage == 100 => Ok(only.version_id.clone()),
        [] => Err("the newest deployment has no version at 100%".into()),
        _ => Err("a gradual deployment is in progress".into()),
    }
}

/// The version at 100% of the newest deployment; `None` when there are no deployments.
pub fn current_version(deployments: &[Deployment]) -> std::result::Result<Option<String>, String> {
    match deployments.first() {
        None => Ok(None),
        Some(newest) => version_at_100(newest).map(Some),
    }
}

/// Deliver one release to one target.
pub fn deliver<F>(
    req: &DeliverRequest,
    deps: &Dependencies<'_>,
    make_provider: F,
    wait: &dyn Fn(Duration),
) -> Result<RunResult>
where
    F: FnOnce(&Target) -> Result<Box<dyn Provider>>,
{
    if !is_commit(&req.commit) {
        return Err(Error::Input(format!(
            "commit {:?} is not 40 hex characters",
            req.commit
        )));
    }
    let started = journal::now();
    let lock_path = req.state_dir.join(format!(
        "{}__{}__{}.lock",
        req.repo.owner, req.repo.name, req.target
    ));
    let lock = acquire_lock(&lock_path)?;
    let mut lock_step = vec![Step::ok(
        "lock",
        format!("exclusive lock {}", lock_path.display()),
    )];

    let raw = match deps.api.file(&req.repo, ".ci/delivery.toml", &req.commit) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return Err(Error::Declaration(
                "no .ci/delivery.toml at this commit".into(),
            ))
        }
        Err(e) => return Err(Error::Forge(e)),
    };
    let declaration = decl::Declaration::parse(&raw)?;
    let target = declaration.target(&req.target)?.clone();

    let mut journal = Journal::new(
        req.repo.to_string(),
        req.commit.clone(),
        target.name.clone(),
        target.worker.clone(),
        req.run.clone(),
        target.driver.clone(),
        started,
    );
    journal.steps.append(&mut lock_step);

    let mut r = Runner {
        deps,
        repo: &req.repo,
        commit: &req.commit,
        run: &req.run,
        target: &target,
        dry_run: req.dry_run,
        provider: None,
        journal,
        _lock: lock,
    };

    if target.driver != "cloudflare-worker" {
        r.fail(
            "declaration",
            format!("driver {:?} is not \"cloudflare-worker\"", target.driver),
        );
        return r.finish(
            "failed",
            None,
            None,
            Some((StatusState::Failure, "failed".into())),
        );
    }
    r.ok(
        "declaration",
        format!("target {} with driver cloudflare-worker", target.name),
    );

    if target.approved.is_none() {
        r.ok("first_activation", "awaiting_first_activation");
        return r.finish(
            "awaiting_first_activation",
            None,
            None,
            Some((StatusState::Pending, "awaiting_first_activation".into())),
        );
    }

    match make_provider(&target) {
        Ok(provider) => r.provider = Some(provider),
        Err(e) => {
            r.fail("current", e.to_string());
            return r.finish(
                "failed",
                None,
                None,
                Some((StatusState::Failure, "failed".into())),
            );
        }
    }

    let deployments = r.provider().deployments(&target.account, &target.worker);
    let deployments = match deployments {
        Ok(deployments) => deployments,
        Err(e) => {
            r.fail("current", e.to_string());
            return r.finish(
                "failed",
                None,
                None,
                Some((StatusState::Failure, "failed".into())),
            );
        }
    };
    let old = match current_version(&deployments) {
        Ok(old) => old,
        Err(message) => {
            r.fail("current", message);
            return r.finish(
                "failed",
                None,
                None,
                Some((StatusState::Failure, "failed".into())),
            );
        }
    };
    r.ok(
        "current",
        match &old {
            Some(id) => format!("current version {id} at 100%"),
            None => "worker has never been deployed".into(),
        },
    );

    if let Some(old_id) = &old {
        let live = match r
            .provider()
            .version_commit(&target.account, &target.worker, old_id)
        {
            Ok(live) => live,
            Err(e) => {
                r.fail("supersede", e.to_string());
                return r.finish(
                    "failed",
                    old,
                    None,
                    Some((StatusState::Failure, "failed".into())),
                );
            }
        };
        if let Some(live) = live {
            if live.eq_ignore_ascii_case(&req.commit) {
                r.ok(
                    "supersede",
                    format!("live version {old_id} is already commit {live}"),
                );
                return r.finish(
                    "already_live",
                    Some(old_id.clone()),
                    None,
                    Some((
                        StatusState::Success,
                        format!("{} already live", target.worker),
                    )),
                );
            }
            match deps.api.is_ancestor(&req.repo, &req.commit, &live) {
                Ok(true) => {
                    r.ok(
                        "supersede",
                        format!("commit {} is an ancestor of live commit {live}", req.commit),
                    );
                    return r.finish(
                        "superseded",
                        Some(old_id.clone()),
                        None,
                        Some((
                            StatusState::Success,
                            format!(
                                "superseded by {}",
                                live.chars().take(12).collect::<String>()
                            ),
                        )),
                    );
                }
                Ok(false) => r.ok(
                    "supersede",
                    format!(
                        "live commit {live} is not a descendant of {}; continuing",
                        req.commit
                    ),
                ),
                Err(e) => {
                    r.fail("supersede", e.to_string());
                    return r.finish(
                        "failed",
                        Some(old_id.clone()),
                        None,
                        Some((StatusState::Failure, "failed".into())),
                    );
                }
            }
        } else {
            r.ok(
                "supersede",
                format!("live version {old_id} has no commit recorded; continuing"),
            );
        }
    } else {
        r.ok(
            "supersede",
            "worker has never been deployed; nothing to supersede",
        );
    }

    let release = match release::fetch_and_unpack(
        deps.api,
        &req.repo.owner,
        &target.program,
        &req.commit,
        &target.worker,
        req.expect_sums.as_deref(),
    ) {
        Ok(release) => release,
        Err(e) => {
            r.fail("release", e.to_string());
            return r.finish(
                "failed",
                old,
                None,
                Some((StatusState::Failure, "failed".into())),
            );
        }
    };
    let mut release_detail = format!(
        "release {} verified and unpacked ({} files)",
        req.commit,
        release.files.len()
    );
    if let Some(routes) = &release.routes_declared {
        release_detail.push_str(&format!(
            "; note: routes declared ({routes}) are held by OpenTofu and not deployed by cidd"
        ));
    }
    r.ok("release", release_detail);

    let credential = match Secret::from_file(req.credentials_dir.join(&target.credential)) {
        Ok(credential) => credential,
        Err(e) => {
            r.fail("upload", e.to_string());
            return r.finish(
                "failed",
                old,
                None,
                Some((StatusState::Failure, "failed".into())),
            );
        }
    };
    let uploaded = wrangler::upload(&WranglerUpload {
        executable: &req.wrangler,
        dir: release.dir.path(),
        credential: &credential,
        account: &target.account,
        run: &req.run,
        commit: &req.commit,
        dry_run: req.dry_run,
    });
    let new_version = match uploaded {
        Ok(id) => id,
        Err(e) => {
            r.fail("upload", e.to_string());
            return r.finish(
                "failed",
                old,
                None,
                Some((StatusState::Failure, "failed".into())),
            );
        }
    };
    r.ok("upload", format!("uploaded version {new_version}"));

    if req.dry_run {
        return r.finish("dry_run", old, Some(new_version), None);
    }

    let Some(old_id) = old.clone() else {
        r.ok(
            "stage",
            "skipped: no zero-percent stage possible without a previous version",
        );
        let promote_versions = [(new_version.clone(), 100u8)];
        let promoted =
            r.provider()
                .deploy(&target.account, &target.worker, &promote_versions, &req.run);
        if let Err(e) = promoted {
            r.fail("promote", e.to_string());
            return r.after_failure(&old, &new_version, "failed_no_previous");
        }
        r.ok(
            "promote",
            format!("deployed {new_version} at 100% (no previous version to split with)"),
        );
        let verified = checks::verify_checks(
            deps.http,
            &target.checks,
            &target.worker,
            None,
            checks::ATTEMPTS,
            wait,
        );
        if let Err(e) = verified {
            r.fail("verify", e.to_string());
            return r.after_failure(&old, &new_version, "failed_no_previous");
        }
        r.ok(
            "verify",
            "checks passed on the live deployment without an override header",
        );
        let description = format!("{} {} live", target.worker, short_version(&new_version));
        return r.finish(
            "delivered",
            None,
            Some(new_version),
            Some((StatusState::Success, description)),
        );
    };

    let versions = [(old_id.clone(), 100u8), (new_version.clone(), 0u8)];
    let staged = r
        .provider()
        .deploy(&target.account, &target.worker, &versions, &req.run);
    if let Err(e) = staged {
        r.fail("stage", e.to_string());
        return r.finish(
            "failed",
            old.clone(),
            Some(new_version),
            Some((StatusState::Failure, "failed".into())),
        );
    }
    r.ok(
        "stage",
        format!("staged {old_id} at 100% and {new_version} at 0%"),
    );

    let override_version = Some(new_version.as_str());
    let verified = checks::verify_checks(
        deps.http,
        &target.checks,
        &target.worker,
        override_version,
        checks::ATTEMPTS,
        wait,
    );
    if let Err(e) = verified {
        r.fail("verify", e.to_string());
        return r.after_failure(&old, &new_version, "stopped");
    }
    r.ok(
        "verify",
        "checks passed on the new version through the version override header",
    );

    let gradual = target.ring.gradual_percent();
    if let Some(percent) = gradual {
        let split = [
            (new_version.clone(), percent),
            (old_id.clone(), 100 - percent),
        ];
        let started_gradual =
            r.provider()
                .deploy(&target.account, &target.worker, &split, &req.run);
        if let Err(e) = started_gradual {
            r.fail("promote", e.to_string());
            return r.after_failure(&old, &new_version, "rolled_back");
        }
        if let Err(e) = checks::verify_rounds(deps.http, &target.checks, &target.worker, 3, wait) {
            r.fail("promote", format!("gradual verification failed: {e}"));
            return r.after_failure(&old, &new_version, "rolled_back");
        }
        r.ok(
            "verify_gradual",
            format!("checks passed 3 times without the override header at {percent}%"),
        );
    }

    let promote_versions = [(new_version.clone(), 100u8)];
    let promoted =
        r.provider()
            .deploy(&target.account, &target.worker, &promote_versions, &req.run);
    if let Err(e) = promoted {
        r.fail("promote", e.to_string());
        return r.after_failure(&old, &new_version, "rolled_back");
    }
    let promote_detail = match gradual {
        Some(percent) => {
            format!("deployed {new_version} at 100% after a {percent}% gradual step")
        }
        None => format!("deployed {new_version} at 100%"),
    };
    r.ok("promote", promote_detail);

    let live_verified = checks::verify_checks(
        deps.http,
        &target.checks,
        &target.worker,
        None,
        checks::ATTEMPTS,
        wait,
    );
    if let Err(e) = live_verified {
        r.fail("verify_promoted", e.to_string());
        return r.after_failure(&old, &new_version, "rolled_back");
    }
    r.ok(
        "verify_promoted",
        "checks passed on the live deployment without an override header",
    );

    let description = format!("{} {} live", target.worker, short_version(&new_version));
    r.finish(
        "delivered",
        old,
        Some(new_version),
        Some((StatusState::Success, description)),
    )
}

/// Roll back by hand to the previous deployment whose version differs from the current 100% one.
pub fn rollback<F>(
    req: &RollbackRequest,
    deps: &Dependencies<'_>,
    make_provider: F,
    wait: &dyn Fn(Duration),
) -> Result<RunResult>
where
    F: FnOnce(&Target) -> Result<Box<dyn Provider>>,
{
    if !is_commit(&req.commit) {
        return Err(Error::Input(format!(
            "commit {:?} is not 40 hex characters",
            req.commit
        )));
    }
    let started = journal::now();
    let lock_path = req.state_dir.join(format!(
        "{}__{}__{}.lock",
        req.repo.owner, req.repo.name, req.target
    ));
    let lock = acquire_lock(&lock_path)?;
    let mut lock_step = vec![Step::ok(
        "lock",
        format!("exclusive lock {}", lock_path.display()),
    )];

    let raw = match deps.api.file(&req.repo, ".ci/delivery.toml", &req.commit) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return Err(Error::Declaration(
                "no .ci/delivery.toml at this commit".into(),
            ))
        }
        Err(e) => return Err(Error::Forge(e)),
    };
    let declaration = decl::Declaration::parse(&raw)?;
    let target = declaration.target(&req.target)?.clone();

    let mut journal = Journal::new(
        req.repo.to_string(),
        req.commit.clone(),
        target.name.clone(),
        target.worker.clone(),
        req.run.clone(),
        target.driver.clone(),
        started,
    );
    journal.steps.append(&mut lock_step);

    let mut r = Runner {
        deps,
        repo: &req.repo,
        commit: &req.commit,
        run: &req.run,
        target: &target,
        dry_run: false,
        provider: None,
        journal,
        _lock: lock,
    };

    if target.driver != "cloudflare-worker" {
        r.fail(
            "declaration",
            format!("driver {:?} is not \"cloudflare-worker\"", target.driver),
        );
        return r.finish(
            "failed",
            None,
            None,
            Some((StatusState::Failure, "failed".into())),
        );
    }
    r.ok(
        "declaration",
        format!("target {} with driver cloudflare-worker", target.name),
    );

    match make_provider(&target) {
        Ok(provider) => r.provider = Some(provider),
        Err(e) => {
            r.fail("current", e.to_string());
            return r.finish(
                "failed",
                None,
                None,
                Some((StatusState::Failure, "failed".into())),
            );
        }
    }

    let deployments = r.provider().deployments(&target.account, &target.worker);
    let deployments = match deployments {
        Ok(deployments) => deployments,
        Err(e) => {
            r.fail("current", e.to_string());
            return r.finish(
                "failed",
                None,
                None,
                Some((StatusState::Failure, "failed".into())),
            );
        }
    };
    if deployments.is_empty() {
        r.fail("current", "no deployments to roll back");
        return r.finish(
            "failed",
            None,
            None,
            Some((StatusState::Failure, "failed".into())),
        );
    }
    let current = match version_at_100(&deployments[0]) {
        Ok(version) => version,
        Err(message) => {
            r.fail("current", message);
            return r.finish(
                "failed",
                None,
                None,
                Some((StatusState::Failure, "failed".into())),
            );
        }
    };
    let previous = deployments[1..]
        .iter()
        .filter_map(|deployment| version_at_100(deployment).ok())
        .find(|version| version != &current);
    let Some(previous) = previous else {
        r.fail(
            "current",
            format!("no previous deployment differs from {current}"),
        );
        return r.finish(
            "failed",
            Some(current),
            None,
            Some((StatusState::Failure, "failed".into())),
        );
    };
    r.ok(
        "current",
        format!("current version {current} at 100%, previous version {previous}"),
    );

    let versions = [(previous.clone(), 100u8)];
    let deployed = r
        .provider()
        .deploy(&target.account, &target.worker, &versions, &req.run);
    if let Err(e) = deployed {
        r.fail("rollback", e.to_string());
        return r.finish(
            "failed",
            Some(current),
            Some(previous),
            Some((StatusState::Failure, "failed".into())),
        );
    }
    r.ok(
        "rollback",
        format!("deployed previous version {previous} at 100%"),
    );

    let verified = checks::verify_checks(
        deps.http,
        &target.checks,
        &target.worker,
        None,
        checks::ATTEMPTS,
        wait,
    );
    if let Err(e) = verified {
        r.fail("verify", e.to_string());
        return r.finish(
            "failed",
            Some(current),
            Some(previous),
            Some((StatusState::Failure, "failed".into())),
        );
    }
    r.ok("verify", "checks passed on the rolled back deployment");

    let description = format!("{} {} live", target.worker, short_version(&previous));
    r.finish(
        "rolled_back_by_hand",
        Some(current),
        Some(previous),
        Some((StatusState::Success, description)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloudflare::Version;
    use cidf::http::{Request, Response};
    use cidf::model::{CommitStatus, StatusState};
    use cidf::{Forge, Kind};
    use serde_json::json;
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{mpsc, Arc, Mutex};

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const NEW_VERSION: &str = "new-version-1111-2222-3333-444444444444";
    const TOKEN: &str = "cf-secret-token-XYZ";

    type PutRecord = (String, String, String, String, Vec<u8>);
    type DeployCall = (Vec<(String, u8)>, String);
    type Responder = Box<dyn Fn(&Request, usize) -> (u16, String) + Send + Sync>;

    fn noop(_: Duration) {}

    fn decl_text(ring: &str, approved: bool) -> String {
        let approved_line = if approved {
            "approved = { by = \"owner\", on = \"2026-12-17\", register = \"decisions/2026-12-17.md#site\" }\n"
        } else {
            ""
        };
        format!(
            "schema = 1\n\n[[target]]\nname = \"site\"\ndriver = \"cloudflare-worker\"\nprogram = \"site\"\naccount = \"0123456789abcdef0123456789abcdef\"\nworker = \"site\"\ncredential = \"cloudflare-deploy\"\nring = {ring}\n{approved_line}\n[[target.check]]\nurl = \"https://site.example.com/\"\nexpect = 200\ncontains = \"<title>\"\n"
        )
    }

    fn deployment(versions: &[(&str, u8)]) -> Deployment {
        Deployment {
            id: "dep".into(),
            created_on: "2026-12-17T00:00:00Z".into(),
            strategy: "percentage".into(),
            versions: versions
                .iter()
                .map(|(id, percentage)| Version {
                    version_id: (*id).to_owned(),
                    percentage: *percentage,
                })
                .collect(),
        }
    }

    fn has_override(request: &Request) -> Option<String> {
        request
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("cloudflare-workers-version-overrides"))
            .map(|(_, v)| v.clone())
    }

    struct FakeApi {
        forge: Forge,
        declaration: Vec<u8>,
        statuses: Mutex<Vec<NewStatus>>,
        files: Mutex<HashMap<String, Vec<u8>>>,
        gets: Mutex<Vec<String>>,
        puts: Mutex<Vec<PutRecord>>,
        ancestors: Mutex<Vec<(String, String)>>,
    }

    impl FakeApi {
        fn new(declaration: &str) -> Self {
            Self {
                forge: Forge::new(Kind::Forgejo, "https://forge.example").unwrap(),
                declaration: declaration.as_bytes().to_vec(),
                statuses: Mutex::new(Vec::new()),
                files: Mutex::new(HashMap::new()),
                gets: Mutex::new(Vec::new()),
                puts: Mutex::new(Vec::new()),
                ancestors: Mutex::new(Vec::new()),
            }
        }
        fn statuses(&self) -> Vec<NewStatus> {
            self.statuses.lock().unwrap().clone()
        }
        fn seed(&self, file: &str, bytes: Vec<u8>) {
            self.files.lock().unwrap().insert(file.to_owned(), bytes);
        }
        fn puts(&self) -> Vec<PutRecord> {
            self.puts.lock().unwrap().clone()
        }
        fn gets(&self) -> Vec<String> {
            self.gets.lock().unwrap().clone()
        }
        fn file_bytes(&self, file: &str) -> Vec<u8> {
            self.files
                .lock()
                .unwrap()
                .get(file)
                .cloned()
                .expect("seeded release file")
        }
        fn set_ancestor(&self, ancestor: &str, descendant: &str) {
            self.ancestors
                .lock()
                .unwrap()
                .push((ancestor.to_owned(), descendant.to_owned()));
        }
    }

    impl Api for FakeApi {
        fn forge(&self) -> &Forge {
            &self.forge
        }

        fn file(&self, _repo: &RepoId, path: &str, _rev: &str) -> cidf::Result<Option<Vec<u8>>> {
            assert_eq!(path, ".ci/delivery.toml");
            Ok(Some(self.declaration.clone()))
        }

        fn set_status(
            &self,
            _repo: &RepoId,
            _sha: &str,
            status: &NewStatus,
        ) -> cidf::Result<CommitStatus> {
            self.statuses.lock().unwrap().push(status.clone());
            Ok(CommitStatus {
                state: status.state,
                context: status.context.clone(),
                description: status.description.clone(),
                target_url: status.target_url.clone(),
                created: "2026-12-17T00:00:00Z".into(),
            })
        }

        fn package_get(&self, file: &cidf::PackageFile) -> cidf::Result<Option<Vec<u8>>> {
            self.gets.lock().unwrap().push(file.file.clone());
            Ok(self.files.lock().unwrap().get(&file.file).cloned())
        }

        fn package_put(&self, file: &cidf::PackageFile, bytes: &[u8]) -> cidf::Result<cidf::Put> {
            self.puts.lock().unwrap().push((
                file.owner.clone(),
                file.package.clone(),
                file.version.clone(),
                file.file.clone(),
                bytes.to_vec(),
            ));
            self.files
                .lock()
                .unwrap()
                .insert(file.file.clone(), bytes.to_vec());
            Ok(cidf::Put::Created)
        }

        fn is_ancestor(
            &self,
            _repo: &RepoId,
            ancestor: &str,
            descendant: &str,
        ) -> cidf::Result<bool> {
            Ok(self
                .ancestors
                .lock()
                .unwrap()
                .iter()
                .any(|(a, d)| a == ancestor && d == descendant))
        }
    }

    #[derive(Clone)]
    struct FakeProvider {
        deployments: Arc<Mutex<Vec<Deployment>>>,
        calls: Arc<Mutex<Vec<DeployCall>>>,
        commits: Arc<Mutex<HashMap<String, String>>>,
    }

    impl FakeProvider {
        fn new(initial: Vec<Deployment>) -> Self {
            Self {
                deployments: Arc::new(Mutex::new(initial)),
                calls: Arc::new(Mutex::new(Vec::new())),
                commits: Arc::new(Mutex::new(HashMap::new())),
            }
        }
        fn calls(&self) -> Vec<Vec<(String, u8)>> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|(versions, _)| versions.clone())
                .collect()
        }
        fn set_commit(&self, version_id: &str, commit: &str) {
            self.commits
                .lock()
                .unwrap()
                .insert(version_id.to_owned(), commit.to_owned());
        }
    }

    impl Provider for FakeProvider {
        fn deployments(&self, _account: &str, _worker: &str) -> Result<Vec<Deployment>> {
            Ok(self.deployments.lock().unwrap().clone())
        }

        fn deploy(
            &self,
            _account: &str,
            _worker: &str,
            versions: &[(String, u8)],
            message: &str,
        ) -> Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push((versions.to_vec(), message.to_owned()));
            let mut deployments = self.deployments.lock().unwrap();
            let index = deployments.len() + 1;
            deployments.insert(
                0,
                Deployment {
                    id: format!("dep-{index}"),
                    created_on: "2026-12-17T00:00:01Z".into(),
                    strategy: "percentage".into(),
                    versions: versions
                        .iter()
                        .map(|(id, percentage)| Version {
                            version_id: id.clone(),
                            percentage: *percentage,
                        })
                        .collect(),
                },
            );
            Ok(())
        }

        fn version_commit(
            &self,
            _account: &str,
            _worker: &str,
            version_id: &str,
        ) -> Result<Option<String>> {
            Ok(self.commits.lock().unwrap().get(version_id).cloned())
        }
    }

    struct CheckHttp {
        seen: Mutex<Vec<Request>>,
        calls: Mutex<usize>,
        responder: Responder,
    }

    impl CheckHttp {
        fn new<F>(responder: F) -> Self
        where
            F: Fn(&Request, usize) -> (u16, String) + Send + Sync + 'static,
        {
            Self {
                seen: Mutex::new(Vec::new()),
                calls: Mutex::new(0),
                responder: Box::new(responder),
            }
        }
        fn seen(&self) -> Vec<Request> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl Http for CheckHttp {
        fn send(&self, request: &Request) -> cidf::Result<Response> {
            self.seen.lock().unwrap().push(request.clone());
            let index = {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            let (status, body) = (self.responder)(request, index);
            Ok(Response {
                status,
                headers: Vec::new(),
                body: body.into_bytes(),
                url: request.url.clone(),
            })
        }
    }

    fn tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for (path, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            builder
                .append_data(&mut header, *path, Cursor::new(*data))
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn seed_release(api: &FakeApi) {
        seed_release_with(api, "site", "site", json!(false));
    }

    fn seed_release_with(
        api: &FakeApi,
        wrangler_name: &str,
        worker_name: &str,
        routes_declared: serde_json::Value,
    ) {
        let wrangler = format!(
            "{{\"name\":\"{wrangler_name}\",\"workers_dev\":false,\"preview_urls\":false,\"no_bundle\":true}}"
        );
        let entries: Vec<(&str, &[u8])> = vec![
            ("wrangler.json", wrangler.as_bytes()),
            ("worker/index.js", b"export default {};".as_slice()),
            (
                "assets/index.html",
                b"<!doctype html><title>site</title>".as_slice(),
            ),
        ];
        let bundle = tar_gz(&entries);
        let files: Vec<serde_json::Value> = entries
            .iter()
            .map(|(path, data)| {
                json!({
                    "path": path,
                    "sha256": release::sha256_hex(data),
                    "size": data.len(),
                })
            })
            .collect();
        let release_json = json!({
            "schema": 1,
            "kind": "worker",
            "program": "site",
            "commit": COMMIT,
            "worker_name": worker_name,
            "has_main": true,
            "wrangler_version": "4.0.0",
            "bundle": {
                "file": "bundle.tar.gz",
                "sha256": release::sha256_hex(&bundle),
                "size": bundle.len(),
            },
            "files": files,
            "routes_declared": routes_declared,
            "migrations": [],
        })
        .to_string()
        .into_bytes();
        let sums = format!(
            "{}  release.json\n{}  bundle.tar.gz\n",
            release::sha256_hex(&release_json),
            release::sha256_hex(&bundle)
        )
        .into_bytes();
        api.seed("release.json", release_json);
        api.seed("SHA256SUMS", sums);
        api.seed("bundle.tar.gz", bundle);
    }

    struct Fixture {
        root: tempfile::TempDir,
        req: DeliverRequest,
        api: Arc<FakeApi>,
        http: Arc<CheckHttp>,
        provider: FakeProvider,
        wrangler_log: PathBuf,
    }

    impl Fixture {
        fn new(
            decl: &str,
            initial: Vec<Deployment>,
            responder: impl Fn(&Request, usize) -> (u16, String) + Send + Sync + 'static,
            dry_run: bool,
        ) -> Self {
            let root = tempfile::tempdir().unwrap();
            let state_dir = root.path().join("state");
            fs::create_dir_all(&state_dir).unwrap();
            let credentials_dir = root.path().join("creds");
            fs::create_dir_all(&credentials_dir).unwrap();
            let credential_path = credentials_dir.join("cloudflare-deploy");
            fs::write(&credential_path, format!("{TOKEN}\n")).unwrap();
            fs::set_permissions(&credential_path, fs::Permissions::from_mode(0o600)).unwrap();
            let bin_dir = root.path().join("bin");
            fs::create_dir_all(&bin_dir).unwrap();
            let (wrangler, wrangler_log) = wrangler::fake_wrangler(&bin_dir, NEW_VERSION);
            let api = Arc::new(FakeApi::new(decl));
            seed_release(&api);
            let http = Arc::new(CheckHttp::new(responder));
            let provider = FakeProvider::new(initial);
            let req = DeliverRequest {
                repo: RepoId::new("owner", "repo"),
                commit: COMMIT.to_owned(),
                target: "site".to_owned(),
                run: "run-42".to_owned(),
                wrangler,
                credentials_dir,
                state_dir,
                dry_run,
                expect_sums: None,
            };
            Self {
                root,
                req,
                api,
                http,
                provider,
                wrangler_log,
            }
        }

        fn deps(&self) -> Dependencies<'_> {
            Dependencies {
                api: self.api.as_ref(),
                http: self.http.as_ref(),
            }
        }

        fn run(&self, wait: &dyn Fn(Duration)) -> Result<RunResult> {
            let provider = self.provider.clone();
            deliver(
                &self.req,
                &self.deps(),
                move |_target| Ok(Box::new(provider.clone()) as Box<dyn Provider>),
                wait,
            )
        }
    }

    fn ok_responder(_request: &Request, _index: usize) -> (u16, String) {
        (200, "<title>ok</title>".to_owned())
    }

    fn journal_puts(api: &FakeApi) -> Vec<PutRecord> {
        api.puts()
            .into_iter()
            .filter(|(_, _, _, file, _)| file.starts_with("delivery-"))
            .collect()
    }

    #[test]
    fn direct_success() {
        let fixture = Fixture::new(
            &decl_text("\"direct\"", true),
            vec![deployment(&[("old-version", 100)])],
            ok_responder,
            false,
        );
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "delivered");
        assert_eq!(result.journal.old_version.as_deref(), Some("old-version"));
        assert_eq!(result.journal.new_version.as_deref(), Some(NEW_VERSION));

        let calls = fixture.provider.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0],
            vec![("old-version".to_owned(), 100), (NEW_VERSION.to_owned(), 0)]
        );
        assert_eq!(calls[1], vec![(NEW_VERSION.to_owned(), 100)]);

        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, StatusState::Success);
        assert_eq!(statuses[0].context, "delivery/site");
        assert_eq!(statuses[0].description, "site new-vers live");

        let puts = journal_puts(&fixture.api);
        assert_eq!(puts.len(), 1);
        assert_eq!(puts[0].0, "owner");
        assert_eq!(puts[0].1, "site");
        assert_eq!(puts[0].2, COMMIT);
        assert_eq!(puts[0].3, "delivery-site-run-42.json");
        let journal: Journal = serde_json::from_slice(&puts[0].4).unwrap();
        assert_eq!(journal.schema, 1);
        assert_eq!(journal.repository, "owner/repo");
        assert_eq!(journal.outcome, "delivered");
        for step in [
            "lock",
            "declaration",
            "release",
            "current",
            "supersede",
            "upload",
            "stage",
            "verify",
            "promote",
            "verify_promoted",
        ] {
            assert!(
                journal.steps.iter().any(|s| s.step == step && s.ok),
                "missing step {step}"
            );
        }

        let seen = fixture.http.seen();
        let first = &seen[0];
        assert_eq!(
            has_override(first).as_deref(),
            Some(format!("site=\"{NEW_VERSION}\"").as_str())
        );
        let last = seen.last().unwrap();
        assert!(has_override(last).is_none());
    }

    #[test]
    fn check_failure_at_zero_percent_stops() {
        let fixture = Fixture::new(
            &decl_text("\"direct\"", true),
            vec![deployment(&[("old-version", 100)])],
            |request, _| {
                if has_override(request).is_some() {
                    (500, "bad".to_owned())
                } else {
                    (200, "<title>ok</title>".to_owned())
                }
            },
            false,
        );
        let waits = Cell::new(0usize);
        let wait = |d: Duration| {
            assert_eq!(d, Duration::from_secs(3));
            waits.set(waits.get() + 1);
        };
        let result = fixture.run(&wait).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "stopped");
        assert_eq!(waits.get(), 4);
        assert_eq!(fixture.http.seen().len(), 5);
        let calls = fixture.provider.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0],
            vec![("old-version".to_owned(), 100), (NEW_VERSION.to_owned(), 0)]
        );
        assert_eq!(calls[1], vec![("old-version".to_owned(), 100)]);
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, StatusState::Failure);
        assert_eq!(statuses[0].description, "stopped");
        assert_eq!(journal_puts(&fixture.api).len(), 1);
    }

    #[test]
    fn gradual_ten_success() {
        let fixture = Fixture::new(
            &decl_text("{ gradual = 10 }", true),
            vec![deployment(&[("old-version", 100)])],
            ok_responder,
            false,
        );
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "delivered");
        let calls = fixture.provider.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls[0],
            vec![("old-version".to_owned(), 100), (NEW_VERSION.to_owned(), 0)]
        );
        assert_eq!(
            calls[1],
            vec![(NEW_VERSION.to_owned(), 10), ("old-version".to_owned(), 90)]
        );
        assert_eq!(calls[2], vec![(NEW_VERSION.to_owned(), 100)]);
    }

    #[test]
    fn failure_after_promote_rolls_back_and_never_leaks_token() {
        let fixture = Fixture::new(
            &decl_text("\"direct\"", true),
            vec![deployment(&[("old-version", 100)])],
            |request, _| {
                if has_override(request).is_some() {
                    (200, "<title>ok</title>".to_owned())
                } else {
                    (503, "unavailable".to_owned())
                }
            },
            false,
        );
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "rolled_back");
        let calls = fixture.provider.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[2], vec![("old-version".to_owned(), 100)]);
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, StatusState::Failure);
        assert_eq!(statuses[0].description, "rolled_back");

        let journal_json = serde_json::to_string(&result.journal).unwrap();
        assert!(!journal_json.contains(TOKEN));
        assert!(!format!("{:?}", result.journal).contains(TOKEN));
        for step in &result.journal.steps {
            assert!(!step.detail.contains(TOKEN), "token in step {}", step.step);
        }
        for status in &statuses {
            assert!(!status.description.contains(TOKEN));
            assert!(!status.context.contains(TOKEN));
        }
        for (_, _, _, _, bytes) in fixture.api.puts() {
            assert!(!String::from_utf8_lossy(&bytes).contains(TOKEN));
        }
        for request in fixture.http.seen() {
            assert!(!request.url.contains(TOKEN));
            if let Some(body) = &request.body {
                assert!(!String::from_utf8_lossy(body).contains(TOKEN));
            }
            for (key, value) in &request.headers {
                if value.contains(TOKEN) {
                    assert!(
                        key.eq_ignore_ascii_case("authorization"),
                        "token in non-auth header {key}"
                    );
                }
            }
        }
        let log = fs::read_to_string(&fixture.wrangler_log).unwrap();
        let args_line = log.lines().next().unwrap();
        assert!(!args_line.contains(TOKEN), "token in argv");
        assert!(!fixture.root.path().join("journal.json").exists());
    }

    #[test]
    fn no_approval_awaits_first_activation() {
        let fixture = Fixture::new(
            &decl_text("\"direct\"", false),
            vec![deployment(&[("old-version", 100)])],
            ok_responder,
            false,
        );
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "awaiting_first_activation");
        assert!(fixture.provider.calls().is_empty());
        assert!(!fixture.wrangler_log.exists(), "wrangler must not run");
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, StatusState::Pending);
        assert_eq!(statuses[0].context, "delivery/site");
        assert_eq!(statuses[0].description, "awaiting_first_activation");
        let puts = journal_puts(&fixture.api);
        assert_eq!(puts.len(), 1);
        let journal: Journal = serde_json::from_slice(&puts[0].4).unwrap();
        assert_eq!(journal.outcome, "awaiting_first_activation");
        assert!(fixture.http.seen().is_empty());
    }

    #[test]
    fn never_deployed_worker_deploys_then_verifies_without_header() {
        let fixture = Fixture::new(
            &decl_text("\"direct\"", true),
            Vec::new(),
            |request, _| {
                if has_override(request).is_some() {
                    (400, "unexpected override".to_owned())
                } else {
                    (200, "<title>ok</title>".to_owned())
                }
            },
            false,
        );
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "delivered");
        assert_eq!(result.journal.old_version, None);
        assert_eq!(result.journal.new_version.as_deref(), Some(NEW_VERSION));
        let calls = fixture.provider.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0], vec![(NEW_VERSION.to_owned(), 100)]);
        assert!(fixture
            .http
            .seen()
            .iter()
            .all(|request| has_override(request).is_none()));
        let position = |name: &str| {
            result
                .journal
                .steps
                .iter()
                .position(|step| step.step == name)
                .unwrap()
        };
        assert!(position("upload") < position("promote"));
        assert!(position("promote") < position("verify"));
        assert!(
            !result
                .journal
                .steps
                .iter()
                .any(|step| step.step == "verify_promoted"),
            "the live deployment is verified once, without an override header"
        );
        let stage = result
            .journal
            .steps
            .iter()
            .find(|step| step.step == "stage")
            .unwrap();
        assert!(stage.ok);
        assert!(
            stage.detail.contains("no zero-percent stage possible"),
            "{}",
            stage.detail
        );
    }

    #[test]
    fn gradual_in_progress_is_refused_before_upload() {
        let fixture = Fixture::new(
            &decl_text("\"direct\"", true),
            vec![deployment(&[("old-version", 50), ("other-version", 50)])],
            ok_responder,
            false,
        );
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "failed");
        assert!(fixture.provider.calls().is_empty());
        assert!(!fixture.wrangler_log.exists(), "wrangler must not run");
        let current = result
            .journal
            .steps
            .iter()
            .find(|step| step.step == "current")
            .unwrap();
        assert!(!current.ok);
        assert!(
            current
                .detail
                .contains("a gradual deployment is in progress"),
            "{}",
            current.detail
        );
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, StatusState::Failure);
    }

    #[test]
    fn dry_run_stops_after_upload_and_writes_nothing() {
        let fixture = Fixture::new(
            &decl_text("\"direct\"", true),
            vec![deployment(&[("old-version", 100)])],
            ok_responder,
            true,
        );
        let result = fixture.run(&noop).unwrap();
        assert!(result.dry_run);
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "dry_run");
        assert_eq!(result.journal.old_version.as_deref(), Some("old-version"));
        assert_eq!(result.journal.new_version.as_deref(), Some(NEW_VERSION));
        assert!(fixture.provider.calls().is_empty());
        assert!(fixture.api.statuses().is_empty());
        assert!(fixture.api.puts().is_empty());
        assert!(fixture.http.seen().is_empty());
        let log = fs::read_to_string(&fixture.wrangler_log).unwrap();
        assert!(log.lines().next().unwrap().ends_with("--dry-run"));
    }

    #[test]
    fn lock_is_exclusive_and_blocks_a_second_holder() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("owner__repo__site.lock");
        let first = acquire_lock(&path).unwrap();
        assert_eq!(first.path(), path.as_path());

        let probe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert!(FileExt::try_lock_exclusive(&probe).is_err());

        let path2 = path.clone();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let lock = acquire_lock(&path2).unwrap();
            let _ = tx.send(lock.path().to_path_buf());
        });
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        drop(first);
        let got = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(got, path);
        handle.join().unwrap();
        assert!(FileExt::try_lock_exclusive(&probe).is_ok());
    }

    use crate::cloudflare::Provider;

    #[test]
    fn rollback_by_hand_deploys_previous_and_verifies() {
        let fixture = Fixture::new(
            &decl_text("\"direct\"", true),
            vec![
                deployment(&[("new-version", 100)]),
                deployment(&[("old-version", 100)]),
            ],
            ok_responder,
            false,
        );
        let req = RollbackRequest {
            repo: fixture.req.repo.clone(),
            commit: COMMIT.to_owned(),
            target: "site".to_owned(),
            run: "run-rollback".to_owned(),
            credentials_dir: fixture.req.credentials_dir.clone(),
            state_dir: fixture.req.state_dir.clone(),
        };
        let provider = fixture.provider.clone();
        let result = rollback(
            &req,
            &fixture.deps(),
            move |_target| Ok(Box::new(provider.clone()) as Box<dyn Provider>),
            &noop,
        )
        .unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "rolled_back_by_hand");
        assert_eq!(result.journal.old_version.as_deref(), Some("new-version"));
        assert_eq!(result.journal.new_version.as_deref(), Some("old-version"));
        let calls = fixture.provider.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0], vec![("old-version".to_owned(), 100)]);
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, StatusState::Success);
        assert_eq!(statuses[0].context, "delivery/site");
        assert_eq!(statuses[0].description, "site old-vers live");
        assert!(fixture
            .http
            .seen()
            .iter()
            .all(|request| has_override(request).is_none()));
        assert_eq!(journal_puts(&fixture.api).len(), 1);
    }

    #[test]
    fn failure_without_previous_is_failed_no_previous() {
        let fixture = Fixture::new(
            &decl_text("\"direct\"", true),
            Vec::new(),
            |_, _| (500, "bad".to_owned()),
            false,
        );
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "failed_no_previous");
        let calls = fixture.provider.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0], vec![(NEW_VERSION.to_owned(), 100)]);
        let rollback = result
            .journal
            .steps
            .iter()
            .find(|step| step.step == "rollback")
            .unwrap();
        assert!(!rollback.ok);
        assert!(
            rollback
                .detail
                .contains("no previous version to roll back to"),
            "{}",
            rollback.detail
        );
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, StatusState::Failure);
        assert_eq!(statuses[0].description, "failed_no_previous");
    }

    #[test]
    fn readable_credential_is_refused_before_upload() {
        let fixture = Fixture::new(
            &decl_text("\"direct\"", true),
            vec![deployment(&[("old-version", 100)])],
            ok_responder,
            false,
        );
        let credential_path = fixture.req.credentials_dir.join("cloudflare-deploy");
        fs::set_permissions(&credential_path, fs::Permissions::from_mode(0o644)).unwrap();
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "failed");
        let upload = result
            .journal
            .steps
            .iter()
            .find(|step| step.step == "upload")
            .unwrap();
        assert!(!upload.ok);
        assert!(
            upload.detail.contains("group or others"),
            "{}",
            upload.detail
        );
        assert!(!upload.detail.contains(TOKEN));
        assert!(fixture.provider.calls().is_empty());
        assert!(!fixture.wrangler_log.exists());
    }

    #[test]
    fn already_live_records_success_without_upload() {
        let fixture = Fixture::new(
            &decl_text("\"direct\"", true),
            vec![deployment(&[("old-version", 100)])],
            ok_responder,
            false,
        );
        fixture.provider.set_commit("old-version", COMMIT);
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "already_live");
        assert_eq!(result.journal.old_version.as_deref(), Some("old-version"));
        assert_eq!(result.journal.new_version, None);
        assert!(fixture.provider.calls().is_empty());
        assert!(!fixture.wrangler_log.exists(), "wrangler must not run");
        assert!(fixture.http.seen().is_empty());
        assert!(!fixture.api.gets().iter().any(|f| f == "release.json"));
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, StatusState::Success);
        assert_eq!(statuses[0].description, "site already live");
        let supersede = result
            .journal
            .steps
            .iter()
            .find(|step| step.step == "supersede")
            .unwrap();
        assert!(supersede.ok);
        assert!(!result
            .journal
            .steps
            .iter()
            .any(|step| step.step == "release"));
    }

    #[test]
    fn superseded_by_descendant_records_success_without_upload() {
        let live = "a".repeat(40);
        let fixture = Fixture::new(
            &decl_text("\"direct\"", true),
            vec![deployment(&[("old-version", 100)])],
            ok_responder,
            false,
        );
        fixture.provider.set_commit("old-version", &live);
        fixture.api.set_ancestor(COMMIT, &live);
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "superseded");
        assert!(fixture.provider.calls().is_empty());
        assert!(!fixture.wrangler_log.exists(), "wrangler must not run");
        assert!(fixture.http.seen().is_empty());
        assert!(!fixture.api.gets().iter().any(|f| f == "release.json"));
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, StatusState::Success);
        assert_eq!(
            statuses[0].description,
            format!("superseded by {}", &live[..12])
        );
        let supersede = result
            .journal
            .steps
            .iter()
            .find(|step| step.step == "supersede")
            .unwrap();
        assert!(supersede.ok);
    }

    #[test]
    fn hand_deployed_live_version_continues() {
        let fixture = Fixture::new(
            &decl_text("\"direct\"", true),
            vec![deployment(&[("old-version", 100)])],
            ok_responder,
            false,
        );
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "delivered");
        assert_eq!(fixture.provider.calls().len(), 2);
        let supersede = result
            .journal
            .steps
            .iter()
            .find(|step| step.step == "supersede")
            .unwrap();
        assert!(supersede.ok);
        assert!(
            supersede.detail.contains("no commit recorded"),
            "{}",
            supersede.detail
        );
    }

    #[test]
    fn unrelated_or_older_live_commit_continues() {
        let live = "b".repeat(40);
        let fixture = Fixture::new(
            &decl_text("\"direct\"", true),
            vec![deployment(&[("old-version", 100)])],
            ok_responder,
            false,
        );
        fixture.provider.set_commit("old-version", &live);
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "delivered");
        assert_eq!(fixture.provider.calls().len(), 2);
        let supersede = result
            .journal
            .steps
            .iter()
            .find(|step| step.step == "supersede")
            .unwrap();
        assert!(supersede.ok);
        assert!(
            supersede.detail.contains("not a descendant"),
            "{}",
            supersede.detail
        );
    }

    fn expect_sums_file(api: &FakeApi, include: &[&str], path: &Path) {
        let mut text = String::new();
        for name in ["release.json", "bundle.tar.gz", "SHA256SUMS"] {
            if include.contains(&name) {
                text.push_str(&format!(
                    "{}  {}\n",
                    release::sha256_hex(&api.file_bytes(name)),
                    name
                ));
            }
        }
        fs::write(path, text).unwrap();
    }

    #[test]
    fn expect_sums_match_passes() {
        let mut fixture = Fixture::new(
            &decl_text("\"direct\"", true),
            vec![deployment(&[("old-version", 100)])],
            ok_responder,
            false,
        );
        let path = fixture.root.path().join("build-SHA256SUMS");
        expect_sums_file(
            &fixture.api,
            &["release.json", "bundle.tar.gz", "SHA256SUMS"],
            &path,
        );
        fixture.req.expect_sums = Some(path);
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "delivered");
        assert!(result
            .journal
            .steps
            .iter()
            .any(|step| step.step == "release" && step.ok));
    }

    #[test]
    fn expect_sums_one_differing_byte_is_refused() {
        let mut fixture = Fixture::new(
            &decl_text("\"direct\"", true),
            vec![deployment(&[("old-version", 100)])],
            ok_responder,
            false,
        );
        let path = fixture.root.path().join("build-SHA256SUMS");
        expect_sums_file(
            &fixture.api,
            &["release.json", "bundle.tar.gz", "SHA256SUMS"],
            &path,
        );
        let mut bundle = fixture.api.file_bytes("bundle.tar.gz");
        bundle[0] ^= 1;
        fixture.api.seed("bundle.tar.gz", bundle);
        fixture.req.expect_sums = Some(path);
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "failed");
        let release_step = result
            .journal
            .steps
            .iter()
            .find(|step| step.step == "release")
            .unwrap();
        assert!(!release_step.ok);
        assert!(
            release_step
                .detail
                .contains("release bytes differ from the build journal"),
            "{}",
            release_step.detail
        );
        assert!(fixture.provider.calls().is_empty());
        assert!(!fixture.wrangler_log.exists(), "wrangler must not run");
    }

    #[test]
    fn expect_sums_missing_line_is_refused() {
        let mut fixture = Fixture::new(
            &decl_text("\"direct\"", true),
            vec![deployment(&[("old-version", 100)])],
            ok_responder,
            false,
        );
        let path = fixture.root.path().join("build-SHA256SUMS");
        expect_sums_file(&fixture.api, &["release.json", "bundle.tar.gz"], &path);
        fixture.req.expect_sums = Some(path);
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "failed");
        let release_step = result
            .journal
            .steps
            .iter()
            .find(|step| step.step == "release")
            .unwrap();
        assert!(!release_step.ok);
        assert!(
            release_step
                .detail
                .contains("release bytes differ from the build journal"),
            "{}",
            release_step.detail
        );
        assert!(!fixture.wrangler_log.exists(), "wrangler must not run");
    }

    #[test]
    fn declared_routes_are_noted_in_release_step() {
        let fixture = Fixture::new(
            &decl_text("\"direct\"", true),
            vec![deployment(&[("old-version", 100)])],
            ok_responder,
            false,
        );
        seed_release_with(&fixture.api, "site", "site", json!(["site.example.com/*"]));
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        let release_step = result
            .journal
            .steps
            .iter()
            .find(|step| step.step == "release")
            .unwrap();
        assert!(release_step.ok);
        assert!(
            release_step.detail.contains("site.example.com/*")
                && release_step.detail.contains("OpenTofu"),
            "{}",
            release_step.detail
        );
    }
}
