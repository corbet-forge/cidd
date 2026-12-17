//! The delivery and rollback runs as ordered steps over the traits.

use crate::checks;
use crate::cloudflare::{Deployment, Provider};
use crate::decl::{self, Target};
use crate::journal::{self, Journal, Step};
use crate::permit::{self, Permit, PermitTarget};
use crate::release;
use crate::secret::Secret;
use crate::uploader::{self, UploadRequest, Uploader};
use crate::{Error, Result};
use cidf::http::Http;
use cidf::model::{NewStatus, StatusState};
use cidf::{Api, PackageFile, RepoId};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How strict the run is about `--expect-sums`: the operator mode requires it, CI makes it optional.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Operator,
    Ci,
}

/// An exclusive, blocking lock on one Worker's lock file. Released when dropped.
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

/// Take the exclusive lock at `path`, blocking until it is free.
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
    pub permit: Permit,
    pub credentials_dir: PathBuf,
    pub state_dir: PathBuf,
    pub dry_run: bool,
    pub expect_sums: Option<PathBuf>,
    pub mode: Mode,
    pub deadline_secs: u64,
    pub interrupt: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Clone)]
pub struct RollbackRequest {
    pub repo: RepoId,
    pub commit: String,
    pub target: String,
    pub run: String,
    pub to_version: String,
    pub permit: Permit,
    pub credentials_dir: PathBuf,
    pub state_dir: PathBuf,
    pub deadline_secs: u64,
    pub interrupt: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Clone)]
pub struct RunResult {
    pub journal: Journal,
    pub ok: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunState {
    run: String,
    repository: String,
    commit: String,
    old: String,
    new: String,
    step: String,
}

enum CasOutcome {
    Deployed,
    /// The write's answer was lost, but re-reading the list showed the requested deployment as the
    /// newest one; `head` was updated to it.
    Applied,
    Mismatch,
    /// The write definitely did not take effect: the re-read showed the previous head unchanged, or
    /// the write was never attempted.
    NotApplied(String),
    /// The write failed and the outcome is unknown or the new deployment may be serving.
    Failed(String),
}

struct Runner<'a> {
    deps: &'a Dependencies<'a>,
    repo: &'a RepoId,
    commit: &'a str,
    run: &'a str,
    target: &'a Target,
    permit: &'a PermitTarget,
    dry_run: bool,
    uploader: Option<&'a dyn Uploader>,
    deadline: Duration,
    wait: &'a dyn Fn(Duration),
    clock: &'a dyn Fn() -> Duration,
    provider: Option<Box<dyn Provider>>,
    journal: Journal,
    _lock: TargetLock,
    head: Option<Deployment>,
    state_path: PathBuf,
    state_active: bool,
    state_confirmed: bool,
    state_old: Option<String>,
    state_new: Option<String>,
    interrupt: Arc<AtomicBool>,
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

    fn remove_state(&mut self) {
        if self.state_active {
            let _ = fs::remove_file(&self.state_path);
            self.state_active = false;
        }
    }

    fn write_state(&mut self, step: &str) -> std::result::Result<(), String> {
        let (Some(old), Some(new)) = (&self.state_old, &self.state_new) else {
            return Ok(());
        };
        let state = RunState {
            run: self.run.to_owned(),
            repository: self.repo.to_string(),
            commit: self.commit.to_owned(),
            old: old.clone(),
            new: new.clone(),
            step: step.to_owned(),
        };
        let bytes = serde_json::to_vec_pretty(&state).map_err(|e| e.to_string())?;
        let parent = self
            .state_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let file_name = self
            .state_path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| "state path has no file name".to_owned())?;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp_path = parent.join(format!(".{file_name}.{}.{unique}.tmp", std::process::id()));
        let written = (|| -> std::io::Result<()> {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&tmp_path)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp_path, &self.state_path)?;
            File::open(parent)?.sync_all()?;
            Ok(())
        })();
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp_path);
            return Err(e.to_string());
        }
        self.state_active = true;
        Ok(())
    }

    fn update_state(&mut self, step: &str) {
        let _ = self.write_state(step);
    }

    fn finish(
        &mut self,
        outcome: &str,
        old: Option<String>,
        new: Option<String>,
        status: Option<(StatusState, String)>,
    ) -> Result<RunResult> {
        let keep_state = self.state_active && !self.state_confirmed && outcome != "delivered";
        if !keep_state {
            self.remove_state();
        }
        self.journal.finish(outcome, old, new);
        let ok = matches!(
            outcome,
            "delivered"
                | "not_permitted"
                | "dry_run"
                | "rolled_back_by_hand"
                | "already_live"
                | "superseded"
        );
        if !self.dry_run {
            publish_journal(
                self.deps,
                self.repo,
                self.commit,
                &self.target.name,
                &self.target.program,
                self.run,
                &self.journal,
                status,
            )?;
        }
        Ok(RunResult {
            journal: self.journal.clone(),
            ok,
            dry_run: self.dry_run,
        })
    }

    fn failure(
        &mut self,
        outcome: &str,
        old: Option<String>,
        new: Option<String>,
        description: &str,
    ) -> Result<RunResult> {
        self.finish(
            outcome,
            old,
            new,
            Some((StatusState::Failure, description.to_owned())),
        )
    }

    fn cas_deploy(&mut self, versions: &[(String, f64)]) -> CasOutcome {
        let Some(expected) = self.head.clone() else {
            return CasOutcome::Mismatch;
        };
        let current = match self
            .provider()
            .deployments(&self.permit.account, &self.permit.worker)
        {
            Ok(deployments) => deployments,
            Err(e) => return CasOutcome::NotApplied(e.to_string()),
        };
        match current.first() {
            Some(newest) if same_deployment_id(newest, &expected) => {}
            _ => return CasOutcome::Mismatch,
        }
        match self.provider().deploy(
            &self.permit.account,
            &self.permit.worker,
            versions,
            self.run,
        ) {
            Ok(answer) => {
                if !answer.id.is_empty() {
                    self.head = Some(answer);
                    return CasOutcome::Deployed;
                }
                match self
                    .provider()
                    .deployments(&self.permit.account, &self.permit.worker)
                {
                    Ok(list) => match list.first() {
                        Some(newest) if same_version_set(&newest.versions, versions) => {
                            self.head = Some(newest.clone());
                            CasOutcome::Deployed
                        }
                        Some(newest) if same_deployment_id(newest, &expected) => {
                            CasOutcome::NotApplied(
                                "the deployment answer had no id and the deployments list still shows the previous deployment"
                                    .into(),
                            )
                        }
                        _ => CasOutcome::Failed(
                            "the deployment answer had no id and the deployments list does not show the requested versions"
                                .into(),
                        ),
                    },
                    Err(e) => CasOutcome::Failed(format!(
                        "the deployment answer had no id and the deployments list could not be read: {e}"
                    )),
                }
            }
            Err(e) => {
                let message = e.to_string();
                match self
                    .provider()
                    .deployments(&self.permit.account, &self.permit.worker)
                {
                    Ok(list) => match list.first() {
                        Some(newest)
                            if !same_deployment_id(newest, &expected)
                                && same_version_set(&newest.versions, versions) =>
                        {
                            self.head = Some(newest.clone());
                            CasOutcome::Applied
                        }
                        Some(newest) if same_deployment_id(newest, &expected) => {
                            CasOutcome::NotApplied(message)
                        }
                        _ => CasOutcome::Failed(message),
                    },
                    Err(_) => CasOutcome::Failed(message),
                }
            }
        }
    }

    fn cas_mismatch(&mut self, old: Option<String>, new: Option<String>) -> Result<RunResult> {
        self.fail("cas", "the Worker changed under this run");
        self.failure("failed", old, new, "the Worker changed under this run")
    }

    fn state_conflict(&mut self, detail: String) -> Result<RunResult> {
        self.fail("restore", detail);
        let description = format!(
            "state_conflict: the unfinished-run state file for target {} requires an operator decision",
            self.target.name
        );
        self.finish(
            "state_conflict",
            None,
            None,
            Some((StatusState::Failure, description)),
        )
    }

    fn serving_now(&mut self) -> String {
        match self
            .provider()
            .deployments(&self.permit.account, &self.permit.worker)
        {
            Ok(deployments) => deployments
                .first()
                .map(describe_deployment)
                .unwrap_or_else(|| "no deployment".into()),
            Err(e) => format!("unknown ({e})"),
        }
    }

    fn rollback_after_failure(
        &mut self,
        old: &str,
        new: &str,
        outcome: &str,
        reason: Option<String>,
    ) -> Result<RunResult> {
        let retry_delays = [1u64, 4, 10];
        let mut last_error = String::from("deploy failed");
        let mut deployed = false;
        let mut secret_changed = false;
        for attempt in 0..=retry_delays.len() {
            if attempt > 0 {
                (self.wait)(Duration::from_secs(retry_delays[attempt - 1]));
            }
            match self.cas_deploy(&[(old.to_owned(), 100.0)]) {
                CasOutcome::Deployed | CasOutcome::Applied => {
                    deployed = true;
                    break;
                }
                CasOutcome::Mismatch => {
                    last_error = "the Worker changed under this run".into();
                }
                CasOutcome::NotApplied(error) | CasOutcome::Failed(error) => {
                    if is_secret_changed_refusal(&error) {
                        secret_changed = true;
                        last_error = error;
                        break;
                    }
                    last_error = error;
                }
            }
        }
        if deployed {
            self.state_confirmed = true;
            self.ok("rollback", format!("deployed {old} at 100%"));
            let description = reason.unwrap_or_else(|| outcome.to_owned());
            return self.finish(
                outcome,
                Some(old.to_owned()),
                Some(new.to_owned()),
                Some((StatusState::Failure, description)),
            );
        }
        let serving = self.serving_now();
        let detail = if secret_changed {
            format!(
                "rollback to {old} refused because a secret changed since {old} was deployed; an operator must decide (cidd does not force the rollback); serving {serving}"
            )
        } else {
            format!("rollback to {old} failed after 3 retries ({last_error}); serving {serving}")
        };
        self.fail("rollback", detail);
        let description = if secret_changed {
            format!(
                "rollback_failed: a secret changed since {old} was deployed, an operator must decide; {serving} is serving"
            )
        } else {
            format!("rollback_failed: {serving} is serving")
        };
        self.finish(
            "rollback_failed",
            Some(old.to_owned()),
            Some(new.to_owned()),
            Some((StatusState::Failure, description)),
        )
    }

    fn interrupted_rollback(&mut self, old: &str, new: &str) -> Result<RunResult> {
        self.fail("interrupt", "interrupted by SIGTERM/SIGINT");
        self.rollback_after_failure(old, new, "interrupted", None)
    }

    fn interrupt_if_requested(
        &mut self,
        old: Option<&str>,
        new: Option<&str>,
    ) -> Option<Result<RunResult>> {
        if !self.interrupt.load(Ordering::SeqCst) {
            return None;
        }
        self.fail("interrupt", "interrupted by SIGTERM/SIGINT");
        match (old, new) {
            (Some(old), Some(new)) => {
                Some(self.rollback_after_failure(old, new, "interrupted", None))
            }
            _ => Some(self.finish(
                "interrupted",
                old.map(str::to_owned),
                new.map(str::to_owned),
                Some((StatusState::Failure, "interrupted".into())),
            )),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn publish_journal(
    deps: &Dependencies<'_>,
    repo: &RepoId,
    commit: &str,
    target: &str,
    program: &str,
    run: &str,
    journal: &Journal,
    status: Option<(StatusState, String)>,
) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(journal)?;
    let file = journal::file_name(target, run);
    let package_file = PackageFile::new(&repo.owner, program, commit, file)?;
    deps.api.package_put(&package_file, &bytes)?;
    if let Some((state, description)) = status {
        let new_status = NewStatus {
            state,
            context: journal::status_context(target),
            description,
            target_url: None,
        };
        deps.api.set_status(repo, commit, &new_status)?;
    }
    Ok(())
}

fn read_declaration(deps: &Dependencies<'_>, repo: &RepoId, commit: &str) -> Result<Vec<u8>> {
    match deps.api.file(repo, ".ci/delivery.toml", commit) {
        Ok(Some(bytes)) => Ok(bytes),
        Ok(None) => Err(Error::Declaration(
            "no .ci/delivery.toml at this commit".into(),
        )),
        Err(e) => Err(Error::Forge(e)),
    }
}

fn not_permitted(
    deps: &Dependencies<'_>,
    repo: &RepoId,
    commit: &str,
    target_name: &str,
    run: &str,
    started: String,
) -> Result<RunResult> {
    let raw = match read_declaration(deps, repo, commit) {
        Ok(raw) => raw,
        Err(e) => {
            return early_failure(
                deps,
                repo,
                commit,
                target_name,
                target_name,
                target_name,
                run,
                started,
                None,
                "declaration",
                e.to_string(),
            );
        }
    };
    let declaration = match decl::Declaration::parse(&raw) {
        Ok(declaration) => declaration,
        Err(e) => {
            return early_failure(
                deps,
                repo,
                commit,
                target_name,
                target_name,
                target_name,
                run,
                started,
                None,
                "declaration",
                e.to_string(),
            );
        }
    };
    let target = match declaration.target(target_name) {
        Ok(target) => target.clone(),
        Err(e) => {
            return early_failure(
                deps,
                repo,
                commit,
                target_name,
                target_name,
                target_name,
                run,
                started,
                None,
                "declaration",
                e.to_string(),
            );
        }
    };
    let mut journal = Journal::new(
        repo.to_string(),
        commit.to_owned(),
        target.name.clone(),
        target.name.clone(),
        run.to_owned(),
        target.driver.clone(),
        started,
    );
    journal.steps.push(Step::ok(
        "declaration",
        format!("target {} with driver {}", target.name, target.driver),
    ));
    journal.steps.push(Step::failed(
        "permit",
        format!("no permit entry for {repo} target {}", target.name),
    ));
    journal.finish("not_permitted", None, None);
    publish_journal(
        deps,
        repo,
        commit,
        &target.name,
        &target.program,
        run,
        &journal,
        Some((
            StatusState::Pending,
            "awaiting the operator's permit".to_owned(),
        )),
    )?;
    Ok(RunResult {
        journal,
        ok: true,
        dry_run: false,
    })
}

#[allow(clippy::too_many_arguments)]
fn early_failure(
    deps: &Dependencies<'_>,
    repo: &RepoId,
    commit: &str,
    target_name: &str,
    worker: &str,
    program: &str,
    run: &str,
    started: String,
    lock_step: Option<Step>,
    failed_step: &str,
    detail: String,
) -> Result<RunResult> {
    let mut journal = Journal::new(
        repo.to_string(),
        commit.to_owned(),
        target_name.to_owned(),
        worker.to_owned(),
        run.to_owned(),
        "cloudflare-worker",
        started,
    );
    if let Some(step) = lock_step {
        journal.steps.push(step);
    }
    journal.steps.push(Step::failed(failed_step, detail));
    journal.finish("failed", None, None);
    publish_journal(
        deps,
        repo,
        commit,
        target_name,
        program,
        run,
        &journal,
        Some((StatusState::Failure, "failed".to_owned())),
    )?;
    Ok(RunResult {
        journal,
        ok: false,
        dry_run: false,
    })
}

pub fn validate_run_id(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(Error::Input(format!(
            "run id {:?} must match [A-Za-z0-9._-]{{1,64}}",
            value
        )));
    }
    Ok(())
}

