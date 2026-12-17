//! The delivery and rollback runs as ordered steps over the traits.

use crate::checks;
use crate::cloudflare::{Deployment, Provider};
use crate::decl::{self, Target};
use crate::journal::{self, Journal, Step};
use crate::release;
use crate::secret::Secret;
use crate::wrangler::{self, WranglerUpload};
use crate::{Error, Result, Store};
use cidf::http::Http;
use cidf::model::{NewStatus, StatusState};
use cidf::{Api, RepoId};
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
    pub store: &'a dyn Store,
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
            "delivered" | "awaiting_first_activation" | "dry_run" | "rolled_back_by_hand"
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
            self.deps.store.package_put(
                &self.repo.owner,
                &self.target.program,
                self.commit,
                &file,
                &bytes,
            )?;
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

    let release = match release::fetch_and_unpack(
        deps.store,
        &req.repo.owner,
        &target.program,
        &req.commit,
        &target.worker,
    ) {
        Ok(release) => release,
        Err(e) => {
            r.fail("release", e.to_string());
            return r.finish(
                "failed",
                None,
                None,
                Some((StatusState::Failure, "failed".into())),
            );
        }
    };
    r.ok(
        "release",
        format!(
            "release {} verified and unpacked ({} files)",
            req.commit,
            release.files.len()
        ),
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

    if let Some(old_id) = &old {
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
    } else {
        r.ok(
            "stage",
            "skipped: no zero-percent stage possible without a previous version",
        );
    }

    let override_version = if old.is_some() {
        Some(new_version.as_str())
    } else {
        None
    };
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
        if old.is_some() {
            "checks passed on the new version through the version override header"
        } else {
            "checks passed on the new version without an override header"
        },
    );

    let gradual = target.ring.gradual_percent();
    if let Some(percent) = gradual {
        if let Some(old_id) = &old {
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
            if let Err(e) =
                checks::verify_rounds(deps.http, &target.checks, &target.worker, 3, wait)
            {
                r.fail("promote", format!("gradual verification failed: {e}"));
                return r.after_failure(&old, &new_version, "rolled_back");
            }
            r.ok(
                "verify_gradual",
                format!("checks passed 3 times without the override header at {percent}%"),
            );
        }
    }

    let promote_versions = [(new_version.clone(), 100u8)];
    let promoted =
        r.provider()
            .deploy(&target.account, &target.worker, &promote_versions, &req.run);
    if let Err(e) = promoted {
        r.fail("promote", e.to_string());
        return r.after_failure(&old, &new_version, "rolled_back");
    }
    let promote_detail = match (gradual, &old) {
        (Some(percent), Some(_)) => {
            format!("deployed {new_version} at 100% after a {percent}% gradual step")
        }
        (Some(_), None) => {
            format!("deployed {new_version} at 100% (no previous version to split with)")
        }
        (None, _) => format!("deployed {new_version} at 100%"),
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
    }

    impl FakeApi {
        fn new(declaration: &str) -> Self {
            Self {
                forge: Forge::new(Kind::Forgejo, "https://forge.example").unwrap(),
                declaration: declaration.as_bytes().to_vec(),
                statuses: Mutex::new(Vec::new()),
            }
        }
        fn statuses(&self) -> Vec<NewStatus> {
            self.statuses.lock().unwrap().clone()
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
    }

    struct MemStore {
        files: Mutex<HashMap<String, Vec<u8>>>,
        puts: Mutex<Vec<PutRecord>>,
    }

    impl MemStore {
        fn new() -> Self {
            Self {
                files: Mutex::new(HashMap::new()),
                puts: Mutex::new(Vec::new()),
            }
        }
        fn seed(&self, file: &str, bytes: Vec<u8>) {
            self.files.lock().unwrap().insert(file.to_owned(), bytes);
        }
        fn puts(&self) -> Vec<PutRecord> {
            self.puts.lock().unwrap().clone()
        }
    }

    impl Store for MemStore {
        fn package_get(
            &self,
            _owner: &str,
            _package: &str,
            _version: &str,
            file: &str,
        ) -> Result<Vec<u8>> {
            self.files
                .lock()
                .unwrap()
                .get(file)
                .cloned()
                .ok_or_else(|| Error::Store(format!("missing {file}")))
        }

        fn package_put(
            &self,
            owner: &str,
            package: &str,
            version: &str,
            file: &str,
            bytes: &[u8],
        ) -> Result<()> {
            self.puts.lock().unwrap().push((
                owner.to_owned(),
                package.to_owned(),
                version.to_owned(),
                file.to_owned(),
                bytes.to_vec(),
            ));
            self.files
                .lock()
                .unwrap()
                .insert(file.to_owned(), bytes.to_vec());
            Ok(())
        }
    }

    #[derive(Clone)]
    struct FakeProvider {
        deployments: Arc<Mutex<Vec<Deployment>>>,
        calls: Arc<Mutex<Vec<DeployCall>>>,
    }

    impl FakeProvider {
        fn new(initial: Vec<Deployment>) -> Self {
            Self {
                deployments: Arc::new(Mutex::new(initial)),
                calls: Arc::new(Mutex::new(Vec::new())),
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

    fn seed_release(store: &MemStore) {
        let entries: Vec<(&str, &[u8])> = vec![
            (
                "wrangler.json",
                br#"{"name":"site","workers_dev":false,"no_bundle":true}"#.as_slice(),
            ),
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
            "worker_name": "site",
            "has_main": true,
            "wrangler_version": "4.0.0",
            "bundle": {
                "file": "bundle.tar.gz",
                "sha256": release::sha256_hex(&bundle),
                "size": bundle.len(),
            },
            "files": files,
            "routes_declared": false,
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
        store.seed("release.json", release_json);
        store.seed("SHA256SUMS", sums);
        store.seed("bundle.tar.gz", bundle);
    }

    struct Fixture {
        root: tempfile::TempDir,
        req: DeliverRequest,
        api: Arc<FakeApi>,
        store: Arc<MemStore>,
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
            let store = Arc::new(MemStore::new());
            seed_release(&store);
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
            };
            Self {
                root,
                req,
                api,
                store,
                http,
                provider,
                wrangler_log,
            }
        }

        fn deps(&self) -> Dependencies<'_> {
            Dependencies {
                api: self.api.as_ref(),
                store: self.store.as_ref(),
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

    fn journal_puts(store: &MemStore) -> Vec<PutRecord> {
        store
            .puts()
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

        let puts = journal_puts(&fixture.store);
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
        assert_eq!(journal_puts(&fixture.store).len(), 1);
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
        for (_, _, _, _, bytes) in fixture.store.puts() {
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
        let puts = journal_puts(&fixture.store);
        assert_eq!(puts.len(), 1);
        let journal: Journal = serde_json::from_slice(&puts[0].4).unwrap();
        assert_eq!(journal.outcome, "awaiting_first_activation");
        assert!(fixture.http.seen().is_empty());
    }

    #[test]
    fn never_deployed_worker_succeeds_without_header() {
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
        assert!(fixture.store.puts().is_empty());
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
        assert_eq!(journal_puts(&fixture.store).len(), 1);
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
        assert!(fixture.provider.calls().is_empty());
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
}