pub fn validate_target_name(value: &str) -> Result<()> {
    if !decl::is_name(value) {
        return Err(Error::Input(format!(
            "target {:?} must match [a-z0-9-]+",
            value
        )));
    }
    Ok(())
}

pub fn validate_commit(value: &str) -> Result<()> {
    if !is_commit(value) {
        return Err(Error::Input(format!(
            "commit {:?} is not 40 hex characters",
            value
        )));
    }
    Ok(())
}

fn is_commit(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn short_version(id: &str) -> String {
    id.chars().take(8).collect()
}

/// The version at 100% of one deployment, or an error if the deployment splits traffic.
pub fn version_at_100(deployment: &Deployment) -> std::result::Result<String, String> {
    let positive: Vec<_> = deployment
        .versions
        .iter()
        .filter(|v| v.percentage > 0.0)
        .collect();
    let split = deployment
        .versions
        .iter()
        .any(|v| v.percentage > 0.0 && v.percentage < 100.0)
        || positive.len() > 1;
    if split {
        return Err("a gradual deployment is in progress".into());
    }
    match positive.as_slice() {
        [only] if only.percentage == 100.0 => Ok(only.version_id.clone()),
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

fn describe_deployment(deployment: &Deployment) -> String {
    if let Ok(version) = version_at_100(deployment) {
        return format!("{version} at 100%");
    }
    if deployment.versions.is_empty() {
        return "no versions".into();
    }
    let mut parts: Vec<String> = deployment
        .versions
        .iter()
        .map(|v| format!("{} at {}%", v.version_id, v.percentage))
        .collect();
    parts.sort();
    parts.join(", ")
}

fn same_deployment_id(a: &Deployment, b: &Deployment) -> bool {
    !a.id.is_empty() && a.id == b.id
}

fn same_version_set(actual: &[crate::cloudflare::Version], requested: &[(String, f64)]) -> bool {
    let mut actual: Vec<(String, u64)> = actual
        .iter()
        .map(|v| (v.version_id.clone(), v.percentage.to_bits()))
        .collect();
    let mut requested: Vec<(String, u64)> = requested
        .iter()
        .map(|(id, percentage)| (id.clone(), percentage.to_bits()))
        .collect();
    actual.sort();
    actual.dedup();
    requested.sort();
    requested.dedup();
    actual == requested
}

fn is_secret_changed_refusal(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("10220")
        || (lower.contains("secret") && (lower.contains("changed") || lower.contains("modified")))
}

fn identity_url(permit: &PermitTarget, target: &Target) -> String {
    format!("https://{}{}", permit.hosts[0], target.identity)
}

fn validate_declaration_against_permit(
    target: &Target,
    permit: &PermitTarget,
) -> std::result::Result<(), String> {
    if target.driver != "cloudflare-worker" {
        return Err(format!(
            "driver {:?} is not \"cloudflare-worker\"",
            target.driver
        ));
    }
    if permit.program != target.program {
        return Err(format!(
            "declaration program {:?} does not match permit program {:?}",
            target.program, permit.program
        ));
    }
    for check in &target.checks {
        let Some(host) = decl::https_url_host(&check.url) else {
            return Err(format!("check url {:?} must be an https URL", check.url));
        };
        if !permit
            .hosts
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&host))
        {
            return Err(format!(
                "check url {:?} host {host:?} is not permitted for target {}",
                check.url, target.name
            ));
        }
    }
    Ok(())
}

fn safe_relative_path(value: &str, label: &str) -> std::result::Result<(), String> {
    let path = Path::new(value);
    if path.is_absolute() {
        return Err(format!("{label} {value:?} must be a relative path"));
    }
    for component in path.components() {
        match component {
            std::path::Component::Normal(part) => {
                if part.as_encoded_bytes().starts_with(b".") {
                    return Err(format!("{label} {value:?} must not contain dotfiles"));
                }
            }
            _ => return Err(format!("{label} {value:?} must be a clean relative path")),
        }
    }
    Ok(())
}

type UploadShape = (
    Option<String>,
    Option<String>,
    Vec<String>,
    Option<serde_json::Value>,
);

fn upload_shape(flat: &serde_json::Value) -> std::result::Result<UploadShape, String> {
    let main = match flat.get("main") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(path)) => {
            safe_relative_path(path, "main")?;
            Some(path.clone())
        }
        Some(_) => return Err("wrangler.json main must be a string".into()),
    };
    let compatibility_date = match flat.get("compatibility_date") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(date)) => Some(date.clone()),
        Some(_) => return Err("wrangler.json compatibility_date must be a string".into()),
    };
    let compatibility_flags = match flat.get("compatibility_flags") {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(serde_json::Value::Array(items)) => {
            let mut flags = Vec::with_capacity(items.len());
            for item in items {
                let flag = item.as_str().ok_or_else(|| {
                    "wrangler.json compatibility_flags must be strings".to_owned()
                })?;
                flags.push(flag.to_owned());
            }
            flags
        }
        Some(_) => return Err("wrangler.json compatibility_flags must be a list".into()),
    };
    // Only the routing settings wrangler sends as `metadata.assets.config` (wrangler 4.175.0 cli.js 63073-63080).
    let assets = match flat.get("assets") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => {
            let object = value
                .as_object()
                .ok_or_else(|| "wrangler.json assets must be an object".to_owned())?;
            if let Some(directory) = object.get("directory") {
                if directory.as_str() != Some("assets") {
                    return Err(
                        "wrangler.json assets.directory must be \"assets\" (the release layout)"
                            .into(),
                    );
                }
            }
            let mut config = serde_json::Map::new();
            for key in ["html_handling", "not_found_handling", "run_worker_first"] {
                if let Some(setting) = object.get(key).filter(|v| !v.is_null()) {
                    config.insert(key.to_owned(), setting.clone());
                }
            }
            Some(serde_json::Value::Object(config))
        }
    };
    Ok((main, compatibility_date, compatibility_flags, assets))
}

/// Deliver one release to one target.
pub fn deliver<F>(
    req: &DeliverRequest,
    deps: &Dependencies<'_>,
    make_provider: F,
    uploader: &dyn Uploader,
    wait: &dyn Fn(Duration),
) -> Result<RunResult>
where
    F: FnOnce(&PermitTarget) -> Result<Box<dyn Provider>>,
{
    let start = Instant::now();
    let clock = || start.elapsed();
    deliver_with_clock(req, deps, make_provider, uploader, wait, &clock)
}

/// Deliver one release using an injected elapsed-time clock (tests use a virtual clock).
pub fn deliver_with_clock<'a, F>(
    req: &'a DeliverRequest,
    deps: &'a Dependencies<'a>,
    make_provider: F,
    uploader: &'a dyn Uploader,
    wait: &'a dyn Fn(Duration),
    clock: &'a dyn Fn() -> Duration,
) -> Result<RunResult>
where
    F: FnOnce(&PermitTarget) -> Result<Box<dyn Provider>>,
{
    validate_run_id(&req.run)?;
    validate_target_name(&req.target)?;
    validate_commit(&req.commit)?;
    // A package agrees only with itself; the sums must come from a source the repository cannot write,
    // so they are required in every mode (the binary refuses earlier too).
    if req.expect_sums.is_none() {
        return Err(Error::Input(
            "--expect-sums is required in every mode".into(),
        ));
    }
    let started = journal::now();
    let repository = req.repo.to_string();
    let Some(permit) = req.permit.find(&repository, &req.target).cloned() else {
        return not_permitted(deps, &req.repo, &req.commit, &req.target, &req.run, started);
    };

    let lock_path = req
        .state_dir
        .join(format!("{}__{}.lock", permit.account, permit.worker));
    let lock = match acquire_lock(&lock_path) {
        Ok(lock) => lock,
        Err(e) => {
            eprintln!("lock error for target {}: {e}", req.target);
            return early_failure(
                deps,
                &req.repo,
                &req.commit,
                &req.target,
                &permit.worker,
                &permit.program,
                &req.run,
                started,
                None,
                "lock",
                format!("cannot take the exclusive lock for target {}", req.target),
            );
        }
    };
    let lock_step = Step::ok(
        "lock",
        format!("exclusive lock for Worker {}", permit.worker),
    );

    let raw = match read_declaration(deps, &req.repo, &req.commit) {
        Ok(raw) => raw,
        Err(e) => {
            return early_failure(
                deps,
                &req.repo,
                &req.commit,
                &req.target,
                &permit.worker,
                &permit.program,
                &req.run,
                started.clone(),
                Some(lock_step.clone()),
                "declaration",
                e.to_string(),
            );
        }
    };
    let declaration = match decl::Declaration::parse(&raw) {
        Ok(declaration) => declaration,
        Err(e) => {
            return early_failure(
                deps,
                &req.repo,
                &req.commit,
                &req.target,
                &permit.worker,
                &permit.program,
                &req.run,
                started.clone(),
                Some(lock_step.clone()),
                "declaration",
                e.to_string(),
            );
        }
    };
    let target = match declaration.target(&req.target) {
        Ok(target) => target.clone(),
        Err(e) => {
            return early_failure(
                deps,
                &req.repo,
                &req.commit,
                &req.target,
                &permit.worker,
                &permit.program,
                &req.run,
                started.clone(),
                Some(lock_step.clone()),
                "declaration",
                e.to_string(),
            );
        }
    };

    let mut journal = Journal::new(
        repository.clone(),
        req.commit.clone(),
        target.name.clone(),
        permit.worker.clone(),
        req.run.clone(),
        target.driver.clone(),
        started,
    );
    journal.steps.push(lock_step);

    let state_path = req
        .state_dir
        .join(format!("{}__{}.run.json", permit.account, permit.worker));
    let interrupt = req
        .interrupt
        .clone()
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));

    let mut r = Runner {
        deps,
        repo: &req.repo,
        commit: &req.commit,
        run: &req.run,
        target: &target,
        permit: &permit,
        dry_run: req.dry_run,
        uploader: Some(uploader),
        deadline: Duration::from_secs(req.deadline_secs),
        wait,
        clock,
        provider: None,
        journal,
        _lock: lock,
        head: None,
        state_path,
        state_active: false,
        state_confirmed: false,
        state_old: None,
        state_new: None,
        interrupt,
    };

    if let Err(message) = validate_declaration_against_permit(&target, &permit) {
        r.fail("declaration", message);
        return r.failure("failed", None, None, "failed");
    }
    r.ok(
        "declaration",
        format!(
            "target {} with driver cloudflare-worker, program {} and permitted hosts",
            target.name, target.program
        ),
    );

    match make_provider(&permit) {
        Ok(provider) => r.provider = Some(provider),
        Err(e) => {
            r.fail("current", e.to_string());
            return r.failure("failed", None, None, "failed");
        }
    }

    let mut deployments = match r.provider().deployments(&permit.account, &permit.worker) {
        Ok(deployments) => deployments,
        Err(e) => {
            r.fail("current", e.to_string());
            return r.failure("failed", None, None, "failed");
        }
    };
    if deployments.is_empty() {
        r.fail(
            "current",
            "the Worker does not exist or was never deployed: OpenTofu creates it; delivery only adds versions",
        );
        return r.failure("failed", None, None, "failed");
    }

    if r.state_path.exists() {
        let state: RunState = match fs::read(&r.state_path)
            .map_err(|e| e.to_string())
            .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|e| e.to_string()))
        {
            Ok(state) => state,
            Err(e) => {
                return r.state_conflict(format!(
                    "cannot read unfinished run state file for target {}: {e}; an operator must decide (remove or repair the file)",
                    r.target.name
                ));
            }
        };
        let newest_contains_new = deployments.first().is_some_and(|deployment| {
            deployment
                .versions
                .iter()
                .any(|version| version.version_id == state.new)
        });
        if !newest_contains_new {
            let already_old = deployments.first().is_some_and(|deployment| {
                version_at_100(deployment).ok().as_deref() == Some(state.old.as_str())
            });
            if already_old {
                match fs::remove_file(&r.state_path) {
                    Ok(()) => r.ok(
                        "restore",
                        format!(
                            "the newest deployment already serves {} at 100%; removed the unfinished-run state file from run {}",
                            state.old, state.run
                        ),
                    ),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => r.ok(
                        "restore",
                        format!(
                            "the newest deployment already serves {} at 100%; no unfinished-run state file from run {} remained",
                            state.old, state.run
                        ),
                    ),
                    Err(e) => {
                        r.fail(
                            "restore",
                            format!(
                                "cannot remove the unfinished-run state file from run {}: {e}",
                                state.run
                            ),
                        );
                        return r.failure("failed", Some(state.old), Some(state.new), "failed");
                    }
                }
            } else {
                let newest = deployments
                    .first()
                    .map(describe_deployment)
                    .unwrap_or_else(|| "unknown".into());
                return r.state_conflict(format!(
                    "unfinished run state file for target {} says the unfinished run {} left {} in place, but the newest deployment ({newest}) does not contain {}; an operator must decide (remove the state file or resolve the deployment)",
                    r.target.name, state.run, state.new, state.new
                ));
            }
        } else {
            r.head = deployments.first().cloned();
            match r.cas_deploy(&[(state.old.clone(), 100.0)]) {
                CasOutcome::Deployed | CasOutcome::Applied => {
                    r.ok(
                        "restore",
                        format!(
                            "restored {} at 100% from unfinished run {}",
                            state.old, state.run
                        ),
                    );
                }
                CasOutcome::Mismatch => {
                    return r.cas_mismatch(Some(state.old), Some(state.new));
                }
                CasOutcome::NotApplied(e) | CasOutcome::Failed(e) => {
                    r.fail("restore", e);
                    return r.failure("failed", Some(state.old), Some(state.new), "failed");
                }
            }
            deployments = match r.provider().deployments(&permit.account, &permit.worker) {
                Ok(deployments) => deployments,
                Err(e) => {
                    r.fail("current", e.to_string());
                    return r.failure("failed", None, None, "failed");
                }
            };
            let _ = fs::remove_file(&r.state_path);
        }
    }

    let old = match current_version(&deployments) {
        Ok(Some(version)) => version,
        Ok(None) => {
            r.fail(
                "current",
                "the Worker does not exist or was never deployed: OpenTofu creates it; delivery only adds versions",
            );
            return r.failure("failed", None, None, "failed");
        }
        Err(message) => {
            r.fail("current", message);
            return r.failure("failed", None, None, "failed");
        }
    };
    r.head = deployments.first().cloned();
    r.ok("current", format!("current version {old} at 100%"));

    let live_commit = match r
        .provider()
        .version_commit(&permit.account, &permit.worker, &old)
    {
        Ok(commit) => commit,
        Err(e) => {
            r.fail("supersede", e.to_string());
            return r.failure("failed", Some(old), None, "failed");
        }
    };
    if let Some(live) = live_commit {
        if live.eq_ignore_ascii_case(&req.commit) {
            r.ok(
                "supersede",
                format!("live version {old} is already commit {live}"),
            );
            return r.finish(
                "already_live",
                Some(old),
                None,
                Some((
                    StatusState::Success,
                    format!("{} already live", permit.worker),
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
                    Some(old),
                    None,
                    Some((
                        StatusState::Success,
                        format!("superseded by {}", &live[..12]),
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
            Err(cidf::Error::Status { status: 404, .. }) => r.ok(
                "supersede",
                format!("live commit {live} is unknown to the forge; continuing with a note"),
            ),
            Err(e) => {
                r.fail("supersede", e.to_string());
                return r.failure("failed", Some(old), None, "failed");
            }
        }
    } else {
        r.ok(
            "supersede",
            format!("live version {old} has no commit recorded; continuing"),
        );
    }

    let release = match release::fetch_and_unpack(
        deps.api,
        &req.repo.owner,
        &target.program,
        &req.commit,
        &permit.worker,
        req.expect_sums.as_deref(),
    ) {
        Ok(release) => release,
        Err(e) => {
            r.fail("release", e.to_string());
            return r.failure("failed", Some(old), None, "failed");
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

    let bindings = match permit::permitted_bindings(&release.wrangler, &permit) {
        Ok(bindings) => {
            r.ok("bindings", "all release bindings are permitted");
            bindings
        }
        Err(e) => {
            r.fail("bindings", e.to_string());
            return r.failure("failed", Some(old), None, "failed");
        }
    };
    let (main, compatibility_date, compatibility_flags, assets) =
        match upload_shape(&release.wrangler) {
            Ok(shape) => shape,
            Err(e) => {
                r.fail("bindings", e);
                return r.failure("failed", Some(old), None, "failed");
            }
        };

    if let Err(e) = Secret::from_file(req.credentials_dir.join(&permit.credential)) {
        r.fail("upload", e.to_string());
        return r.failure("failed", Some(old), None, "failed");
    }
    if let Some(result) = r.interrupt_if_requested(Some(&old), None) {
        return result;
    }

    let upload_request = UploadRequest {
        account: permit.account.clone(),
        worker: permit.worker.clone(),
        credential: permit.credential.clone(),
        dir: release.dir.path().to_path_buf(),
        main,
        compatibility_date,
        compatibility_flags,
        bindings,
        assets_config: assets,
        tag: uploader::version_tag(&req.commit),
        message: uploader::version_message(&req.commit, &req.run),
    };
    let new_version = match r
        .uploader
        .expect("uploader is installed")
        .upload(&upload_request)
    {
        Ok(id) => id,
        Err(e) => {
            r.fail("upload", e.to_string());
            return r.failure("failed", Some(old), None, "failed");
        }
    };
    r.ok("upload", format!("uploaded version {new_version}"));

    if req.dry_run {
        return r.finish("dry_run", Some(old), Some(new_version), None);
    }
    if r.interrupt.load(Ordering::SeqCst) {
        r.fail("interrupt", "interrupted by SIGTERM/SIGINT");
        return r.finish(
            "interrupted",
            Some(old),
            Some(new_version),
            Some((StatusState::Failure, "interrupted".into())),
        );
    }
    let pending = NewStatus {
        state: StatusState::Pending,
        context: journal::status_context(&target.name),
        description: format!("delivering {}", uploader::version_tag(&req.commit)),
        target_url: None,
    };
    if let Err(e) = deps.api.set_status(&req.repo, &req.commit, &pending) {
        r.fail("status", e.to_string());
        return r.failure("failed", Some(old), Some(new_version), "failed");
    }

    r.state_old = Some(old.clone());
    r.state_new = Some(new_version.clone());
    if let Err(e) = r.write_state("stage") {
        r.fail("state", e);
        return r.failure("failed", Some(old), Some(new_version), "failed");
    }

    match r.cas_deploy(&[(old.clone(), 100.0), (new_version.clone(), 0.0)]) {
        CasOutcome::Deployed => {
            r.ok(
                "stage",
                format!("staged {old} at 100% and {new_version} at 0%"),
            );
        }
        CasOutcome::Applied => {
            r.ok(
                "stage",
                format!("staged {old} at 100% and {new_version} at 0% (answer lost; confirmed by the deployments list)"),
            );
        }
        CasOutcome::Mismatch => {
            r.remove_state();
            return r.cas_mismatch(Some(old), Some(new_version));
        }
        CasOutcome::NotApplied(e) => {
            r.remove_state();
            r.fail("stage", e);
            return r.failure("failed", Some(old), Some(new_version), "failed");
        }
        CasOutcome::Failed(e) => {
            r.fail("stage", e);
            return r.failure("failed", Some(old), Some(new_version), "failed");
        }
    }
    if let Some(result) = r.interrupt_if_requested(Some(&old), Some(&new_version)) {
        return result;
    }

    r.update_state("verify");
    let url = identity_url(&permit, &target);
    let needles = [req.commit.as_str(), new_version.as_str()];
    let clock = r.clock;
    let wait_fn = r.wait;
    let interrupt_flag = r.interrupt.clone();
    let verify_start = clock();
    let wait_result = checks::wait_for_identity(
        deps.http,
        &url,
        &permit.worker,
        Some(&new_version),
        &needles,
        r.deadline,
        wait_fn,
        clock,
        Some(interrupt_flag.as_ref()),
    );
    if let Err(e) = wait_result {
        if interrupt_flag.load(Ordering::SeqCst) {
            return r.interrupted_rollback(&old, &new_version);
        }
        r.fail("verify", e.clone());
        return r.rollback_after_failure(&old, &new_version, "stopped", Some(e));
    }
    let remaining = r
        .deadline
        .saturating_sub(clock().saturating_sub(verify_start));
    let checks_result = checks::verify_checks(
        deps.http,
        &target.checks,
        &permit.worker,
        Some(&new_version),
        remaining,
        wait_fn,
        clock,
        Some(interrupt_flag.as_ref()),
    );
    if let Err(e) = checks_result {
        if interrupt_flag.load(Ordering::SeqCst) {
            return r.interrupted_rollback(&old, &new_version);
        }
        r.fail("verify", e.to_string());
        return r.rollback_after_failure(&old, &new_version, "stopped", None);
    }
    r.ok(
        "verify",
        format!("identity answered version {new_version}; checks passed through the version override header"),
    );
    if let Some(result) = r.interrupt_if_requested(Some(&old), Some(&new_version)) {
        return result;
    }

    r.update_state("promote");
    match r.cas_deploy(&[(new_version.clone(), 100.0)]) {
        CasOutcome::Deployed => {
            r.ok("promote", format!("deployed {new_version} at 100%"));
        }
        CasOutcome::Applied => {
            r.fail(
                "promote",
                format!(
                    "the promote answer was lost although the deployments list shows {new_version} at 100%; rolling back"
                ),
            );
            return r.rollback_after_failure(&old, &new_version, "rolled_back", None);
        }
        CasOutcome::Mismatch => {
            return r.cas_mismatch(Some(old), Some(new_version));
        }
        CasOutcome::NotApplied(e) | CasOutcome::Failed(e) => {
            r.fail("promote", e);
            return r.rollback_after_failure(&old, &new_version, "rolled_back", None);
        }
    }
    if let Some(result) = r.interrupt_if_requested(Some(&old), Some(&new_version)) {
        return result;
    }

    r.update_state("verify_promoted");
    let verify_start = clock();
    let wait_result = checks::wait_for_identity(
        deps.http,
        &url,
        &permit.worker,
        None,
        &needles,
        r.deadline,
        wait_fn,
        clock,
        Some(interrupt_flag.as_ref()),
    );
    if let Err(e) = wait_result {
        if interrupt_flag.load(Ordering::SeqCst) {
            return r.interrupted_rollback(&old, &new_version);
        }
        r.fail("verify_promoted", e);
        return r.rollback_after_failure(&old, &new_version, "rolled_back", None);
    }
    let remaining = r
        .deadline
        .saturating_sub(clock().saturating_sub(verify_start));
    let checks_result = checks::verify_checks(
        deps.http,
        &target.checks,
        &permit.worker,
        None,
        remaining,
        wait_fn,
        clock,
        Some(interrupt_flag.as_ref()),
    );
    if let Err(e) = checks_result {
        if interrupt_flag.load(Ordering::SeqCst) {
            return r.interrupted_rollback(&old, &new_version);
        }
        r.fail("verify_promoted", e.to_string());
        return r.rollback_after_failure(&old, &new_version, "rolled_back", None);
    }
    r.ok(
        "verify_promoted",
        format!(
            "identity answered version {new_version} and checks passed without an override header"
        ),
    );
    if let Some(result) = r.interrupt_if_requested(Some(&old), Some(&new_version)) {
        return result;
    }

    let description = format!("{} {} live", permit.worker, short_version(&new_version));
    r.finish(
        "delivered",
        Some(old),
        Some(new_version),
        Some((StatusState::Success, description)),
    )
}

/// Roll back by hand to an explicit version id, accepting a split newest deployment.
pub fn rollback<F>(
    req: &RollbackRequest,
    deps: &Dependencies<'_>,
    make_provider: F,
    wait: &dyn Fn(Duration),
) -> Result<RunResult>
where
    F: FnOnce(&PermitTarget) -> Result<Box<dyn Provider>>,
{
    let start = Instant::now();
    let clock = || start.elapsed();
    rollback_with_clock(req, deps, make_provider, wait, &clock)
}

/// Roll back by hand using an injected elapsed-time clock.
pub fn rollback_with_clock<'a, F>(
    req: &'a RollbackRequest,
    deps: &'a Dependencies<'a>,
    make_provider: F,
    wait: &'a dyn Fn(Duration),
    clock: &'a dyn Fn() -> Duration,
) -> Result<RunResult>
where
    F: FnOnce(&PermitTarget) -> Result<Box<dyn Provider>>,
{
    validate_run_id(&req.run)?;
    validate_target_name(&req.target)?;
    validate_commit(&req.commit)?;
    if req.to_version.is_empty()
        || req
            .to_version
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(Error::Input(
            "--to-version must be a non-empty version id".into(),
        ));
    }
    let started = journal::now();
    let repository = req.repo.to_string();
    let Some(permit) = req.permit.find(&repository, &req.target).cloned() else {
        return not_permitted(deps, &req.repo, &req.commit, &req.target, &req.run, started);
    };

    let lock_path = req
        .state_dir
        .join(format!("{}__{}.lock", permit.account, permit.worker));
    let lock = match acquire_lock(&lock_path) {
        Ok(lock) => lock,
        Err(e) => {
            eprintln!("lock error for target {}: {e}", req.target);
            return early_failure(
                deps,
                &req.repo,
                &req.commit,
                &req.target,
                &permit.worker,
                &permit.program,
                &req.run,
                started,
                None,
                "lock",
                format!("cannot take the exclusive lock for target {}", req.target),
            );
        }
    };
    let lock_step = Step::ok(
        "lock",
        format!("exclusive lock for Worker {}", permit.worker),
    );

    let raw = match read_declaration(deps, &req.repo, &req.commit) {
        Ok(raw) => raw,
        Err(e) => {
            return early_failure(
                deps,
                &req.repo,
                &req.commit,
                &req.target,
                &permit.worker,
                &permit.program,
                &req.run,
                started.clone(),
                Some(lock_step.clone()),
                "declaration",
                e.to_string(),
            );
        }
    };
    let declaration = match decl::Declaration::parse(&raw) {
        Ok(declaration) => declaration,
        Err(e) => {
            return early_failure(
                deps,
                &req.repo,
                &req.commit,
                &req.target,
                &permit.worker,
                &permit.program,
                &req.run,
                started.clone(),
                Some(lock_step.clone()),
                "declaration",
                e.to_string(),
            );
        }
    };
    let target = match declaration.target(&req.target) {
        Ok(target) => target.clone(),
        Err(e) => {
            return early_failure(
                deps,
                &req.repo,
                &req.commit,
                &req.target,
                &permit.worker,
                &permit.program,
                &req.run,
                started.clone(),
                Some(lock_step.clone()),
                "declaration",
                e.to_string(),
            );
        }
    };

    let mut journal = Journal::new(
        repository,
        req.commit.clone(),
        target.name.clone(),
        permit.worker.clone(),
        req.run.clone(),
        target.driver.clone(),
        started,
    );
    journal.steps.push(lock_step);

    let state_path = req
        .state_dir
        .join(format!("{}__{}.run.json", permit.account, permit.worker));
    let interrupt = req
        .interrupt
        .clone()
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));

    let mut r = Runner {
        deps,
        repo: &req.repo,
        commit: &req.commit,
        run: &req.run,
        target: &target,
        permit: &permit,
        dry_run: false,
        uploader: None,
        deadline: Duration::from_secs(req.deadline_secs),
        wait,
        clock,
        provider: None,
        journal,
        _lock: lock,
        head: None,
        state_path,
        state_active: false,
        state_confirmed: false,
        state_old: None,
        state_new: None,
        interrupt,
    };

    if let Err(message) = validate_declaration_against_permit(&target, &permit) {
        r.fail("declaration", message);
        return r.failure("failed", None, None, "failed");
    }
    r.ok(
        "declaration",
        format!(
            "target {} with driver cloudflare-worker, program {} and permitted hosts",
            target.name, target.program
        ),
    );

    match make_provider(&permit) {
        Ok(provider) => r.provider = Some(provider),
        Err(e) => {
            r.fail("current", e.to_string());
            return r.failure("failed", None, None, "failed");
        }
    }

    let deployments = match r.provider().deployments(&permit.account, &permit.worker) {
        Ok(deployments) => deployments,
        Err(e) => {
            r.fail("current", e.to_string());
            return r.failure("failed", None, None, "failed");
        }
    };
    let Some(newest) = deployments.first() else {
        r.fail(
            "current",
            "the Worker does not exist or was never deployed: OpenTofu creates it; delivery only adds versions",
        );
        return r.failure("failed", None, None, "failed");
    };
    let current = describe_deployment(newest);
    r.head = Some(newest.clone());
    r.ok("current", format!("current deployment {current}"));

    match r.cas_deploy(&[(req.to_version.clone(), 100.0)]) {
        CasOutcome::Deployed => {
            r.ok("rollback", format!("deployed {} at 100%", req.to_version));
        }
        CasOutcome::Applied => {
            r.ok(
                "rollback",
                format!(
                    "deployed {} at 100% (answer lost; confirmed by the deployments list)",
                    req.to_version
                ),
            );
        }
        CasOutcome::Mismatch => {
            return r.cas_mismatch(Some(current), Some(req.to_version.clone()));
        }
        CasOutcome::NotApplied(e) | CasOutcome::Failed(e) => {
            r.fail("rollback", e);
            return r.failure(
                "failed",
                Some(current),
                Some(req.to_version.clone()),
                "failed",
            );
        }
    }

    let version_commit = r
        .provider()
        .version_commit(&permit.account, &permit.worker, &req.to_version)
        .ok()
        .flatten();
    let mut needles = vec![req.to_version.as_str()];
    if let Some(commit) = &version_commit {
        needles.push(commit.as_str());
    }
    let url = identity_url(&permit, &target);
    let clock = r.clock;
    let wait_fn = r.wait;
    let interrupt_flag = r.interrupt.clone();
    let verify_start = clock();
    let wait_result = checks::wait_for_identity(
        deps.http,
        &url,
        &permit.worker,
        None,
        &needles,
        r.deadline,
        wait_fn,
        clock,
        Some(interrupt_flag.as_ref()),
    );
    if let Err(e) = wait_result {
        r.fail("verify", e);
        return r.failure(
            "failed",
            Some(current),
            Some(req.to_version.clone()),
            "failed",
        );
    }
    let remaining = r
        .deadline
        .saturating_sub(clock().saturating_sub(verify_start));
    if let Err(e) = checks::verify_checks(
        deps.http,
        &target.checks,
        &permit.worker,
        None,
        remaining,
        wait_fn,
        clock,
        Some(interrupt_flag.as_ref()),
    ) {
        r.fail("verify", e.to_string());
        return r.failure(
            "failed",
            Some(current),
            Some(req.to_version.clone()),
            "failed",
        );
    }
    r.ok(
        "verify",
        format!(
            "identity answered version {} and checks passed without an override header",
            req.to_version
        ),
    );

    match fs::remove_file(&r.state_path) {
        Ok(()) => r.ok(
            "state",
            format!(
                "cleared unfinished-run state file for target {} after the confirmed rollback",
                r.target.name
            ),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            r.ok("state", "no unfinished-run state file to clear");
        }
        Err(e) => {
            eprintln!(
                "cannot clear unfinished-run state file for target {}: {e}: {}",
                r.target.name,
                r.state_path.display()
            );
            r.fail(
                "state",
                format!(
                    "cannot clear unfinished-run state file for target {}: {e}",
                    r.target.name
                ),
            );
            return r.failure(
                "failed",
                Some(current),
                Some(req.to_version.clone()),
                "failed",
            );
        }
    }

    let description = format!("{} {} live", permit.worker, short_version(&req.to_version));
    r.finish(
        "rolled_back_by_hand",
        Some(current),
        Some(req.to_version.clone()),
        Some((StatusState::Success, description)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloudflare::Version;
    use cidf::http::{Request, Response};
    use cidf::model::CommitStatus;
    use cidf::{Forge, Kind};
    use serde_json::json;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const OLD_VERSION: &str = "old-version";
    const NEW_VERSION: &str = "new-version-1111-2222-3333-444444444444";
    const TOKEN: &str = "cf-secret-token-XYZ";
    const ACCOUNT: &str = "fedcba9876543210fedcba9876543210";
    const HOST: &str = "site.example.com";
    const IDENTITY_URL: &str = "https://site.example.com/__release.txt";

    type PutRecord = (String, String, String, String, Vec<u8>);
    type VersionList = Vec<(String, f64)>;
    type DeployCall = (VersionList, String);
    type Responder = Box<dyn Fn(&Request, usize) -> (u16, String) + Send + Sync>;

    fn noop(_: Duration) {}

    fn decl_text() -> String {
        format!(
            "schema = 1\n\n[[target]]\nname = \"site\"\ndriver = \"cloudflare-worker\"\nprogram = \"site\"\nidentity = \"/__release.txt\"\n\n[[target.check]]\nurl = \"https://{HOST}/\"\nexpect = 200\ncontains = \"<title>\"\n"
        )
    }

    fn permit_json() -> String {
        format!(
            r#"{{
              "schema": 1,
              "targets": [{{
                "repository": "owner/repo",
                "target": "site",
                "program": "site",
                "account": "{ACCOUNT}",
                "worker": "site",
                "credential": "cloudflare-deploy",
                "bindings": {{
                  "plain_text": true, "json": true, "assets": true,
                  "version_metadata": true, "ai": false,
                  "d1": ["db-1"], "kv": ["kv-1"], "r2": ["bucket-1"],
                  "services": ["api"], "queues": ["jobs"],
                  "analytics_engine": ["metrics"],
                  "durable_objects": [{{"class_name": "Room", "script_name": null}}]
                }},
                "hosts": ["{HOST}"]
              }}]
            }}"#
        )
    }

    fn parse_permit(text: &str) -> Permit {
        Permit::parse(text.as_bytes()).unwrap()
    }

    fn deployment(versions: &[(&str, f64)]) -> Deployment {
        Deployment {
            id: format!(
                "dep-{}",
                versions
                    .iter()
                    .map(|(id, _)| *id)
                    .collect::<Vec<_>>()
                    .join("-")
            ),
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
        declaration: Mutex<Option<Vec<u8>>>,
        statuses: Mutex<Vec<NewStatus>>,
        files: Mutex<HashMap<String, Vec<u8>>>,
        gets: Mutex<Vec<String>>,
        puts: Mutex<Vec<PutRecord>>,
        ancestors: Mutex<Vec<(String, String)>>,
        compare_404: Mutex<bool>,
        file_calls: Mutex<usize>,
        events: Mutex<Vec<String>>,
    }

    impl FakeApi {
        fn new(declaration: &str) -> Self {
            Self {
                forge: Forge::new(Kind::Forgejo, "https://forge.example").unwrap(),
                declaration: Mutex::new(Some(declaration.as_bytes().to_vec())),
                statuses: Mutex::new(Vec::new()),
                files: Mutex::new(HashMap::new()),
                gets: Mutex::new(Vec::new()),
                puts: Mutex::new(Vec::new()),
                ancestors: Mutex::new(Vec::new()),
                compare_404: Mutex::new(false),
                file_calls: Mutex::new(0),
                events: Mutex::new(Vec::new()),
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
        fn file_calls(&self) -> usize {
            *self.file_calls.lock().unwrap()
        }
        fn events(&self) -> Vec<String> {
            self.events.lock().unwrap().clone()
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
        fn fail_compare_404(&self) {
            *self.compare_404.lock().unwrap() = true;
        }
        fn remove_declaration(&self) {
            *self.declaration.lock().unwrap() = None;
        }
        fn set_declaration(&self, text: &str) {
            *self.declaration.lock().unwrap() = Some(text.as_bytes().to_vec());
        }
    }

    impl Api for FakeApi {
        fn forge(&self) -> &Forge {
            &self.forge
        }

        fn file(&self, _repo: &RepoId, path: &str, _rev: &str) -> cidf::Result<Option<Vec<u8>>> {
            assert_eq!(path, ".ci/delivery.toml");
            *self.file_calls.lock().unwrap() += 1;
            Ok(self.declaration.lock().unwrap().clone())
        }

        fn set_status(
            &self,
            _repo: &RepoId,
            _sha: &str,
            status: &NewStatus,
        ) -> cidf::Result<CommitStatus> {
            self.statuses.lock().unwrap().push(status.clone());
            self.events.lock().unwrap().push("status".to_owned());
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
            self.events
                .lock()
                .unwrap()
                .push(format!("put:{}", file.file));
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
            if *self.compare_404.lock().unwrap() {
                return Err(cidf::Error::Status {
                    status: 404,
                    body: "a commit was not found".into(),
                });
            }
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
        fail_versions: Arc<Mutex<Vec<VersionList>>>,
        fail_secret_versions: Arc<Mutex<Vec<VersionList>>>,
        lost_answer_versions: Arc<Mutex<Vec<VersionList>>>,
        idless_answer_versions: Arc<Mutex<Vec<VersionList>>>,
        sort_list_versions: Arc<Mutex<bool>>,
        fraction_list_created_on: Arc<Mutex<bool>>,
        external_after_deploy: Arc<Mutex<Option<VersionList>>>,
        interrupt_after_deploy: Arc<Mutex<Option<Arc<AtomicBool>>>>,
        deployments_calls: Arc<Mutex<usize>>,
        external_at_deployments_call: Arc<Mutex<Option<(usize, VersionList)>>>,
        fail_deployments_at_call: Arc<Mutex<Option<usize>>>,
        next_id: Arc<Mutex<usize>>,
    }

    impl FakeProvider {
        fn new(initial: Vec<Deployment>) -> Self {
            Self {
                deployments: Arc::new(Mutex::new(initial)),
                calls: Arc::new(Mutex::new(Vec::new())),
                commits: Arc::new(Mutex::new(HashMap::new())),
                fail_versions: Arc::new(Mutex::new(Vec::new())),
                fail_secret_versions: Arc::new(Mutex::new(Vec::new())),
                lost_answer_versions: Arc::new(Mutex::new(Vec::new())),
                idless_answer_versions: Arc::new(Mutex::new(Vec::new())),
                sort_list_versions: Arc::new(Mutex::new(false)),
                fraction_list_created_on: Arc::new(Mutex::new(false)),
                external_after_deploy: Arc::new(Mutex::new(None)),
                interrupt_after_deploy: Arc::new(Mutex::new(None)),
                deployments_calls: Arc::new(Mutex::new(0)),
                external_at_deployments_call: Arc::new(Mutex::new(None)),
                fail_deployments_at_call: Arc::new(Mutex::new(None)),
                next_id: Arc::new(Mutex::new(0)),
            }
        }
        fn pattern(versions: &[(&str, f64)]) -> VersionList {
            versions
                .iter()
                .map(|(id, p)| ((*id).to_owned(), *p))
                .collect()
        }
        fn calls(&self) -> Vec<VersionList> {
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
        fn set_fail_versions(&self, versions: &[(&str, f64)]) {
            self.fail_versions
                .lock()
                .unwrap()
                .push(Self::pattern(versions));
        }
        fn set_fail_secret_versions(&self, versions: &[(&str, f64)]) {
            self.fail_secret_versions
                .lock()
                .unwrap()
                .push(Self::pattern(versions));
        }
        fn set_lost_answer_versions(&self, versions: &[(&str, f64)]) {
            self.lost_answer_versions
                .lock()
                .unwrap()
                .push(Self::pattern(versions));
        }
        fn set_idless_answer_versions(&self, versions: &[(&str, f64)]) {
            self.idless_answer_versions
                .lock()
                .unwrap()
                .push(Self::pattern(versions));
        }
        fn sort_list_versions_by_percentage(&self) {
            *self.sort_list_versions.lock().unwrap() = true;
        }
        fn fraction_list_created_on(&self) {
            *self.fraction_list_created_on.lock().unwrap() = true;
        }
        fn external_after_next(&self, versions: &[(&str, f64)]) {
            *self.external_after_deploy.lock().unwrap() = Some(Self::pattern(versions));
        }
        fn interrupt_after_next(&self, flag: Arc<AtomicBool>) {
            *self.interrupt_after_deploy.lock().unwrap() = Some(flag);
        }
        fn external_at_deployments_call(&self, call: usize, versions: &[(&str, f64)]) {
            *self.external_at_deployments_call.lock().unwrap() =
                Some((call, Self::pattern(versions)));
        }
        fn fail_deployments_at_call(&self, call: usize) {
            *self.fail_deployments_at_call.lock().unwrap() = Some(call);
        }
    }

    impl Provider for FakeProvider {
        fn deployments(&self, _account: &str, _worker: &str) -> Result<Vec<Deployment>> {
            let call = {
                let mut calls = self.deployments_calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            if *self.fail_deployments_at_call.lock().unwrap() == Some(call) {
                return Err(Error::Http(format!(
                    "deployments list failed on call {call}"
                )));
            }
            let mut list = self.deployments.lock().unwrap().clone();
            let external = {
                let mut hook = self.external_at_deployments_call.lock().unwrap();
                if hook.as_ref().is_some_and(|(at, _)| *at == call) {
                    hook.take().map(|(_, versions)| versions)
                } else {
                    None
                }
            };
            if let Some(external) = external {
                list.insert(
                    0,
                    Deployment {
                        id: format!("external-call-{call}"),
                        created_on: "2026-12-17T00:00:02Z".into(),
                        strategy: "percentage".into(),
                        versions: external
                            .iter()
                            .map(|(id, percentage)| Version {
                                version_id: id.clone(),
                                percentage: *percentage,
                            })
                            .collect(),
                    },
                );
            }
            for deployment in &mut list {
                if *self.sort_list_versions.lock().unwrap() {
                    deployment.versions.sort_by(|a, b| {
                        a.percentage
                            .partial_cmp(&b.percentage)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                }
                if *self.fraction_list_created_on.lock().unwrap() {
                    deployment.created_on = deployment.created_on.replace('Z', ".123456Z");
                }
            }
            Ok(list)
        }

        fn deploy(
            &self,
            _account: &str,
            _worker: &str,
            versions: &[(String, f64)],
            message: &str,
        ) -> Result<Deployment> {
            self.calls
                .lock()
                .unwrap()
                .push((versions.to_vec(), message.to_owned()));
            if self
                .fail_secret_versions
                .lock()
                .unwrap()
                .iter()
                .any(|pattern| pattern == versions)
            {
                return Err(Error::Cloudflare {
                    code: 10220,
                    message: "The following secrets have changed: API_TOKEN".into(),
                });
            }
            if self
                .fail_versions
                .lock()
                .unwrap()
                .iter()
                .any(|pattern| pattern == versions)
            {
                return Err(Error::Cloudflare {
                    code: 10000,
                    message: "deployment failed".into(),
                });
            }
            let mut deployments = self.deployments.lock().unwrap();
            let index = {
                let mut next = self.next_id.lock().unwrap();
                *next += 1;
                *next
            };
            let make = |id: String, versions: &[(String, f64)]| Deployment {
                id,
                created_on: "2026-12-17T00:00:01Z".into(),
                strategy: "percentage".into(),
                versions: versions
                    .iter()
                    .map(|(id, percentage)| Version {
                        version_id: id.clone(),
                        percentage: *percentage,
                    })
                    .collect(),
            };
            let written = make(format!("dep-{index}"), versions);
            deployments.insert(0, written.clone());
            if let Some(external) = self.external_after_deploy.lock().unwrap().take() {
                deployments.insert(0, make(format!("external-{index}"), &external));
            }
            if let Some(flag) = self.interrupt_after_deploy.lock().unwrap().take() {
                flag.store(true, Ordering::SeqCst);
            }
            if self
                .lost_answer_versions
                .lock()
                .unwrap()
                .iter()
                .any(|pattern| pattern == versions)
            {
                return Err(Error::Http("request failed: timed out".into()));
            }
            if self
                .idless_answer_versions
                .lock()
                .unwrap()
                .iter()
                .any(|pattern| pattern == versions)
            {
                let mut idless = written;
                idless.id.clear();
                return Ok(idless);
            }
            Ok(written)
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

    fn default_wrangler(name: &str) -> serde_json::Value {
        json!({
            "name": name,
            "workers_dev": false,
            "preview_urls": false,
            "no_bundle": true,
            "main": "worker/index.js",
            "compatibility_date": "2026-12-17",
            "compatibility_flags": ["nodejs_compat"],
            "vars": {"PUBLIC": "hello"},
            "kv_namespaces": [{"binding": "KV", "id": "kv-1"}]
        })
    }

    fn seed_release(api: &FakeApi) {
        seed_release_with(api, "site", default_wrangler("site"), json!(false));
    }

    fn seed_release_with(
        api: &FakeApi,
        worker_name: &str,
        wrangler: serde_json::Value,
        routes_declared: serde_json::Value,
    ) {
        let wrangler_text = wrangler.to_string();
        let entries: Vec<(&str, &[u8])> = vec![
            ("wrangler.json", wrangler_text.as_bytes()),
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

    struct FakeUploader {
        calls: Arc<Mutex<Vec<UploadRequest>>>,
        fail: Option<String>,
        version: String,
        interrupt_after: Option<Arc<AtomicBool>>,
    }

    impl FakeUploader {
        fn new(version: &str) -> Self {
            Self {
                calls: Arc::new(Mutex::new(Vec::new())),
                fail: None,
                version: version.to_owned(),
                interrupt_after: None,
            }
        }
        fn calls(&self) -> Vec<UploadRequest> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Uploader for FakeUploader {
        fn upload(&self, req: &UploadRequest) -> Result<String> {
            self.calls.lock().unwrap().push(req.clone());
            if let Some(flag) = &self.interrupt_after {
                flag.store(true, Ordering::SeqCst);
            }
            match &self.fail {
                Some(message) => Err(Error::Uploader(message.clone())),
                None => Ok(self.version.clone()),
            }
        }
    }

    struct Fixture {
        root: tempfile::TempDir,
        req: DeliverRequest,
        api: Arc<FakeApi>,
        http: Arc<CheckHttp>,
        provider: FakeProvider,
        uploader: FakeUploader,
        interrupt: Arc<AtomicBool>,
    }

    impl Fixture {
        fn new(
            decl: &str,
            permit_text: &str,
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
            let api = Arc::new(FakeApi::new(decl));
            seed_release(&api);
            let sums_path = root.path().join("expected.sums");
            expect_sums_file(
                &api,
                &["release.json", "bundle.tar.gz", "SHA256SUMS"],
                &sums_path,
            );
            let http = Arc::new(CheckHttp::new(responder));
            let provider = FakeProvider::new(initial);
            let uploader = FakeUploader::new(NEW_VERSION);
            let interrupt = Arc::new(AtomicBool::new(false));
            let req = DeliverRequest {
                repo: RepoId::new("owner", "repo"),
                commit: COMMIT.to_owned(),
                target: "site".to_owned(),
                run: "run-42".to_owned(),
                permit: parse_permit(permit_text),
                credentials_dir,
                state_dir,
                dry_run,
                expect_sums: Some(sums_path),
                mode: Mode::Ci,
                deadline_secs: 120,
                interrupt: Some(interrupt.clone()),
            };
            Self {
                root,
                req,
                api,
                http,
                provider,
                uploader,
                interrupt,
            }
        }

        fn deps(&self) -> Dependencies<'_> {
            Dependencies {
                api: self.api.as_ref(),
                http: self.http.as_ref(),
            }
        }

        fn state_file(&self) -> PathBuf {
            self.req.state_dir.join(format!("{ACCOUNT}__site.run.json"))
        }

        fn run(&self, wait: &dyn Fn(Duration)) -> Result<RunResult> {
            // The default sums stand for the operator's own build: they follow a test's re-seeded release.
            // A test that sets its own sums file keeps it unchanged.
            let default_sums = self.root.path().join("expected.sums");
            if self.req.expect_sums.as_deref() == Some(default_sums.as_path()) {
                expect_sums_file(
                    &self.api,
                    &["release.json", "bundle.tar.gz", "SHA256SUMS"],
                    &default_sums,
                );
            }
            let provider = self.provider.clone();
            let elapsed = Mutex::new(Duration::ZERO);
            let clock = || *elapsed.lock().unwrap();
            let timed_wait = |duration: Duration| {
                *elapsed.lock().unwrap() += duration;
                wait(duration);
            };
            deliver_with_clock(
                &self.req,
                &self.deps(),
                move |_permit| Ok(Box::new(provider.clone()) as Box<dyn Provider>),
                &self.uploader,
                &timed_wait,
                &clock,
            )
        }
    }

    fn identity_ok_responder(request: &Request, _index: usize) -> (u16, String) {
        if request.url == IDENTITY_URL {
            (200, format!("commit {COMMIT} version {NEW_VERSION}"))
        } else {
            (200, "<title>ok</title>".to_owned())
        }
    }

    fn journal_puts(api: &FakeApi) -> Vec<PutRecord> {
        api.puts()
            .into_iter()
            .filter(|(_, _, _, file, _)| file.starts_with("delivery-"))
            .collect()
    }

    fn assert_no_state_path_or_account(fixture: &Fixture, result: &RunResult) {
        let journal_text = serde_json::to_string(&result.journal).unwrap();
        let status_text = fixture
            .api
            .statuses()
            .iter()
            .map(|status| format!("{} {}", status.context, status.description))
            .collect::<Vec<_>>()
            .join("\n");
        let state_path = fixture.state_file().display().to_string();
        let state_dir = fixture.req.state_dir.display().to_string();
        let file_name = fixture
            .state_file()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        for (label, text) in [("journal", journal_text), ("status", status_text)] {
            assert!(
                !text.contains(ACCOUNT),
                "{label} contains the account id: {text}"
            );
            assert!(
                !text.contains(&state_path),
                "{label} contains the state path: {text}"
            );
            assert!(
                !text.contains(&state_dir),
                "{label} contains the state directory: {text}"
            );
            assert!(
                !text.contains(&file_name),
                "{label} contains the state file name: {text}"
            );
        }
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
    fn direct_success_uses_permit_uploads_permitted_data_and_journals_before_status() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "delivered");
        assert_eq!(result.journal.old_version.as_deref(), Some(OLD_VERSION));
        assert_eq!(result.journal.new_version.as_deref(), Some(NEW_VERSION));

        let calls = fixture.provider.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0],
            vec![
                (OLD_VERSION.to_owned(), 100.0),
                (NEW_VERSION.to_owned(), 0.0)
            ]
        );
        assert_eq!(calls[1], vec![(NEW_VERSION.to_owned(), 100.0)]);

        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[0].state, StatusState::Pending);
        assert_eq!(statuses[0].context, "delivery/site");
        assert_eq!(
            statuses[0].description,
            format!("delivering {}", &COMMIT[..12])
        );
        assert_eq!(statuses[1].state, StatusState::Success);
        assert_eq!(statuses[1].context, "delivery/site");
        assert_eq!(statuses[1].description, "site new-vers live");
        let events = fixture.api.events();
        let put_pos = events
            .iter()
            .position(|e| e == "put:delivery-site-run-42.json")
            .unwrap();
        let status_pos = events.iter().rposition(|e| e == "status").unwrap();
        assert!(
            put_pos < status_pos,
            "journal must be uploaded before status"
        );

        let puts = journal_puts(&fixture.api);
        assert_eq!(puts.len(), 1);
        assert_eq!(puts[0].0, "owner");
        assert_eq!(puts[0].1, "site");
        assert_eq!(puts[0].2, COMMIT);
        assert_eq!(puts[0].3, "delivery-site-run-42.json");
        let journal: Journal = serde_json::from_slice(&puts[0].4).unwrap();
        assert_eq!(journal.outcome, "delivered");
        for step in [
            "lock",
            "declaration",
            "current",
            "supersede",
            "release",
            "bindings",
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

        let uploads = fixture.uploader.calls();
        assert_eq!(uploads.len(), 1);
        let uploaded = &uploads[0];
        assert_eq!(uploaded.account, ACCOUNT);
        assert_eq!(uploaded.worker, "site");
        assert_eq!(uploaded.main.as_deref(), Some("worker/index.js"));
        assert_eq!(uploaded.compatibility_date.as_deref(), Some("2026-12-17"));
        assert_eq!(uploaded.compatibility_flags, vec!["nodejs_compat"]);
        assert_eq!(uploaded.tag, &COMMIT[..12]);
        assert_eq!(uploaded.message, format!("{COMMIT} run-42"));
        assert!(uploaded
            .bindings
            .contains(&crate::upload::Binding::PlainText {
                name: "PUBLIC".into(),
                text: "hello".into()
            }));
        assert!(uploaded
            .bindings
            .contains(&crate::upload::Binding::KvNamespace {
                name: "KV".into(),
                namespace_id: "kv-1".into()
            }));
        assert_eq!(uploaded.credential, "cloudflare-deploy");

        let seen = fixture.http.seen();
        let first = &seen[0];
        assert_eq!(first.url, IDENTITY_URL);
        assert_eq!(
            has_override(first).as_deref(),
            Some(format!("site=\"{NEW_VERSION}\"").as_str())
        );
        let last = seen.last().unwrap();
        assert!(has_override(last).is_none());
        assert!(!fixture.state_file().exists());
    }

    #[test]
    fn not_permitted_records_pending_and_does_nothing_else() {
        let permit = permit_json().replace("owner/repo", "other/repo");
        let fixture = Fixture::new(
            &decl_text(),
            &permit,
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "not_permitted");
        assert!(fixture.provider.calls().is_empty());
        assert!(fixture.uploader.calls().is_empty());
        assert!(fixture.http.seen().is_empty());
        assert!(fixture.api.gets().is_empty());
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, StatusState::Pending);
        assert_eq!(statuses[0].context, "delivery/site");
        assert_eq!(statuses[0].description, "awaiting the operator's permit");
        assert_eq!(journal_puts(&fixture.api).len(), 1);
        let state_entries: Vec<_> = fs::read_dir(&fixture.req.state_dir)
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            state_entries.is_empty(),
            "no lock or state file for an unpermitted target"
        );
    }

    #[test]
    fn not_permitted_with_bad_declaration_writes_a_failed_journal_and_status() {
        for (case, declaration, expect) in [
            ("missing", None, "delivery.toml"),
            ("unparsable", Some("schema = [[["), "declaration"),
            (
                "undeclared",
                Some(
                    "schema = 1\n\n[[target]]\nname = \"other\"\ndriver = \"cloudflare-worker\"\nprogram = \"site\"\n\n[[target.check]]\nurl = \"https://site.example.com/\"\nexpect = 200\n",
                ),
                "target",
            ),
        ] {
            let permit = permit_json().replace("owner/repo", "other/repo");
            let fixture = Fixture::new(
                &decl_text(),
                &permit,
                vec![deployment(&[(OLD_VERSION, 100.0)])],
                identity_ok_responder,
                false,
            );
            match declaration {
                None => fixture.api.remove_declaration(),
                Some(text) => fixture.api.set_declaration(text),
            }
            let result = fixture.run(&noop).unwrap();
            assert!(!result.ok, "{case}");
            assert_eq!(result.journal.outcome, "failed", "{case}");
            let declaration = result
                .journal
                .steps
                .iter()
                .find(|s| s.step == "declaration")
                .unwrap();
            assert!(!declaration.ok, "{case}");
            assert!(
                declaration.detail.to_ascii_lowercase().contains(expect),
                "{case}: {}",
                declaration.detail
            );
            let puts = journal_puts(&fixture.api);
            assert_eq!(puts.len(), 1, "{case}");
            assert_eq!(puts[0].1, "site", "{case}");
            let statuses = fixture.api.statuses();
            assert_eq!(statuses.len(), 1, "{case}");
            assert_eq!(statuses[0].state, StatusState::Failure, "{case}");
            let state_entries: Vec<_> = fs::read_dir(&fixture.req.state_dir)
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap();
            assert!(state_entries.is_empty(), "{case}: no lock or state file");
        }
    }

    #[test]
    fn binding_not_permitted_refuses_the_run_naming_it() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        let mut wrangler = default_wrangler("site");
        wrangler["kv_namespaces"] = json!([{"binding": "KV", "id": "kv-other"}]);
        seed_release_with(&fixture.api, "site", wrangler, json!(false));
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "failed");
        let bindings = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "bindings")
            .unwrap();
        assert!(!bindings.ok);
        assert!(
            bindings.detail.contains("kv-other") && bindings.detail.contains("not permitted"),
            "{}",
            bindings.detail
        );
        assert!(fixture.uploader.calls().is_empty());
        assert!(fixture.provider.calls().is_empty());
        assert!(fixture.http.seen().is_empty());
    }

    #[test]
    fn check_host_not_permitted_refuses_the_run() {
        let permit = permit_json().replace(HOST, "other.example.com");
        let fixture = Fixture::new(
            &decl_text(),
            &permit,
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "failed");
        let declaration = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "declaration")
            .unwrap();
        assert!(!declaration.ok);
        assert!(
            declaration.detail.contains("site.example.com")
                && declaration.detail.contains("not permitted"),
            "{}",
            declaration.detail
        );
        assert!(fixture.api.gets().is_empty());
        assert!(fixture.uploader.calls().is_empty());
        assert!(fixture.provider.calls().is_empty());
    }

    #[test]
    fn worker_name_mismatch_between_permit_and_release_is_refused() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        seed_release_with(
            &fixture.api,
            "other-worker",
            default_wrangler("other-worker"),
            json!(false),
        );
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "failed");
        let release_step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "release")
            .unwrap();
        assert!(!release_step.ok);
        assert!(
            release_step.detail.contains("worker_name") || release_step.detail.contains("worker"),
            "{}",
            release_step.detail
        );
        assert!(fixture.uploader.calls().is_empty());
        assert!(fixture.provider.calls().is_empty());
    }

    #[test]
    fn identity_never_answering_rolls_back_at_the_deadline() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            |request, _| {
                if request.url == IDENTITY_URL {
                    (200, OLD_VERSION.to_owned())
                } else {
                    (200, "<title>ok</title>".to_owned())
                }
            },
            false,
        );
        let waits = RefCell::new(Vec::new());
        let wait = |d: Duration| waits.borrow_mut().push(d);
        let result = fixture.run(&wait).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "stopped");
        let waits = waits.into_inner();
        assert_eq!(waits.iter().sum::<Duration>(), Duration::from_secs(120));
        assert!(waits.iter().all(|delay| *delay <= Duration::from_secs(1)));
        let reason = "the new version did not answer within 120 s";
        let verify = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "verify")
            .unwrap();
        assert!(!verify.ok);
        assert!(verify.detail.contains(reason), "{}", verify.detail);
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 2);
        let last = statuses.last().unwrap();
        assert_eq!(last.state, StatusState::Failure);
        assert_eq!(last.description, reason);
        let calls = fixture.provider.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0],
            vec![
                (OLD_VERSION.to_owned(), 100.0),
                (NEW_VERSION.to_owned(), 0.0)
            ]
        );
        assert_eq!(calls[1], vec![(OLD_VERSION.to_owned(), 100.0)]);
        assert!(fixture
            .http
            .seen()
            .iter()
            .all(|request| request.url == IDENTITY_URL));
    }

    #[test]
    fn identity_answering_on_the_third_attempt_succeeds() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            |request, index| {
                if request.url == IDENTITY_URL {
                    if index <= 2 {
                        (200, OLD_VERSION.to_owned())
                    } else {
                        (200, format!("serving {NEW_VERSION}"))
                    }
                } else {
                    (200, "<title>ok</title>".to_owned())
                }
            },
            false,
        );
        let waits = RefCell::new(Vec::new());
        let wait = |d: Duration| waits.borrow_mut().push(d);
        let result = fixture.run(&wait).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "delivered");
        let waits = waits.into_inner();
        assert_eq!(waits.iter().sum::<Duration>(), Duration::from_secs(3));
        assert!(waits.iter().all(|delay| *delay <= Duration::from_secs(1)));
        let calls = fixture.provider.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1], vec![(NEW_VERSION.to_owned(), 100.0)]);
    }

    #[test]
    fn promoted_identity_failing_rolls_back() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            |request, _| {
                if request.url == IDENTITY_URL {
                    if has_override(request).is_some() {
                        (200, format!("commit {COMMIT} version {NEW_VERSION}"))
                    } else {
                        (200, OLD_VERSION.to_owned())
                    }
                } else {
                    (200, "<title>ok</title>".to_owned())
                }
            },
            false,
        );
        let mut fixture = fixture;
        fixture.req.deadline_secs = 1;
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "rolled_back");
        let calls = fixture.provider.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls[0],
            vec![
                (OLD_VERSION.to_owned(), 100.0),
                (NEW_VERSION.to_owned(), 0.0)
            ]
        );
        assert_eq!(calls[1], vec![(NEW_VERSION.to_owned(), 100.0)]);
        assert_eq!(calls[2], vec![(OLD_VERSION.to_owned(), 100.0)]);
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses.last().unwrap().state, StatusState::Failure);
        assert_eq!(statuses.last().unwrap().description, "rolled_back");
        let promoted = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "verify_promoted")
            .unwrap();
        assert!(!promoted.ok);
    }

    #[test]
    fn rollback_failing_three_times_is_rollback_failed_naming_the_serving_version() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            |request, _| {
                if request.url == IDENTITY_URL {
                    if has_override(request).is_some() {
                        (200, format!("commit {COMMIT} version {NEW_VERSION}"))
                    } else {
                        (200, OLD_VERSION.to_owned())
                    }
                } else {
                    (200, "<title>ok</title>".to_owned())
                }
            },
            false,
        );
        let mut fixture = fixture;
        fixture.req.deadline_secs = 1;
        fixture.provider.set_fail_versions(&[(OLD_VERSION, 100.0)]);
        let waits = RefCell::new(Vec::new());
        let wait = |d: Duration| waits.borrow_mut().push(d);
        let result = fixture.run(&wait).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "rollback_failed");
        let waits = waits.into_inner();
        assert_eq!(
            &waits[waits.len() - 3..],
            &[
                Duration::from_secs(1),
                Duration::from_secs(4),
                Duration::from_secs(10)
            ]
        );
        let calls = fixture.provider.calls();
        assert_eq!(calls.len(), 6, "{calls:?}");
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 2);
        let last = statuses.last().unwrap();
        assert_eq!(last.state, StatusState::Failure);
        assert!(
            last.description.contains(NEW_VERSION) && last.description.contains("serving"),
            "{}",
            last.description
        );
        let rollback = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "rollback")
            .unwrap();
        assert!(!rollback.ok);
        assert!(
            rollback.detail.contains(NEW_VERSION)
                && rollback.detail.contains("serving")
                && rollback.detail.contains("failed after 3 retries"),
            "{}",
            rollback.detail
        );
        assert!(fixture.state_file().exists());
    }

    #[test]
    fn cas_mismatch_stops_without_writing() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture
            .provider
            .external_after_next(&[("external-version", 100.0)]);
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "failed");
        let calls = fixture.provider.calls();
        assert_eq!(
            calls.len(),
            1,
            "only the stage deploy is written: {calls:?}"
        );
        assert_eq!(
            calls[0],
            vec![
                (OLD_VERSION.to_owned(), 100.0),
                (NEW_VERSION.to_owned(), 0.0)
            ]
        );
        let cas = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "cas")
            .unwrap();
        assert!(!cas.ok);
        assert_eq!(cas.detail, "the Worker changed under this run");
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 2);
        let last = statuses.last().unwrap();
        assert_eq!(last.state, StatusState::Failure);
        assert_eq!(last.description, "the Worker changed under this run");
        assert!(fixture.state_file().exists());
    }

    #[test]
    fn state_file_restores_old_and_continues() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(NEW_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        let state = json!({
            "run": "finished-earlier",
            "repository": "owner/repo",
            "commit": COMMIT,
            "old": OLD_VERSION,
            "new": NEW_VERSION,
            "step": "promote"
        });
        fs::write(
            fixture.state_file(),
            serde_json::to_vec_pretty(&state).unwrap(),
        )
        .unwrap();
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "delivered");
        let calls = fixture.provider.calls();
        assert_eq!(calls[0], vec![(OLD_VERSION.to_owned(), 100.0)]);
        assert_eq!(
            calls[1],
            vec![
                (OLD_VERSION.to_owned(), 100.0),
                (NEW_VERSION.to_owned(), 0.0)
            ]
        );
        assert_eq!(calls[2], vec![(NEW_VERSION.to_owned(), 100.0)]);
        let restore = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "restore")
            .unwrap();
        assert!(restore.ok);
        assert!(restore.detail.contains(OLD_VERSION), "{}", restore.detail);
        assert!(!fixture.state_file().exists());
    }

    #[test]
    fn signal_between_steps_interrupts_and_restores_old() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture
            .provider
            .interrupt_after_next(fixture.interrupt.clone());
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "interrupted");
        let calls = fixture.provider.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0],
            vec![
                (OLD_VERSION.to_owned(), 100.0),
                (NEW_VERSION.to_owned(), 0.0)
            ]
        );
        assert_eq!(calls[1], vec![(OLD_VERSION.to_owned(), 100.0)]);
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses.last().unwrap().state, StatusState::Failure);
        assert_eq!(statuses.last().unwrap().description, "interrupted");
        assert!(result
            .journal
            .steps
            .iter()
            .any(|s| s.step == "interrupt" && !s.ok));
        assert!(result
            .journal
            .steps
            .iter()
            .any(|s| s.step == "rollback" && s.ok));
        assert!(!fixture.state_file().exists());
        let newest = fixture.provider.deployments.lock().unwrap()[0].clone();
        assert_eq!(version_at_100(&newest).unwrap(), OLD_VERSION);
    }

    #[test]
    fn unknown_live_commit_continues_with_a_note() {
        let live = "b".repeat(40);
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture.provider.set_commit(OLD_VERSION, &live);
        fixture.api.fail_compare_404();
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "delivered");
        let supersede = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "supersede")
            .unwrap();
        assert!(supersede.ok);
        assert!(
            supersede.detail.contains("unknown") && supersede.detail.contains("continuing"),
            "{}",
            supersede.detail
        );
        assert_eq!(fixture.provider.calls().len(), 2);
    }

    #[test]
    fn never_deployed_worker_is_refused() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            Vec::new(),
            identity_ok_responder,
            false,
        );
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "failed");
        let current = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "current")
            .unwrap();
        assert!(!current.ok);
        assert_eq!(
            current.detail,
            "the Worker does not exist or was never deployed: OpenTofu creates it; delivery only adds versions"
        );
        assert!(fixture.provider.calls().is_empty());
        assert!(fixture.uploader.calls().is_empty());
        assert!(fixture.http.seen().is_empty());
        assert!(fixture.api.gets().is_empty());
    }

    #[test]
    fn expect_sums_missing_in_operator_mode_is_refused_before_any_request() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        let mut fixture = fixture;
        fixture.req.mode = Mode::Operator;
        fixture.req.expect_sums = None;
        let err = fixture.run(&noop).unwrap_err().to_string();
        assert!(err.contains("--expect-sums"), "{err}");
        assert_eq!(fixture.api.file_calls(), 0);
        assert!(fixture.api.gets().is_empty());
        assert!(fixture.api.puts().is_empty());
        assert!(fixture.api.statuses().is_empty());
        assert!(fixture.provider.calls().is_empty());
        assert!(fixture.uploader.calls().is_empty());
        assert!(fs::read_dir(&fixture.req.state_dir)
            .unwrap()
            .next()
            .is_none());
    }

    #[test]
    fn bad_run_id_and_target_are_refused_before_any_request_or_lock() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        let mut fixture = fixture;
        fixture.req.run = "bad/run id".to_owned();
        let err = fixture.run(&noop).unwrap_err().to_string();
        assert!(err.contains("run id"), "{err}");
        assert_eq!(fixture.api.file_calls(), 0);
        assert!(fixture.api.gets().is_empty());
        assert!(fixture.provider.calls().is_empty());
        assert!(fs::read_dir(&fixture.req.state_dir)
            .unwrap()
            .next()
            .is_none());
        fixture.req.run = "run-42".to_owned();
        fixture.req.target = "../site".to_owned();
        let err = fixture.run(&noop).unwrap_err().to_string();
        assert!(err.contains("target"), "{err}");
        assert_eq!(fixture.api.file_calls(), 0);
        assert!(fs::read_dir(&fixture.req.state_dir)
            .unwrap()
            .next()
            .is_none());
    }

    #[test]
    fn check_failure_at_zero_percent_stops() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            |request, _| {
                if request.url == IDENTITY_URL {
                    (200, format!("commit {COMMIT} version {NEW_VERSION}"))
                } else if has_override(request).is_some() {
                    (500, "bad".to_owned())
                } else {
                    (200, "<title>ok</title>".to_owned())
                }
            },
            false,
        );
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "stopped");
        let calls = fixture.provider.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1], vec![(OLD_VERSION.to_owned(), 100.0)]);
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses.last().unwrap().state, StatusState::Failure);
        assert_eq!(statuses.last().unwrap().description, "stopped");
        assert_eq!(journal_puts(&fixture.api).len(), 1);
    }

    #[test]
    fn dry_run_stops_after_upload_and_writes_nothing() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            true,
        );
        let result = fixture.run(&noop).unwrap();
        assert!(result.dry_run);
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "dry_run");
        assert!(fixture.provider.calls().is_empty());
        assert!(fixture.api.statuses().is_empty());
        assert!(fixture.api.puts().is_empty());
        assert!(fixture.http.seen().is_empty());
        assert_eq!(fixture.uploader.calls().len(), 1);
        assert!(!fixture.state_file().exists());
    }

    #[test]
    fn readable_credential_is_refused_before_upload() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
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
            .find(|s| s.step == "upload")
            .unwrap();
        assert!(!upload.ok);
        assert!(
            upload.detail.contains("group or others"),
            "{}",
            upload.detail
        );
        assert!(!upload.detail.contains(TOKEN));
        assert!(fixture.provider.calls().is_empty());
        assert!(fixture.uploader.calls().is_empty());
    }

    #[test]
    fn already_live_records_success_without_upload() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture.provider.set_commit(OLD_VERSION, COMMIT);
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "already_live");
        assert!(fixture.provider.calls().is_empty());
        assert!(fixture.uploader.calls().is_empty());
        assert!(fixture.http.seen().is_empty());
        assert!(!fixture.api.gets().iter().any(|f| f == "release.json"));
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, StatusState::Success);
        assert_eq!(statuses[0].description, "site already live");
    }

    #[test]
    fn superseded_by_descendant_records_success_without_upload() {
        let live = "a".repeat(40);
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture.provider.set_commit(OLD_VERSION, &live);
        fixture.api.set_ancestor(COMMIT, &live);
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "superseded");
        assert!(fixture.provider.calls().is_empty());
        assert!(fixture.uploader.calls().is_empty());
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, StatusState::Success);
        assert_eq!(
            statuses[0].description,
            format!("superseded by {}", &live[..12])
        );
    }

    #[test]
    fn hand_deployed_live_version_continues() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "delivered");
        let supersede = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "supersede")
            .unwrap();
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
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture.provider.set_commit(OLD_VERSION, &live);
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "delivered");
        let supersede = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "supersede")
            .unwrap();
        assert!(
            supersede.detail.contains("not a descendant"),
            "{}",
            supersede.detail
        );
    }

    #[test]
    fn split_deployment_in_progress_is_refused_before_upload() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 50.0), ("other-version", 50.0)])],
            identity_ok_responder,
            false,
        );
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "failed");
        assert!(fixture.provider.calls().is_empty());
        assert!(fixture.uploader.calls().is_empty());
        let current = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "current")
            .unwrap();
        assert!(!current.ok);
        assert!(
            current
                .detail
                .contains("a gradual deployment is in progress"),
            "{}",
            current.detail
        );
    }

    #[test]
    fn expect_sums_match_passes() {
        let mut fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        let path = fixture.root.path().join("build-SHA256SUMS");
        expect_sums_file(
            &fixture.api,
            &["release.json", "bundle.tar.gz", "SHA256SUMS"],
            &path,
        );
        fixture.req.mode = Mode::Operator;
        fixture.req.expect_sums = Some(path);
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "delivered");
    }

    #[test]
    fn expect_sums_one_differing_byte_is_refused() {
        let mut fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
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
        fixture.req.mode = Mode::Operator;
        fixture.req.expect_sums = Some(path);
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "failed");
        let release_step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "release")
            .unwrap();
        assert!(
            release_step
                .detail
                .contains("release bytes differ from the build journal"),
            "{}",
            release_step.detail
        );
        assert!(fixture.provider.calls().is_empty());
        assert!(fixture.uploader.calls().is_empty());
    }

    #[test]
    fn expect_sums_missing_line_is_refused() {
        let mut fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        let path = fixture.root.path().join("build-SHA256SUMS");
        expect_sums_file(&fixture.api, &["release.json", "bundle.tar.gz"], &path);
        fixture.req.mode = Mode::Operator;
        fixture.req.expect_sums = Some(path);
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "failed");
        assert!(fixture.uploader.calls().is_empty());
    }

    #[test]
    fn upload_request_carries_the_assets_config_section() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        let mut wrangler = default_wrangler("site");
        wrangler["assets"] = json!({"directory": "assets", "binding": "ASSETS"});
        seed_release_with(&fixture.api, "site", wrangler, json!(false));
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        let uploads = fixture.uploader.calls();
        assert_eq!(uploads.len(), 1);
        // Only routing settings reach metadata.assets.config; the binding is a typed binding.
        assert_eq!(uploads[0].assets_config, Some(json!({})));
        assert!(uploads[0]
            .bindings
            .contains(&crate::upload::Binding::Assets {
                name: "ASSETS".into()
            }));
    }

    #[test]
    fn declared_routes_are_noted_in_release_step() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        seed_release_with(
            &fixture.api,
            "site",
            default_wrangler("site"),
            json!(["site.example.com/*"]),
        );
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        let release_step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "release")
            .unwrap();
        assert!(
            release_step.detail.contains("site.example.com/*")
                && release_step.detail.contains("OpenTofu"),
            "{}",
            release_step.detail
        );
    }

    #[test]
    fn lock_is_exclusive_and_blocks_a_second_holder() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(format!("{ACCOUNT}__site.lock"));
        let first = acquire_lock(&path).unwrap();
        assert_eq!(first.path(), path.as_path());

        let probe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert!(FileExt::try_lock_exclusive(&probe).is_err());

        let path2 = path.clone();
        let (tx, rx) = std::sync::mpsc::channel();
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

    #[test]
    fn rollback_by_hand_takes_to_version_accepts_split_and_verifies_identity_without_header() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![
                deployment(&[("current-a", 50.0), ("current-b", 50.0)]),
                deployment(&[(OLD_VERSION, 100.0)]),
            ],
            |request, _| {
                if request.url == IDENTITY_URL {
                    (200, "a".repeat(40))
                } else {
                    (200, "<title>ok</title>".to_owned())
                }
            },
            false,
        );
        let commit_of_target = "a".repeat(40);
        fixture.provider.set_commit(OLD_VERSION, &commit_of_target);
        fs::write(
            fixture.state_file(),
            serde_json::to_vec(&json!({
                "run": "unfinished", "repository": "owner/repo", "commit": COMMIT,
                "old": "older", "new": NEW_VERSION, "step": "verify_promoted"
            }))
            .unwrap(),
        )
        .unwrap();
        let req = RollbackRequest {
            repo: fixture.req.repo.clone(),
            commit: COMMIT.to_owned(),
            target: "site".to_owned(),
            run: "run-rollback".to_owned(),
            to_version: OLD_VERSION.to_owned(),
            permit: fixture.req.permit.clone(),
            credentials_dir: fixture.req.credentials_dir.clone(),
            state_dir: fixture.req.state_dir.clone(),
            deadline_secs: 120,
            interrupt: Some(fixture.interrupt.clone()),
        };
        let provider = fixture.provider.clone();
        let result = rollback(
            &req,
            &fixture.deps(),
            move |_permit| Ok(Box::new(provider.clone()) as Box<dyn Provider>),
            &noop,
        )
        .unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "rolled_back_by_hand");
        assert_eq!(result.journal.new_version.as_deref(), Some(OLD_VERSION));
        let calls = fixture.provider.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0], vec![(OLD_VERSION.to_owned(), 100.0)]);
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
        assert!(!fixture.state_file().exists());
        let state = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "state")
            .unwrap();
        assert!(state.ok);
        assert!(
            state.detail.contains("cleared") && state.detail.contains("state file"),
            "{}",
            state.detail
        );
        assert_no_state_path_or_account(&fixture, &result);
    }

    #[test]
    fn version_order_in_the_list_does_not_break_the_compare_and_swap() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture.provider.sort_list_versions_by_percentage();
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "delivered");
    }

    #[test]
    fn created_on_precision_does_not_break_the_compare_and_swap() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture.provider.fraction_list_created_on();
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "delivered");
    }

    #[test]
    fn promote_applied_with_lost_answer_rolls_back_instead_of_leaving_it_serving() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture
            .provider
            .set_lost_answer_versions(&[(NEW_VERSION, 100.0)]);
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "rolled_back");
        let newest = fixture.provider.deployments.lock().unwrap()[0].clone();
        assert_eq!(version_at_100(&newest).unwrap(), OLD_VERSION);
        assert!(!fixture.state_file().exists());
    }

    #[test]
    fn failed_stage_that_did_not_take_effect_removes_state_and_a_later_run_delivers() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture
            .provider
            .set_fail_versions(&[(OLD_VERSION, 100.0), (NEW_VERSION, 0.0)]);
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "failed");
        let stage = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "stage")
            .unwrap();
        assert!(!stage.ok);
        assert!(!fixture.state_file().exists());
        assert_eq!(fixture.provider.calls().len(), 1);

        fixture.provider.fail_versions.lock().unwrap().clear();
        let second = fixture.run(&noop).unwrap();
        assert!(second.ok, "{}", second.journal.outcome);
        assert_eq!(second.journal.outcome, "delivered");
        assert!(!fixture.state_file().exists());
    }

    #[test]
    fn failed_stage_with_an_unknown_outcome_keeps_the_state_file() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture
            .provider
            .set_fail_versions(&[(OLD_VERSION, 100.0), (NEW_VERSION, 0.0)]);
        fixture.provider.fail_deployments_at_call(3);
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "failed");
        let stage = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "stage")
            .unwrap();
        assert!(!stage.ok);
        assert!(fixture.state_file().exists());
    }

    #[test]
    fn concurrent_deployment_at_stage_removes_the_state_file() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture
            .provider
            .external_at_deployments_call(2, &[("external-version", 100.0)]);
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "failed");
        assert!(fixture.provider.calls().is_empty());
        assert!(!fixture.state_file().exists());
    }

    #[test]
    fn a_state_file_for_a_stage_that_never_applied_is_removed_and_the_run_continues() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fs::write(
            fixture.state_file(),
            serde_json::to_vec_pretty(&json!({
                "run": "crashed-before-stage",
                "repository": "owner/repo",
                "commit": COMMIT,
                "old": OLD_VERSION,
                "new": NEW_VERSION,
                "step": "stage"
            }))
            .unwrap(),
        )
        .unwrap();
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok, "{}", result.journal.outcome);
        assert_eq!(result.journal.outcome, "delivered");
        let restore = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "restore")
            .unwrap();
        assert!(restore.ok);
        assert!(
            restore.detail.contains("already serves") && restore.detail.contains("removed"),
            "{}",
            restore.detail
        );
        assert!(!fixture.state_file().exists());
        let calls = fixture.provider.calls();
        assert_eq!(calls.len(), 2);
    }

    #[test]
    fn a_stale_state_file_is_a_state_conflict_and_is_not_restored() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[("version-c", 100.0)])],
            identity_ok_responder,
            false,
        );
        let state = json!({
            "run": "crashed",
            "repository": "owner/repo",
            "commit": COMMIT,
            "old": "version-a",
            "new": "version-b",
            "step": "promote"
        });
        fs::write(
            fixture.state_file(),
            serde_json::to_vec_pretty(&state).unwrap(),
        )
        .unwrap();
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "state_conflict");
        assert!(fixture.provider.calls().is_empty());
        assert!(fixture.state_file().exists());
        let restore = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "restore")
            .unwrap();
        assert!(!restore.ok);
        assert!(
            restore.detail.contains("target site")
                && restore.detail.contains("operator must decide"),
            "{}",
            restore.detail
        );
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, StatusState::Failure);
        assert!(statuses[0].description.contains("state_conflict"));
        assert_eq!(journal_puts(&fixture.api).len(), 1);
        assert_no_state_path_or_account(&fixture, &result);
    }

    #[test]
    fn idless_deployment_answer_adopts_the_list_entry_when_versions_match() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture
            .provider
            .set_idless_answer_versions(&[(OLD_VERSION, 100.0), (NEW_VERSION, 0.0)]);
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok, "{}", result.journal.outcome);
        assert_eq!(result.journal.outcome, "delivered");
        assert_eq!(fixture.provider.calls().len(), 2);
    }

    #[test]
    fn secret_changed_rollback_refusal_ends_rollback_failed_for_an_operator() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            |request, _| {
                if request.url == IDENTITY_URL {
                    (200, format!("commit {COMMIT} version {NEW_VERSION}"))
                } else if has_override(request).is_some() {
                    (500, "bad".to_owned())
                } else {
                    (200, "<title>ok</title>".to_owned())
                }
            },
            false,
        );
        fixture
            .provider
            .set_fail_secret_versions(&[(OLD_VERSION, 100.0)]);
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "rollback_failed");
        assert_eq!(fixture.provider.calls().len(), 2);
        assert!(fixture.state_file().exists());
        let statuses = fixture.api.statuses();
        let last = statuses.last().unwrap();
        assert_eq!(last.state, StatusState::Failure);
        assert!(
            last.description.contains("secret") && last.description.contains("operator"),
            "{}",
            last.description
        );
        let rollback = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "rollback")
            .unwrap();
        assert!(
            rollback.detail.contains("secret") && rollback.detail.contains("operator"),
            "{}",
            rollback.detail
        );
    }

    #[test]
    fn interrupt_between_upload_and_stage_ends_interrupted_without_a_deployment_write() {
        let mut fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture.uploader.interrupt_after = Some(fixture.interrupt.clone());
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "interrupted");
        assert!(fixture.provider.calls().is_empty());
        assert_eq!(fixture.uploader.calls().len(), 1);
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, StatusState::Failure);
        assert_eq!(statuses[0].description, "interrupted");
    }

    #[test]
    fn lock_error_writes_a_failed_journal_without_the_state_path_or_account() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        let lock_path = fixture.req.state_dir.join(format!("{ACCOUNT}__site.lock"));
        fs::create_dir_all(&lock_path).unwrap();
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "failed");
        let lock = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "lock")
            .unwrap();
        assert!(!lock.ok);
        assert!(
            lock.detail.contains("site") && lock.detail.contains("lock"),
            "{}",
            lock.detail
        );
        assert_eq!(fixture.api.statuses().len(), 1);
        assert_eq!(fixture.api.statuses()[0].state, StatusState::Failure);
        assert_eq!(journal_puts(&fixture.api).len(), 1);
        assert!(fixture.provider.calls().is_empty());
        assert_no_state_path_or_account(&fixture, &result);
    }

    #[test]
    fn missing_declaration_writes_a_failed_journal_and_status() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture.api.remove_declaration();
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "failed");
        let declaration = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "declaration")
            .unwrap();
        assert!(!declaration.ok);
        assert!(declaration.detail.contains("delivery.toml"));
        let lock = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "lock")
            .unwrap();
        assert_eq!(lock.detail, "exclusive lock for Worker site");
        assert!(!lock.detail.contains(ACCOUNT));
        let puts = journal_puts(&fixture.api);
        assert_eq!(puts.len(), 1);
        assert_eq!(puts[0].1, "site");
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, StatusState::Failure);
    }

    #[test]
    fn unparsable_declaration_and_undeclared_target_write_failed_journals() {
        for (case, body, expect) in [
            ("unparsable", "schema = [[[", "declaration"),
            (
                "undeclared",
                "schema = 1\n\n[[target]]\nname = \"other\"\ndriver = \"cloudflare-worker\"\nprogram = \"site\"\n\n[[target.check]]\nurl = \"https://site.example.com/\"\nexpect = 200\n",
                "target",
            ),
        ] {
            let fixture = Fixture::new(
                &decl_text(),
                &permit_json(),
                vec![deployment(&[(OLD_VERSION, 100.0)])],
                identity_ok_responder,
                false,
            );
            fixture.api.set_declaration(body);
            let result = fixture.run(&noop).unwrap();
            assert!(!result.ok, "{case}");
            assert_eq!(result.journal.outcome, "failed", "{case}");
            let failed = result
                .journal
                .steps
                .iter()
                .find(|s| s.step == "declaration" && !s.ok)
                .unwrap();
            assert!(
                failed.detail.to_ascii_lowercase().contains(expect),
                "{case}: {}",
                failed.detail
            );
            let puts = journal_puts(&fixture.api);
            assert_eq!(puts.len(), 1, "{case}");
            assert_eq!(puts[0].1, "site", "{case}");
            let statuses = fixture.api.statuses();
            assert_eq!(statuses.len(), 1, "{case}");
            assert_eq!(statuses[0].state, StatusState::Failure, "{case}");
        }
    }

    #[test]
    fn upper_case_commit_is_refused_at_input() {
        let mut fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture.req.commit = COMMIT.to_ascii_uppercase();
        let error = fixture.run(&noop).unwrap_err().to_string();
        assert!(error.contains("commit"), "{error}");
        assert_eq!(fixture.api.file_calls(), 0);
        assert!(fixture.api.puts().is_empty());
        assert!(fixture.api.statuses().is_empty());
        assert!(fixture.provider.calls().is_empty());
    }

    #[test]
    fn rollback_cas_mismatch_is_retried_within_the_budget_and_keeps_state() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture
            .provider
            .external_after_next(&[("external-version", 100.0)]);
        fixture
            .provider
            .interrupt_after_next(fixture.interrupt.clone());
        let waits = RefCell::new(Vec::new());
        let wait = |d: Duration| waits.borrow_mut().push(d);
        let result = fixture.run(&wait).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "rollback_failed");
        assert_eq!(
            waits.into_inner(),
            vec![
                Duration::from_secs(1),
                Duration::from_secs(4),
                Duration::from_secs(10)
            ]
        );
        assert_eq!(fixture.provider.calls().len(), 1);
        assert!(fixture.state_file().exists());
    }

    #[test]
    fn failing_declared_check_is_retried_before_failing_the_run() {
        let check_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = check_calls.clone();
        let fixture = Fixture::new(
            &decl_text(),
            &permit_json(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            move |request, _| {
                if request.url == IDENTITY_URL {
                    (200, format!("commit {COMMIT} version {NEW_VERSION}"))
                } else if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    (500, "try again".to_owned())
                } else {
                    (200, "<title>ok</title>".to_owned())
                }
            },
            false,
        );
        let waits = RefCell::new(Vec::new());
        let wait = |d: Duration| waits.borrow_mut().push(d);
        let result = fixture.run(&wait).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "delivered");
        assert_eq!(
            waits.into_inner().iter().sum::<Duration>(),
            Duration::from_secs(1)
        );
        assert_eq!(check_calls.load(Ordering::SeqCst), 3);
    }
}
