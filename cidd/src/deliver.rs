//! The delivery and rollback runs as ordered steps over the traits.
//!
//! There is one mode: a job of the repository's pipeline. The run starts with the guard and the permit (see
//! [`crate::guard`]) and only then opens the Cloudflare token (by calling `make_provider`).

use crate::checks;
use crate::cloudflare::{Deployment, Provider};
use crate::decl::{self, Target};
use crate::guard::{self, ForgeFacts, GuardRequest, PermitSource};
use crate::journal::{self, Journal, Step};
use crate::permit::{self, PermitTarget};
use crate::release;
use crate::uploader::{self, UploadRequest, Uploader};
use crate::{Error, Result};
use cidf::http::Http;
use cidf::model::{NewStatus, StatusState};
use cidf::{Api, PackageFile, RepoId};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The traits a delivery or rollback run works over.
pub struct Dependencies<'a> {
    /// The job's own forge client: commit statuses, the release in the package registry, the journal, the
    /// ancestry compare and the declaration at the commit.
    pub api: &'a dyn Api,
    /// The delivered repository's branch facts (its head and its signature verdicts), with the job's token.
    pub facts: &'a dyn ForgeFacts,
    /// The private declarations repository, which holds the permit.
    pub permit: &'a dyn PermitSource,
    /// The client that writes the journal (a generic package file). In a delivery unit its credential is a
    /// file of its own: the job token cannot write packages.
    pub journal: &'a dyn Api,
    /// Downloads the assets of a forge release (for a target whose permit says `source = "release"`).
    pub download: &'a dyn release::Download,
    /// The client for the live target's identity path and checks.
    pub http: &'a dyn Http,
}

/// The facts the job's environment gives about the run.
#[derive(Debug, Clone)]
pub struct Origin {
    /// `GITHUB_EVENT_NAME`; `None` when no job started the run (a delivery unit).
    pub event: Option<String>,
    /// `GITHUB_REF`; `None` when no job started the run (a delivery unit).
    pub git_ref: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DeliverRequest {
    pub repo: RepoId,
    pub commit: String,
    pub target: String,
    pub run: String,
    pub origin: Origin,
    pub dry_run: bool,
    /// The `SHA256SUMS` the release job of the same commit produced, held by something other than the release
    /// (job mode and tests). `None`: the release's own `SHA256SUMS` is the reference.
    pub expect_sums: Option<PathBuf>,
    /// The build unit's spool, for a target whose permit says `source = "spool"`.
    pub spool: Option<crate::spool::SpoolConfig>,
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
    pub origin: Origin,
    pub deadline_secs: u64,
    pub interrupt: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Clone)]
pub struct RunResult {
    pub journal: Journal,
    pub ok: bool,
    pub dry_run: bool,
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
    head: Option<Deployment>,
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
                | "not_permitted"
                | "not_activated"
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
                "rollback to {old} refused because a secret changed since {old} was deployed; a person must decide (cidd does not force the rollback); serving {serving}"
            )
        } else {
            format!("rollback to {old} failed after 3 retries ({last_error}); serving {serving}")
        };
        self.fail("rollback", detail);
        let description = if secret_changed {
            format!(
                "rollback_failed: a secret changed since {old} was deployed, a person must decide; {serving} is serving"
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
    deps.journal.package_put(&package_file, &bytes)?;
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

/// The run's identity, as the guard and the permit see it.
struct Ids<'a> {
    repo: &'a RepoId,
    commit: &'a str,
    target: &'a str,
    run: &'a str,
}

/// The outcome of the guard and the permit: a permitted target and the steps that led to it, or a finished run.
enum Admission {
    Go(Box<PermitTarget>, Vec<Step>, Option<time::OffsetDateTime>),
    Done(Box<RunResult>),
}

/// Section (a) and (b) of the delivery: the guard, the permit, the first activation. Nothing here opens the
/// Cloudflare token.
fn admit(
    deps: &Dependencies<'_>,
    ids: &Ids<'_>,
    origin: &Origin,
    expected_event: &str,
    check_ci: bool,
    started: &str,
) -> Result<Admission> {
    let request = GuardRequest {
        repo: ids.repo,
        commit: ids.commit,
        event: origin.event.as_deref(),
        git_ref: origin.git_ref.as_deref(),
        expected_event,
    };
    if let Err(refusal) = guard::check_origin(&request, deps.api, deps.facts)? {
        return Ok(Admission::Done(Box::new(refused(
            deps, ids, started, "guard", refusal.0,
        ))));
    }
    let (permit, permit_head) = match guard::read_permit(deps.permit, ids.repo) {
        Ok(read) => read,
        Err(e) => {
            // The signature is not checked yet, so the commit is not accepted: a status, no journal.
            return Ok(Admission::Done(Box::new(refused(
                deps,
                ids,
                started,
                "permit",
                e.to_string(),
            ))));
        }
    };
    if let Err(refusal) = guard::check_signature(&request, deps.facts, &permit.allowed_signers)? {
        return Ok(Admission::Done(Box::new(refused(
            deps, ids, started, "guard", refusal.0,
        ))));
    }
    // When the newest required status turned success: nothing the run produced is newer than that.
    let mut green_at = None;
    if check_ci {
        match guard::check_statuses(deps.api, ids.repo, ids.commit, &permit.required_statuses)? {
            Ok(time) => green_at = Some(time),
            Err(refusal) => {
                return Ok(Admission::Done(Box::new(refused(
                    deps, ids, started, "guard", refusal.0,
                ))));
            }
        }
    }
    let steps =
        vec![
            Step::ok(
                "guard",
                format!(
                "{} on {}; commit {} is on main and its signature is verified by an allowed key{}",
                origin.event.as_deref().unwrap_or("no event"),
                origin.git_ref.as_deref().unwrap_or("no ref"),
                &ids.commit[..12],
                if check_ci { "; the required statuses are success" } else { "" }
            ),
            ),
            Step::ok(
                "permit",
                format!(
                    "permit for {} read from the declarations repository at main ({})",
                    ids.repo,
                    &permit_head[..12]
                ),
            ),
        ];
    let Some(entry) = permit.find(ids.target).cloned() else {
        return waiting(
            deps,
            ids,
            started,
            "not_permitted",
            "permit",
            format!("no permit entry for {} target {}", ids.repo, ids.target),
            "awaiting the permit",
        )
        .map(|result| Admission::Done(Box::new(result)));
    };
    if entry.first_activation.is_none() {
        return waiting(
            deps,
            ids,
            started,
            "not_activated",
            "activation",
            format!(
                "the permit for target {} has no first_activation line citing the register entry",
                ids.target
            ),
            "awaiting first activation",
        )
        .map(|result| Admission::Done(Box::new(result)));
    }
    Ok(Admission::Go(Box::new(entry), steps, green_at))
}

/// The guard refused, or the permit that supplies the allowed keys could not be read: a failure status on the
/// commit (best effort: the token may be read-only) and nothing else. No journal is uploaded for a commit the
/// guard has not accepted.
fn refused(
    deps: &Dependencies<'_>,
    ids: &Ids<'_>,
    started: &str,
    step: &str,
    reason: String,
) -> RunResult {
    let mut journal = Journal::new(
        ids.repo.to_string(),
        ids.commit.to_owned(),
        ids.target.to_owned(),
        ids.target.to_owned(),
        ids.run.to_owned(),
        "cloudflare-worker",
        started.to_owned(),
    );
    journal.steps.push(Step::failed(step, reason.clone()));
    journal.finish("refused", None, None);
    let mut description = format!("refused: {reason}");
    description.truncate(
        description
            .char_indices()
            .nth(200)
            .map_or(description.len(), |(i, _)| i),
    );
    let _ = deps.api.set_status(
        ids.repo,
        ids.commit,
        &NewStatus {
            state: StatusState::Failure,
            context: journal::status_context(ids.target),
            description,
            target_url: None,
        },
    );
    RunResult {
        journal,
        ok: false,
        dry_run: false,
    }
}

/// A target that is not delivered yet because it waits for the owner: no permit entry, or no first activation.
/// A journal and a pending status record it; nothing else happens and the job is green.
fn waiting(
    deps: &Dependencies<'_>,
    ids: &Ids<'_>,
    started: &str,
    outcome: &str,
    step: &str,
    detail: String,
    status: &str,
) -> Result<RunResult> {
    let (repo, commit, target_name, run) = (ids.repo, ids.commit, ids.target, ids.run);
    let started = started.to_owned();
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
    journal.steps.push(Step::failed(step, detail));
    journal.finish(outcome, None, None);
    publish_journal(
        deps,
        repo,
        commit,
        &target.name,
        &target.program,
        run,
        &journal,
        Some((StatusState::Pending, status.to_owned())),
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
    steps: Option<Vec<Step>>,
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
    if let Some(steps) = steps {
        journal.steps.extend(steps);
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
    let started = journal::now();
    let repository = req.repo.to_string();
    let ids = Ids {
        repo: &req.repo,
        commit: &req.commit,
        target: &req.target,
        run: &req.run,
    };
    let (permit, admission_steps, green_at) =
        match admit(deps, &ids, &req.origin, "push", true, &started)? {
            Admission::Go(permit, steps, green_at) => (*permit, steps, green_at),
            Admission::Done(result) => return Ok(*result),
        };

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
                Some(admission_steps.clone()),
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
                Some(admission_steps.clone()),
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
                Some(admission_steps.clone()),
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
    journal.steps.extend(admission_steps);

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
        head: None,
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

    // Every check of the release (the release job's sums, the metadata, the bindings against the permit) comes
    // before the Cloudflare token is opened.
    // A spool is trusted by who owns it (checked below), so it needs no outside copy of the sums.
    if permit.sums == permit::SumsOrigin::External
        && req.expect_sums.is_none()
        && permit.source != permit::ReleaseOrigin::Spool
    {
        r.fail(
            "sums",
            "the permit requires the release job's SHA256SUMS as --expect-sums (sums = \"external\"), and none was given",
        );
        return r.failure("failed", None, None, "failed");
    }
    let package_source = release::PackageSource {
        api: deps.api,
        owner: &req.repo.owner,
        program: &target.program,
        commit: &req.commit,
    };
    let asset_source = release::ReleaseAssetSource {
        api: deps.api,
        download: deps.download,
        repo: &req.repo,
        tag: release::delivery_release_tag(&target.program, &req.commit),
    };
    let spool_source = if permit.source == permit::ReleaseOrigin::Spool {
        let Some(config) = &req.spool else {
            r.fail(
                "source",
                "the permit says source = \"spool\" and no --bundle-dir was given",
            );
            return r.failure("failed", None, None, "failed");
        };
        match crate::spool::SpoolSource::open(config) {
            Ok(spool) => {
                r.ok(
                    "source",
                    format!(
                        "release read from the build unit's spool (owned by root or uid {}, not writable by anyone else)",
                        config.owner
                    ),
                );
                Some(spool)
            }
            Err(e) => {
                r.fail("source", e.to_string());
                return r.failure("failed", None, None, "failed");
            }
        }
    } else {
        None
    };
    let source: &dyn release::ReleaseSource = match permit.source {
        permit::ReleaseOrigin::Spool => spool_source.as_ref().expect("the spool was opened above"),
        permit::ReleaseOrigin::Package => &package_source,
        permit::ReleaseOrigin::Release => {
            // Who created the release is recorded in the journal; a draft is not a release.
            match deps.facts.release(&req.repo, &asset_source.tag) {
                Ok(Some(info))
                    if !info.draft
                        && !permit.release_authors.is_empty()
                        && !permit.release_authors.contains(&info.author) =>
                {
                    r.fail(
                        "source",
                        format!(
                            "the release {} was created by {}, who is not one of the permit's release_authors",
                            asset_source.tag, info.author
                        ),
                    );
                    return r.failure("failed", None, None, "failed");
                }
                Ok(Some(info)) if !info.draft => {
                    // No asset may be newer than the newest required status that turned success.
                    if let Some(green_at) = green_at {
                        if let Err(refusal) = guard::check_assets_not_newer(
                            &info,
                            &["release.json", "SHA256SUMS", "bundle.tar.gz"],
                            green_at,
                        ) {
                            r.fail("source", refusal.0);
                            return r.failure("failed", None, None, "failed");
                        }
                    }
                    r.ok(
                        "source",
                        format!(
                            "release {} of the delivered repository, created by {}{}",
                            asset_source.tag,
                            info.author,
                            if req.expect_sums.is_some() {
                                "; its SHA256SUMS is held to --expect-sums"
                            } else {
                                "; its own SHA256SUMS is the reference (no --expect-sums)"
                            }
                        ),
                    )
                }
                Ok(Some(_)) => {
                    r.fail(
                        "source",
                        format!("the release {} is a draft", asset_source.tag),
                    );
                    return r.failure("failed", None, None, "failed");
                }
                Ok(None) => {
                    r.fail(
                        "source",
                        format!("there is no release {}", asset_source.tag),
                    );
                    return r.failure("failed", None, None, "failed");
                }
                Err(e) => {
                    r.fail("source", e.to_string());
                    return r.failure("failed", None, None, "failed");
                }
            }
            &asset_source
        }
    };
    let release = match release::fetch_and_unpack_from(
        source,
        &target.program,
        &req.commit,
        &permit.worker,
        req.expect_sums.as_deref(),
    ) {
        Ok(release) => release,
        Err(e) => {
            r.fail("release", e.to_string());
            return r.failure("failed", None, None, "failed");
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

    // The tamper-evident binding: the release job recorded the digest of the SHA256SUMS it published as the
    // `release-sums/<tag>` status of this commit; any conflicting status, or none, refuses (a release in the forge can
    // be rewritten by the job token, so the digest on the commit is what a later replacement would contradict).
    if permit.source == permit::ReleaseOrigin::Release {
        match guard::check_release_sums(
            deps.api,
            &req.repo,
            &req.commit,
            &asset_source.tag,
            &release.sums_digest,
        ) {
            Ok(Ok(())) => r.ok(
                "sums_binding",
                format!(
                    "the status {:?} of the commit records sha256:{}",
                    guard::release_sums_context(&asset_source.tag),
                    &release.sums_digest[..12]
                ),
            ),
            Ok(Err(refusal)) => {
                r.fail("sums_binding", refusal.0);
                return r.failure("failed", None, None, "failed");
            }
            Err(e) => {
                r.fail("sums_binding", e.to_string());
                return r.failure("failed", None, None, "failed");
            }
        }
    }

    let bindings = match permit::permitted_bindings(&release.wrangler, &permit) {
        Ok(bindings) => {
            r.ok("bindings", "all release bindings are permitted");
            bindings
        }
        Err(e) => {
            r.fail("bindings", e.to_string());
            return r.failure("failed", None, None, "failed");
        }
    };
    let (main, compatibility_date, compatibility_flags, assets) =
        match release::upload_shape(&release.wrangler) {
            Ok(shape) => shape,
            Err(e) => {
                r.fail("bindings", e);
                return r.failure("failed", None, None, "failed");
            }
        };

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
    if deployments.is_empty() {
        r.fail(
            "current",
            "the Worker does not exist or was never deployed: OpenTofu creates it; delivery only adds versions",
        );
        return r.failure("failed", None, None, "failed");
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

    if let Some(result) = r.interrupt_if_requested(Some(&old), None) {
        return result;
    }

    let upload_request = UploadRequest {
        account: permit.account.clone(),
        worker: permit.worker.clone(),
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
            return r.cas_mismatch(Some(old), Some(new_version));
        }
        CasOutcome::NotApplied(e) | CasOutcome::Failed(e) => {
            r.fail("stage", e);
            return r.failure("failed", Some(old), Some(new_version), "failed");
        }
    }
    if let Some(result) = r.interrupt_if_requested(Some(&old), Some(&new_version)) {
        return result;
    }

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
    let ids = Ids {
        repo: &req.repo,
        commit: &req.commit,
        target: &req.target,
        run: &req.run,
    };
    let (permit, admission_steps, _) = match admit(
        deps,
        &ids,
        &req.origin,
        "workflow_dispatch",
        false,
        &started,
    )? {
        Admission::Go(permit, steps, green_at) => (*permit, steps, green_at),
        Admission::Done(result) => return Ok(*result),
    };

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
                Some(admission_steps.clone()),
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
                Some(admission_steps.clone()),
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
                Some(admission_steps.clone()),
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
    journal.steps.extend(admission_steps);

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
        head: None,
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
    use crate::guard::{BranchInfo, CommitSignature};
    use crate::secret::{TokenSource, CLOUDFLARE_TOKEN_FILE};
    use cidf::http::{Request, Response};
    use cidf::model::CommitStatus;
    use cidf::{Forge, Kind};
    use serde_json::json;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const OLD_VERSION: &str = "old-version";
    const NEW_VERSION: &str = "new-version-1111-2222-3333-444444444444";
    const ACCOUNT: &str = "fedcba9876543210fedcba9876543210";
    const HOST: &str = "site.example.com";
    const DECLARATIONS_HEAD: &str = "dddddddddddddddddddddddddddddddddddddddd";
    const FINGERPRINT: &str = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    const OTHER_FINGERPRINT: &str = "SHA256:BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
    const IDENTITY_URL: &str = "https://site.example.com/__release.txt";

    type PutRecord = (String, String, String, String, Vec<u8>);
    type VersionList = Vec<(String, f64)>;
    type DeployCall = (VersionList, String);
    type Responder = Box<dyn Fn(&Request, usize) -> (u16, String) + Send + Sync>;

    /// What a test double may record or be asked before the test is declared runaway. The doubles keep
    /// every request and wait they see, and the tests end only because the code under test stops by its
    /// own deadline: when that code is broken (a mutant of the wait loop, a clock that never moves) the
    /// loop never ends and the recording grows until the machine is out of memory. A whole run of the
    /// suite needs well under a hundred of either; the limit fails the test instead.
    const RUNAWAY_LIMIT: usize = 2_000;

    /// Records one wait, and fails the test when it is asked more often than any deadline allows.
    fn record_wait(waits: &RefCell<Vec<Duration>>, delay: Duration) {
        let mut all = waits.borrow_mut();
        assert!(
            all.len() < RUNAWAY_LIMIT,
            "runaway: the code under test waited {RUNAWAY_LIMIT} times without reaching its deadline"
        );
        all.push(delay);
    }

    fn noop(_: Duration) {}

    fn decl_text() -> String {
        format!(
            "schema = 1\n\n[[target]]\nname = \"site\"\ndriver = \"cloudflare-worker\"\nprogram = \"site\"\nidentity = \"/__release.txt\"\n\n[[target.check]]\nurl = \"https://{HOST}/\"\nexpect = 200\ncontains = \"<title>\"\n"
        )
    }

    fn permit_toml() -> String {
        format!(
            r#"
schema = 1
repository = "owner/repo"
allowed_signers = ["{FINGERPRINT}"]
required_statuses = ["ci / release (push)"]

[[target]]
name = "site"
program = "site"
account = "{ACCOUNT}"
worker = "site"
first_activation = "register 2026-12-18: the site goes live on landing"
hosts = ["{HOST}"]

[target.bindings]
plain_text = true
json = true
assets = true
version_metadata = true
ai = false
d1 = ["db-1"]
kv = ["kv-1"]
r2 = ["bucket-1"]
services = ["api"]
queues = ["jobs"]
analytics_engine = ["metrics"]

[[target.bindings.durable_objects]]
class_name = "Room"
"#
        )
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
        status_fails: Mutex<bool>,
        /// The statuses the forge reports for the commit, newest first.
        ci: Mutex<Vec<CommitStatus>>,
        /// The release assets looked up, in order: (tag, name).
        asset_lookups: Mutex<Vec<(String, String)>>,
        /// The `release-sums` statuses: `None` records the digest of the current SHA256SUMS (the release job did
        /// its work); `Some(list)` is exactly what the forge reports for that context.
        release_sums: Mutex<Option<Vec<CommitStatus>>>,
        /// What the forge says about the completeness of the status list: (`truncated`, `total`).
        listing: Mutex<(bool, Option<u64>)>,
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
                status_fails: Mutex::new(false),
                asset_lookups: Mutex::new(Vec::new()),
                release_sums: Mutex::new(None),
                listing: Mutex::new((false, None)),
                ci: Mutex::new(vec![CommitStatus {
                    state: StatusState::Success,
                    context: "ci / release (push)".into(),
                    description: "green".into(),
                    target_url: None,
                    created: "2026-12-17T00:00:00Z".into(),
                }]),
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
        fn set_ci(&self, statuses: &[(&str, StatusState)]) {
            *self.ci.lock().unwrap() = statuses
                .iter()
                .map(|(context, state)| CommitStatus {
                    state: *state,
                    context: (*context).into(),
                    description: String::new(),
                    target_url: None,
                    created: "2026-12-17T00:00:00Z".into(),
                })
                .collect();
        }
        fn fail_statuses(&self) {
            *self.status_fails.lock().unwrap() = true;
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
            if *self.status_fails.lock().unwrap() {
                return Err(cidf::Error::Forbidden("read-only token".into()));
            }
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

        fn release_asset(
            &self,
            _repo: &RepoId,
            release: &cidf::Release,
            name: &str,
        ) -> cidf::Result<Option<cidf::Asset>> {
            let cidf::Release::Tag(tag) = release else {
                panic!("a delivery asks for a release by tag");
            };
            self.asset_lookups
                .lock()
                .unwrap()
                .push((tag.clone(), name.to_owned()));
            Ok(self
                .files
                .lock()
                .unwrap()
                .get(name)
                .map(|bytes| cidf::Asset {
                    name: name.to_owned(),
                    tag: tag.clone(),
                    size: bytes.len() as u64,
                    download_url: format!(
                        "https://forge.example/owner/repo/releases/download/{tag}/{name}"
                    ),
                }))
        }

        fn statuses(&self, _repo: &RepoId, _sha: &str) -> cidf::Result<Vec<CommitStatus>> {
            let mut all = self.ci.lock().unwrap().clone();
            match self.release_sums.lock().unwrap().clone() {
                Some(list) => all.extend(list),
                None => {
                    if let Some(sums) = self.files.lock().unwrap().get("SHA256SUMS") {
                        all.push(sums_status(
                            &format!("sha256:{}", release::sha256_hex(sums)),
                            StatusState::Success,
                        ));
                    }
                }
            }
            Ok(all)
        }

        fn statuses_listing(&self, repo: &RepoId, sha: &str) -> cidf::Result<cidf::StatusList> {
            let items = cidf::Api::statuses(self, repo, sha)?;
            let (truncated, total) = *self.listing.lock().unwrap();
            Ok(cidf::StatusList {
                items,
                truncated,
                total,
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

    /// A `release-sums/<tag>` status of the release the fixture delivers.
    fn sums_status(description: &str, state: StatusState) -> CommitStatus {
        sums_status_of(&format!("delivery-site-{COMMIT}"), description, state)
    }

    /// A `release-sums/<tag>` status of the release `tag`.
    fn sums_status_of(tag: &str, description: &str, state: StatusState) -> CommitStatus {
        CommitStatus {
            state,
            context: guard::release_sums_context(tag),
            description: description.into(),
            target_url: None,
            created: "2026-12-17T00:00:00Z".into(),
        }
    }

    /// Serves the release assets of the fake forge (the files of [`FakeApi`]) and can replace a file after
    /// another was served, as an attacker with the job's token could.
    struct FakeDownload {
        api: Arc<FakeApi>,
        served: Mutex<Vec<String>>,
        /// After serving `.0`, replace the file `.1` by `.2`.
        replace_after: Mutex<Option<(String, String, Vec<u8>)>>,
    }

    impl FakeDownload {
        fn new(api: Arc<FakeApi>) -> Self {
            Self {
                api,
                served: Mutex::new(Vec::new()),
                replace_after: Mutex::new(None),
            }
        }
        fn served(&self) -> Vec<String> {
            self.served.lock().unwrap().clone()
        }
    }

    impl release::Download for FakeDownload {
        fn get(&self, url: &str, expected_size: u64) -> Result<Vec<u8>> {
            let name = url.rsplit('/').next().unwrap().to_owned();
            let bytes = self
                .api
                .files
                .lock()
                .unwrap()
                .get(&name)
                .cloned()
                .ok_or_else(|| Error::Store(format!("no asset {name}")))?;
            assert_eq!(bytes.len() as u64, expected_size);
            self.served.lock().unwrap().push(name.clone());
            let mut hook = self.replace_after.lock().unwrap();
            if hook.as_ref().is_some_and(|(after, _, _)| *after == name) {
                let (_, file, replacement) = hook.take().unwrap();
                self.api.files.lock().unwrap().insert(file, replacement);
            }
            Ok(bytes)
        }
    }

    /// The private declarations repository: one permit file at one commit.
    struct FakePermit {
        permit: Mutex<Option<Vec<u8>>>,
        error: Mutex<Option<String>>,
        reads: Mutex<Vec<String>>,
    }

    impl FakePermit {
        fn new(permit: &str) -> Self {
            Self {
                permit: Mutex::new(Some(permit.as_bytes().to_vec())),
                error: Mutex::new(None),
                reads: Mutex::new(Vec::new()),
            }
        }
        fn reads(&self) -> Vec<String> {
            self.reads.lock().unwrap().clone()
        }
    }

    impl PermitSource for FakePermit {
        fn read(&self, path: &str) -> Result<guard::PermitFile> {
            self.reads.lock().unwrap().push(path.to_owned());
            if let Some(message) = self.error.lock().unwrap().clone() {
                return Err(Error::Permit(message));
            }
            Ok(guard::PermitFile {
                head: DECLARATIONS_HEAD.to_owned(),
                bytes: if path == "delivery/repo.toml" {
                    self.permit.lock().unwrap().clone()
                } else {
                    None
                },
            })
        }
    }

    /// Branch heads and signature verdicts of the forge.
    struct FakeFacts {
        branches: Mutex<HashMap<String, BranchInfo>>,
        signatures: Mutex<HashMap<String, CommitSignature>>,
        releases: Mutex<HashMap<String, guard::ReleaseInfo>>,
    }

    impl FakeFacts {
        fn new() -> Self {
            let mut branches = HashMap::new();
            branches.insert(
                "owner/repo@main".to_owned(),
                BranchInfo {
                    head: COMMIT.to_owned(),
                },
            );
            let mut signatures = HashMap::new();
            signatures.insert(
                COMMIT.to_owned(),
                CommitSignature {
                    verified: true,
                    reason: "valid".into(),
                    fingerprint: Some(FINGERPRINT.to_owned()),
                },
            );
            let mut releases = HashMap::new();
            releases.insert(
                format!("delivery-site-{COMMIT}"),
                guard::ReleaseInfo {
                    author: "job-token-identity".into(),
                    draft: false,
                    assets: ["release.json", "SHA256SUMS", "bundle.tar.gz"]
                        .iter()
                        .map(|name| guard::ReleaseAssetInfo {
                            name: (*name).into(),
                            created_at: "2026-12-17T00:00:00Z".into(),
                        })
                        .collect(),
                },
            );
            Self {
                branches: Mutex::new(branches),
                signatures: Mutex::new(signatures),
                releases: Mutex::new(releases),
            }
        }
        fn set_head(&self, repo: &str, head: &str) {
            self.branches
                .lock()
                .unwrap()
                .get_mut(&format!("{repo}@main"))
                .unwrap()
                .head = head.to_owned();
        }
        fn remove_branch(&self, repo: &str) {
            self.branches
                .lock()
                .unwrap()
                .remove(&format!("{repo}@main"));
        }
        fn set_signature(&self, signature: CommitSignature) {
            self.signatures
                .lock()
                .unwrap()
                .insert(COMMIT.to_owned(), signature);
        }
    }

    impl ForgeFacts for FakeFacts {
        fn branch(&self, repo: &RepoId, name: &str) -> Result<Option<BranchInfo>> {
            Ok(self
                .branches
                .lock()
                .unwrap()
                .get(&format!("{repo}@{name}"))
                .cloned())
        }

        fn release(&self, _repo: &RepoId, tag: &str) -> Result<Option<guard::ReleaseInfo>> {
            Ok(self.releases.lock().unwrap().get(tag).cloned())
        }

        fn commit_signature(&self, _repo: &RepoId, sha: &str) -> Result<CommitSignature> {
            Ok(self
                .signatures
                .lock()
                .unwrap()
                .get(sha)
                .cloned()
                .unwrap_or(CommitSignature {
                    verified: false,
                    reason: "unknown commit".into(),
                    fingerprint: None,
                }))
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
            let index = {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            assert!(
                index <= RUNAWAY_LIMIT,
                "runaway: the code under test sent {RUNAWAY_LIMIT} requests without reaching its deadline"
            );
            self.seen.lock().unwrap().push(request.clone());
            let (status, body) = (self.responder)(request, index);
            Ok(Response {
                status,
                headers: Vec::new(),
                body: body.into_bytes(),
                url: request.url.clone(),
            })
        }
    }

    #[test]
    #[should_panic(expected = "runaway")]
    fn the_request_double_stops_a_loop_that_never_ends() {
        let http = CheckHttp::new(|_, _| (200, "x".to_owned()));
        let request = Request::new(
            cidf::http::Method::Get,
            "https://site.example.com/".to_owned(),
        );
        loop {
            let _ = http.send(&request);
        }
    }

    #[test]
    #[should_panic(expected = "runaway")]
    fn the_wait_double_stops_a_loop_that_never_ends() {
        let waits = RefCell::new(Vec::new());
        let wait = |d: Duration| record_wait(&waits, d);
        loop {
            wait(Duration::from_secs(1));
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
        permit: Arc<FakePermit>,
        download: FakeDownload,
        facts: Arc<FakeFacts>,
        http: Arc<CheckHttp>,
        provider: FakeProvider,
        uploader: FakeUploader,
        interrupt: Arc<AtomicBool>,
        /// How many times the run asked for the Cloudflare token (called `make_provider`).
        opened: Arc<AtomicUsize>,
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
            let api = Arc::new(FakeApi::new(decl));
            seed_release(&api);
            let sums_path = root.path().join("expected.sums");
            expect_sums_file(&api, &sums_path);
            let http = Arc::new(CheckHttp::new(responder));
            let provider = FakeProvider::new(initial);
            let uploader = FakeUploader::new(NEW_VERSION);
            let interrupt = Arc::new(AtomicBool::new(false));
            let req = DeliverRequest {
                repo: RepoId::new("owner", "repo"),
                commit: COMMIT.to_owned(),
                target: "site".to_owned(),
                run: "run-42".to_owned(),
                origin: Origin {
                    event: Some("push".to_owned()),
                    git_ref: Some("refs/heads/main".to_owned()),
                },
                dry_run,
                expect_sums: Some(sums_path),
                spool: None,
                deadline_secs: 120,
                interrupt: Some(interrupt.clone()),
            };
            let download = FakeDownload::new(api.clone());
            Self {
                root,
                req,
                api,
                permit: Arc::new(FakePermit::new(permit_text)),
                download,
                facts: Arc::new(FakeFacts::new()),
                http,
                provider,
                uploader,
                interrupt,
                opened: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn deps(&self) -> Dependencies<'_> {
            Dependencies {
                api: self.api.as_ref(),
                facts: self.facts.as_ref(),
                permit: self.permit.as_ref(),
                journal: self.api.as_ref(),
                download: &self.download,
                http: self.http.as_ref(),
            }
        }

        fn token_opened(&self) -> usize {
            self.opened.load(Ordering::SeqCst)
        }

        /// Nothing was written to the forge or Cloudflare and the token was never opened.
        fn assert_untouched(&self) {
            assert_eq!(self.token_opened(), 0, "the token was opened");
            assert!(self.provider.calls().is_empty());
            assert!(self.uploader.calls().is_empty());
            assert!(self.http.seen().is_empty());
            assert!(self.api.gets().is_empty());
            assert!(self.api.puts().is_empty(), "a journal was uploaded");
        }

        fn run(&self, wait: &dyn Fn(Duration)) -> Result<RunResult> {
            let provider = self.provider.clone();
            let opened = self.opened.clone();
            self.run_with(wait, move |_permit| {
                opened.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(provider.clone()) as Box<dyn Provider>)
            })
        }

        /// Run with the given provider factory (the point where the Cloudflare token is opened).
        fn run_with<F>(&self, wait: &dyn Fn(Duration), make_provider: F) -> Result<RunResult>
        where
            F: FnOnce(&PermitTarget) -> Result<Box<dyn Provider>>,
        {
            // The default sums stand for the release job's own SHA256SUMS: they follow a test's re-seeded
            // release. A test that sets its own sums file keeps it unchanged.
            let default_sums = self.root.path().join("expected.sums");
            if self.req.expect_sums.as_deref() == Some(default_sums.as_path()) {
                expect_sums_file(&self.api, &default_sums);
            }
            let elapsed = Mutex::new(Duration::ZERO);
            let clock = || *elapsed.lock().unwrap();
            let timed_wait = |duration: Duration| {
                *elapsed.lock().unwrap() += duration;
                wait(duration);
            };
            deliver_with_clock(
                &self.req,
                &self.deps(),
                make_provider,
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

    fn assert_no_account(fixture: &Fixture, result: &RunResult) {
        let journal_text = serde_json::to_string(&result.journal).unwrap();
        let status_text = fixture
            .api
            .statuses()
            .iter()
            .map(|status| format!("{} {}", status.context, status.description))
            .collect::<Vec<_>>()
            .join("\n");
        for (label, text) in [("journal", journal_text), ("status", status_text)] {
            assert!(
                !text.contains(ACCOUNT),
                "{label} contains the account id: {text}"
            );
        }
    }

    /// The release job's own `SHA256SUMS`, as the deliver job gets it from the release job.
    fn expect_sums_file(api: &FakeApi, path: &std::path::Path) {
        std::fs::write(path, api.file_bytes("SHA256SUMS")).unwrap();
    }

    #[test]
    fn direct_success_uses_permit_uploads_permitted_data_and_journals_before_status() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
            "guard",
            "permit",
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

        let seen = fixture.http.seen();
        let first = &seen[0];
        assert_eq!(first.url, IDENTITY_URL);
        assert_eq!(
            has_override(first).as_deref(),
            Some(format!("site=\"{NEW_VERSION}\"").as_str())
        );
        let last = seen.last().unwrap();
        assert!(has_override(last).is_none());
    }

    #[test]
    fn not_permitted_records_pending_and_does_nothing_else() {
        let permit = permit_toml().replacen("name = \"site\"", "name = \"other\"", 1);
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
        assert_eq!(fixture.token_opened(), 0);
        assert!(fixture.provider.calls().is_empty());
        assert!(fixture.uploader.calls().is_empty());
        assert!(fixture.http.seen().is_empty());
        assert!(fixture.api.gets().is_empty());
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, StatusState::Pending);
        assert_eq!(statuses[0].context, "delivery/site");
        assert_eq!(statuses[0].description, "awaiting the permit");
        assert_eq!(journal_puts(&fixture.api).len(), 1);
    }

    #[test]
    fn a_target_without_first_activation_is_refused_before_the_token_is_opened() {
        let permit = permit_toml().replace(
            "first_activation = \"register 2026-12-18: the site goes live on landing\"\n",
            "",
        );
        let fixture = Fixture::new(
            &decl_text(),
            &permit,
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "not_activated");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "activation")
            .unwrap();
        assert!(
            !step.ok && step.detail.contains("first_activation"),
            "{}",
            step.detail
        );
        assert_eq!(fixture.token_opened(), 0);
        assert!(fixture.provider.calls().is_empty());
        assert!(fixture.uploader.calls().is_empty());
        assert!(fixture.http.seen().is_empty());
        assert!(fixture.api.gets().is_empty());
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, StatusState::Pending);
        assert_eq!(statuses[0].context, "delivery/site");
        assert_eq!(statuses[0].description, "awaiting first activation");
        assert_eq!(journal_puts(&fixture.api).len(), 1);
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
            let permit = permit_toml().replacen("name = \"site\"", "name = \"other\"", 1);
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
            assert_eq!(fixture.token_opened(), 0, "{case}");
        }
    }

    #[test]
    fn binding_not_permitted_refuses_the_run_naming_it() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
        let permit = permit_toml().replace(HOST, "other.example.com");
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
            &permit_toml(),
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
            &permit_toml(),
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
        let wait = |d: Duration| record_wait(&waits, d);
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
            &permit_toml(),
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
        let wait = |d: Duration| record_wait(&waits, d);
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
            &permit_toml(),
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
            &permit_toml(),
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
        let wait = |d: Duration| record_wait(&waits, d);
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
    }

    #[test]
    fn cas_mismatch_stops_without_writing() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
    }

    #[test]
    fn signal_between_steps_interrupts_and_restores_old() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
        let newest = fixture.provider.deployments.lock().unwrap()[0].clone();
        assert_eq!(version_at_100(&newest).unwrap(), OLD_VERSION);
    }

    #[test]
    fn unknown_live_commit_continues_with_a_note() {
        let live = "b".repeat(40);
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
            &permit_toml(),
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
        // The release is verified before the token is opened, so it was fetched; nothing was uploaded.
        assert!(fixture.api.gets().iter().any(|f| f == "release.json"));
    }

    #[test]
    fn bad_run_id_and_target_are_refused_before_any_request() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
        assert!(fixture.permit.reads().is_empty());
        fixture.req.run = "run-42".to_owned();
        fixture.req.target = "../site".to_owned();
        let err = fixture.run(&noop).unwrap_err().to_string();
        assert!(err.contains("target"), "{err}");
        assert_eq!(fixture.api.file_calls(), 0);
        assert!(fixture.permit.reads().is_empty());
        fixture.assert_untouched();
    }

    #[test]
    fn check_failure_at_zero_percent_stops() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
            &permit_toml(),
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
    }

    #[test]
    fn already_live_records_success_without_upload() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
            &permit_toml(),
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
            &permit_toml(),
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
            &permit_toml(),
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
            &permit_toml(),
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
            &permit_toml(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        let path = fixture.root.path().join("build-SHA256SUMS");
        expect_sums_file(&fixture.api, &path);
        fixture.req.expect_sums = Some(path);
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "delivered");
    }

    #[test]
    fn expect_sums_one_differing_byte_is_refused() {
        let mut fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        let path = fixture.root.path().join("build-SHA256SUMS");
        expect_sums_file(&fixture.api, &path);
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
            .find(|s| s.step == "release")
            .unwrap();
        assert!(
            release_step
                .detail
                .contains("release bytes differ from the release job's SHA256SUMS"),
            "{}",
            release_step.detail
        );
        assert!(fixture.provider.calls().is_empty());
        assert!(fixture.uploader.calls().is_empty());
    }

    #[test]
    fn a_registry_sums_file_that_is_not_the_release_jobs_is_refused() {
        let mut fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        let path = fixture.root.path().join("build-SHA256SUMS");
        // The release job's sums are the registry's plus a comment line: not byte-identical.
        let mut sums = fixture.api.file_bytes("SHA256SUMS");
        sums.extend_from_slice(b"\n");
        std::fs::write(&path, sums).unwrap();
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
                .contains("not the one the release job produced"),
            "{}",
            release_step.detail
        );
        assert!(fixture.provider.calls().is_empty());
        assert!(fixture.uploader.calls().is_empty());
    }

    #[test]
    fn a_missing_sums_file_is_refused() {
        let mut fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture.req.expect_sums = Some(fixture.root.path().join("absent"));
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "failed");
        assert!(fixture.uploader.calls().is_empty());
    }

    #[test]
    fn upload_request_carries_the_assets_config_section() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
            &permit_toml(),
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
    fn rollback_by_hand_takes_to_version_accepts_split_and_verifies_identity_without_header() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
        let mut origin = fixture.req.origin.clone();
        origin.event = Some("workflow_dispatch".to_owned());
        let req = RollbackRequest {
            repo: fixture.req.repo.clone(),
            commit: COMMIT.to_owned(),
            target: "site".to_owned(),
            run: "run-rollback".to_owned(),
            to_version: OLD_VERSION.to_owned(),
            origin,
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
        assert_no_account(&fixture, &result);
    }

    #[test]
    fn version_order_in_the_list_does_not_break_the_compare_and_swap() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
            &permit_toml(),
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
            &permit_toml(),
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
    }

    #[test]
    fn failed_stage_that_did_not_take_effect_and_a_later_run_delivers() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
        assert_eq!(fixture.provider.calls().len(), 1);

        fixture.provider.fail_versions.lock().unwrap().clear();
        let second = fixture.run(&noop).unwrap();
        assert!(second.ok, "{}", second.journal.outcome);
        assert_eq!(second.journal.outcome, "delivered");
    }

    #[test]
    fn failed_stage_with_an_unknown_outcome_fails_the_run_without_a_rollback_write() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
    }

    #[test]
    fn concurrent_deployment_at_stage_stops_without_writing() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
    }

    #[test]
    fn idless_deployment_answer_adopts_the_list_entry_when_versions_match() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
    fn secret_changed_rollback_refusal_ends_rollback_failed_for_a_person() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
        let statuses = fixture.api.statuses();
        let last = statuses.last().unwrap();
        assert_eq!(last.state, StatusState::Failure);
        assert!(
            last.description.contains("secret") && last.description.contains("person"),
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
            rollback.detail.contains("secret") && rollback.detail.contains("person"),
            "{}",
            rollback.detail
        );
    }

    #[test]
    fn interrupt_between_upload_and_stage_ends_interrupted_without_a_deployment_write() {
        let mut fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
    fn missing_declaration_writes_a_failed_journal_and_status() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
        for step in ["guard", "permit"] {
            assert!(
                result.journal.steps.iter().any(|s| s.step == step && s.ok),
                "missing step {step}"
            );
        }
        assert_no_account(&fixture, &result);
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
                &permit_toml(),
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
            &permit_toml(),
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
    fn rollback_cas_mismatch_is_retried_within_the_budget() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
        let wait = |d: Duration| record_wait(&waits, d);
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
    }

    #[test]
    fn failing_declared_check_is_retried_before_failing_the_run() {
        let check_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = check_calls.clone();
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
        let wait = |d: Duration| record_wait(&waits, d);
        let result = fixture.run(&wait).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "delivered");
        assert_eq!(
            waits.into_inner().iter().sum::<Duration>(),
            Duration::from_secs(1)
        );
        assert_eq!(check_calls.load(Ordering::SeqCst), 3);
    }

    // ---- the guard (section a), the permit (section b) and the first activation (section c) ----

    const HEAD_OF_MAIN: &str = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";

    fn guard_fixture() -> Fixture {
        Fixture::new(
            &decl_text(),
            &permit_toml(),
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        )
    }

    /// The guard refused: a failure status says why, nothing else was written, the token stayed closed.
    fn assert_refused(fixture: &Fixture, result: &RunResult, expect: &str) {
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "refused");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "guard")
            .unwrap();
        assert!(!step.ok);
        assert!(step.detail.contains(expect), "{}", step.detail);
        let statuses = fixture.api.statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].state, StatusState::Failure);
        assert_eq!(statuses[0].context, "delivery/site");
        assert!(statuses[0].description.starts_with("refused: "));
        assert!(
            statuses[0].description.contains(expect),
            "{}",
            statuses[0].description
        );
        fixture.assert_untouched();
    }

    #[test]
    fn a_delivery_that_passes_the_guard_opens_the_token_once_and_names_the_permit_commit() {
        let fixture = guard_fixture();
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok);
        assert_eq!(result.journal.outcome, "delivered");
        assert_eq!(fixture.token_opened(), 1);
        assert_eq!(fixture.permit.reads(), vec!["delivery/repo.toml"]);
        let permit_step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "permit")
            .unwrap();
        assert!(
            permit_step.detail.contains(&DECLARATIONS_HEAD[..12]),
            "{}",
            permit_step.detail
        );
        let guard = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "guard")
            .unwrap();
        assert!(guard.detail.contains("push") && guard.detail.contains("refs/heads/main"));
    }

    #[test]
    fn a_pull_request_or_any_other_event_is_refused_before_the_permit_is_read() {
        for event in ["pull_request", "workflow_dispatch", "schedule", "Push", ""] {
            let mut fixture = guard_fixture();
            fixture.req.origin.event = Some(event.to_owned());
            let result = fixture.run(&noop).unwrap();
            assert_refused(&fixture, &result, "not \"push\"");
            assert!(fixture.permit.reads().is_empty(), "{event}");
        }
    }

    #[test]
    fn a_branch_or_tag_ref_is_refused_before_the_permit_is_read() {
        for git_ref in [
            "refs/heads/feature",
            "refs/heads/main2",
            "refs/heads/main/x",
            "refs/tags/main",
            "refs/pull/1/head",
            "main",
            "",
        ] {
            let mut fixture = guard_fixture();
            fixture.req.origin.git_ref = Some(git_ref.to_owned());
            let result = fixture.run(&noop).unwrap();
            assert_refused(&fixture, &result, "refs/heads/main");
            assert!(fixture.permit.reads().is_empty(), "{git_ref}");
        }
    }

    #[test]
    fn a_commit_that_is_not_on_main_is_refused_even_when_the_ref_says_main() {
        let fixture = guard_fixture();
        // main moved on to another commit, and this commit is not one of its ancestors.
        fixture.facts.set_head("owner/repo", HEAD_OF_MAIN);
        let result = fixture.run(&noop).unwrap();
        assert_refused(
            &fixture,
            &result,
            "neither the head of main nor an ancestor",
        );
        assert!(fixture.permit.reads().is_empty());
    }

    #[test]
    fn an_ancestor_of_the_main_head_passes_the_guard() {
        let fixture = guard_fixture();
        fixture.facts.set_head("owner/repo", HEAD_OF_MAIN);
        fixture.api.set_ancestor(COMMIT, HEAD_OF_MAIN);
        let result = fixture.run(&noop).unwrap();
        assert!(result.ok, "{}", result.journal.outcome);
        assert_eq!(result.journal.outcome, "delivered");
    }

    #[test]
    fn a_commit_the_forge_does_not_know_is_refused() {
        let fixture = guard_fixture();
        fixture.facts.set_head("owner/repo", HEAD_OF_MAIN);
        fixture.api.fail_compare_404();
        let result = fixture.run(&noop).unwrap();
        assert_refused(&fixture, &result, "unknown to the forge");
    }

    #[test]
    fn a_repository_without_a_main_branch_is_refused() {
        let fixture = guard_fixture();
        fixture.facts.remove_branch("owner/repo");
        let result = fixture.run(&noop).unwrap();
        assert_refused(&fixture, &result, "no main branch");
    }

    #[test]
    fn a_signature_the_forge_does_not_verify_is_refused_after_the_permit_is_read() {
        for reason in ["", "gpg.error.not_signed_commit"] {
            let fixture = guard_fixture();
            fixture.facts.set_signature(CommitSignature {
                verified: false,
                reason: reason.to_owned(),
                fingerprint: Some(FINGERPRINT.to_owned()),
            });
            let result = fixture.run(&noop).unwrap();
            assert_refused(&fixture, &result, "not report the signature");
            assert_eq!(
                fixture.permit.reads().len(),
                1,
                "the permit supplies the allowed keys"
            );
        }
    }

    #[test]
    fn a_verified_signature_by_a_key_the_permit_does_not_allow_is_refused() {
        let fixture = guard_fixture();
        fixture.facts.set_signature(CommitSignature {
            verified: true,
            reason: "valid".into(),
            fingerprint: Some(OTHER_FINGERPRINT.to_owned()),
        });
        let result = fixture.run(&noop).unwrap();
        assert_refused(&fixture, &result, OTHER_FINGERPRINT);
    }

    #[test]
    fn a_verified_signature_that_is_not_an_ssh_signature_is_refused() {
        let fixture = guard_fixture();
        fixture.facts.set_signature(CommitSignature {
            verified: true,
            reason: "valid".into(),
            fingerprint: None,
        });
        let result = fixture.run(&noop).unwrap();
        assert_refused(&fixture, &result, "only SSH signatures");
    }

    #[test]
    fn a_permit_that_cannot_be_read_or_is_wrong_is_refused_without_a_journal_before_the_token() {
        for case in ["file", "fetch fails", "other repository", "unparsable"] {
            let fixture = guard_fixture();
            match case {
                "file" => *fixture.permit.permit.lock().unwrap() = None,
                "fetch fails" => {
                    *fixture.permit.error.lock().unwrap() =
                        Some("cannot read the permit: git fetch of main failed".into());
                }
                "other repository" => {
                    let other = permit_toml().replace(
                        "repository = \"owner/repo\"",
                        "repository = \"owner/other\"",
                    );
                    *fixture.permit.permit.lock().unwrap() = Some(other.into_bytes());
                }
                _ => *fixture.permit.permit.lock().unwrap() = Some(b"schema = [[[".to_vec()),
            }
            let result = fixture.run(&noop).unwrap();
            // The signature is not checked yet: the commit is not accepted, so a failure status and no journal.
            assert!(!result.ok, "{case}");
            assert_eq!(result.journal.outcome, "refused", "{case}");
            assert!(
                result
                    .journal
                    .steps
                    .iter()
                    .any(|s| s.step == "permit" && !s.ok),
                "{case}"
            );
            let statuses = fixture.api.statuses();
            assert_eq!(statuses.len(), 1, "{case}");
            assert_eq!(statuses[0].state, StatusState::Failure, "{case}");
            assert!(statuses[0].description.starts_with("refused: "), "{case}");
            fixture.assert_untouched();
        }
    }

    #[test]
    fn the_permit_is_never_read_from_the_delivered_repository() {
        // The fake of the delivered repository asserts that it is only asked for .ci/delivery.toml; a permit
        // placed there (even at the permit's own path) is never looked at.
        let fixture = guard_fixture();
        fixture
            .api
            .seed("delivery/repo.toml", permit_toml().into_bytes());
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "delivered");
        assert_eq!(fixture.permit.reads(), vec!["delivery/repo.toml"]);
    }

    #[test]
    fn bindings_and_hosts_come_only_from_the_permit() {
        // The release asks for a KV namespace the permit does not hold: refused, however the repository's own
        // declaration reads.
        let fixture = guard_fixture();
        let mut wrangler = default_wrangler("site");
        wrangler["kv_namespaces"] = json!([{"binding": "KV", "id": "kv-not-in-the-permit"}]);
        seed_release_with(&fixture.api, "site", wrangler, json!(false));
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "failed");
        assert!(fixture.uploader.calls().is_empty());
        let uploaded_fixture = guard_fixture();
        let ok = uploaded_fixture.run(&noop).unwrap();
        assert!(ok.ok);
        let uploads = uploaded_fixture.uploader.calls();
        assert_eq!(uploads[0].account, ACCOUNT);
        assert_eq!(uploads[0].worker, "site");
    }

    #[test]
    fn a_rollback_is_refused_unless_it_is_a_dispatch_on_main() {
        for (event, git_ref, expect) in [
            ("push", "refs/heads/main", "not \"workflow_dispatch\""),
            ("workflow_dispatch", "refs/heads/feature", "refs/heads/main"),
        ] {
            let fixture = guard_fixture();
            let mut origin = fixture.req.origin.clone();
            origin.event = Some(event.to_owned());
            origin.git_ref = Some(git_ref.to_owned());
            let req = RollbackRequest {
                repo: fixture.req.repo.clone(),
                commit: COMMIT.to_owned(),
                target: "site".to_owned(),
                run: "run-rollback".to_owned(),
                to_version: OLD_VERSION.to_owned(),
                origin,
                deadline_secs: 120,
                interrupt: None,
            };
            let provider = fixture.provider.clone();
            let opened = fixture.opened.clone();
            let result = rollback(
                &req,
                &fixture.deps(),
                move |_permit| {
                    opened.fetch_add(1, Ordering::SeqCst);
                    Ok(Box::new(provider.clone()) as Box<dyn Provider>)
                },
                &noop,
            )
            .unwrap();
            assert_refused(&fixture, &result, expect);
        }
    }

    #[test]
    fn a_status_that_cannot_be_written_does_not_hide_the_refusal() {
        // `refused` writes its status best effort: a failing forge changes nothing about the outcome.
        let mut fixture = guard_fixture();
        fixture.req.origin.event = Some("pull_request".to_owned());
        fixture.api.fail_statuses();
        let result = fixture.run(&noop).unwrap();
        assert!(!result.ok);
        assert_eq!(result.journal.outcome, "refused");
        fixture.assert_untouched();
    }

    fn r2_release(fixture: &Fixture, jurisdiction: Option<&str>) {
        let mut wrangler = default_wrangler("site");
        let mut bucket = json!({"binding": "DATA", "bucket_name": "eu-data"});
        if let Some(value) = jurisdiction {
            bucket["jurisdiction"] = json!(value);
        }
        wrangler["r2_buckets"] = json!([bucket]);
        seed_release_with(&fixture.api, "site", wrangler, json!(false));
    }

    fn r2_fixture() -> Fixture {
        let permit = permit_toml().replace(
            "r2 = [\"bucket-1\"]",
            "r2 = [{ bucket = \"eu-data\", jurisdiction = \"eu\" }]",
        );
        Fixture::new(
            &decl_text(),
            &permit,
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        )
    }

    #[test]
    fn an_eu_r2_bucket_the_permit_names_is_uploaded_with_its_jurisdiction() {
        let fixture = r2_fixture();
        r2_release(&fixture, Some("eu"));
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "delivered");
        let uploads = fixture.uploader.calls();
        assert!(uploads[0]
            .bindings
            .contains(&crate::upload::Binding::R2Bucket {
                name: "DATA".into(),
                bucket_name: "eu-data".into(),
                jurisdiction: Some("eu".into()),
            }));
    }

    #[test]
    fn an_r2_bucket_without_the_jurisdiction_the_permit_names_is_refused() {
        let fixture = r2_fixture();
        r2_release(&fixture, None);
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "failed");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "bindings")
            .unwrap();
        assert!(
            !step.ok && step.detail.contains("no jurisdiction"),
            "{}",
            step.detail
        );
        assert!(fixture.uploader.calls().is_empty());
        assert!(fixture.provider.calls().is_empty());
    }

    // ---- the CI gate, the unit's credentials and the journal client ----

    #[test]
    fn a_required_status_that_is_not_success_refuses_before_the_token() {
        for (case, ci, expect) in [
            ("missing", vec![], "no status"),
            (
                "other context only",
                vec![("lint", StatusState::Success)],
                "no status",
            ),
            (
                "pending",
                vec![("ci / release (push)", StatusState::Pending)],
                "is pending",
            ),
            (
                "failure",
                vec![("ci / release (push)", StatusState::Failure)],
                "is failure",
            ),
            (
                "error",
                vec![("ci / release (push)", StatusState::Error)],
                "is error",
            ),
            (
                // newest first: the newest update of the context decides
                "newest is failure",
                vec![
                    ("ci / release (push)", StatusState::Failure),
                    ("ci / release (push)", StatusState::Success),
                ],
                "is failure",
            ),
        ] {
            let fixture = guard_fixture();
            fixture.api.set_ci(&ci);
            let result = fixture.run(&noop).unwrap();
            assert!(!result.ok, "{case}");
            assert_eq!(result.journal.outcome, "refused", "{case}");
            let step = result
                .journal
                .steps
                .iter()
                .find(|s| s.step == "guard")
                .unwrap();
            assert!(step.detail.contains(expect), "{case}: {}", step.detail);
            fixture.assert_untouched();
        }
    }

    #[test]
    fn the_newest_success_of_a_required_status_passes_even_after_older_failures() {
        let fixture = guard_fixture();
        fixture.api.set_ci(&[
            ("ci / release (push)", StatusState::Success),
            ("ci / release (push)", StatusState::Failure),
        ]);
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "delivered");
    }

    #[test]
    fn a_rollback_does_not_need_the_release_status() {
        let fixture = Fixture::new(
            &decl_text(),
            &permit_toml(),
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
        fixture.api.set_ci(&[]);
        let mut origin = fixture.req.origin.clone();
        origin.event = Some("workflow_dispatch".to_owned());
        let req = RollbackRequest {
            repo: fixture.req.repo.clone(),
            commit: COMMIT.to_owned(),
            target: "site".to_owned(),
            run: "run-rollback".to_owned(),
            to_version: OLD_VERSION.to_owned(),
            origin,
            deadline_secs: 120,
            interrupt: None,
        };
        let provider = fixture.provider.clone();
        let result = rollback(
            &req,
            &fixture.deps(),
            move |_permit| Ok(Box::new(provider.clone()) as Box<dyn Provider>),
            &noop,
        )
        .unwrap();
        assert_eq!(result.journal.outcome, "rolled_back_by_hand");
    }

    #[test]
    fn a_unit_has_no_job_event_and_the_other_gates_still_hold() {
        let mut fixture = guard_fixture();
        fixture.req.origin.event = None;
        fixture.req.origin.git_ref = None;
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "delivered");
        // Without an event the commit must still be main's head or an ancestor of it.
        let mut fixture = guard_fixture();
        fixture.req.origin.event = None;
        fixture.req.origin.git_ref = None;
        fixture.facts.set_head("owner/repo", HEAD_OF_MAIN);
        let result = fixture.run(&noop).unwrap();
        assert_refused(
            &fixture,
            &result,
            "neither the head of main nor an ancestor",
        );
    }

    #[test]
    fn the_journal_is_written_through_the_journal_client_only() {
        let fixture = guard_fixture();
        let journal_api = FakeApi::new(&decl_text());
        let deps = Dependencies {
            journal: &journal_api,
            ..fixture.deps()
        };
        let provider = fixture.provider.clone();
        let result = deliver(
            &fixture.req,
            &deps,
            move |_permit| Ok(Box::new(provider.clone()) as Box<dyn Provider>),
            &fixture.uploader,
            &noop,
        )
        .unwrap();
        assert_eq!(result.journal.outcome, "delivered");
        assert_eq!(journal_puts(&journal_api).len(), 1);
        assert!(journal_puts(&fixture.api).is_empty());
        // The release is still read with the reading client.
        assert!(fixture.api.gets().iter().any(|f| f == "release.json"));
    }

    /// A credentials directory whose Cloudflare token file would be refused if it were opened (group-readable).
    fn poisoned_tokens(fixture: &Fixture) -> TokenSource {
        use std::os::unix::fs::PermissionsExt;
        let dir = fixture.root.path().join("credentials");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(CLOUDFLARE_TOKEN_FILE);
        std::fs::write(&file, "cf-secret-token\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        TokenSource::Directory(dir)
    }

    fn run_with_poisoned_token(fixture: &Fixture) -> RunResult {
        let http: Arc<dyn Http> = fixture.http.clone();
        fixture
            .run_with(
                &noop,
                crate::cloudflare::provider_factory(http, poisoned_tokens(fixture)),
            )
            .unwrap()
    }

    #[test]
    fn the_token_file_is_opened_when_every_gate_has_passed() {
        // The proof that the poisoned file would be noticed: the run reaches it and fails on it.
        let fixture = guard_fixture();
        let result = run_with_poisoned_token(&fixture);
        assert_eq!(result.journal.outcome, "failed");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "current")
            .unwrap();
        assert!(step.detail.contains("group or others"), "{}", step.detail);
        assert!(!step.detail.contains("cf-secret-token"));
        // Everything before it ran: the release was fetched and its bindings were checked.
        assert!(result
            .journal
            .steps
            .iter()
            .any(|s| s.step == "bindings" && s.ok));
    }

    #[test]
    fn the_token_file_is_never_opened_when_a_gate_refuses() {
        type Setup = fn(&mut Fixture);
        let gates: Vec<(&str, Setup, &str)> = vec![
            (
                "event",
                |f| f.req.origin.event = Some("pull_request".into()),
                "refused",
            ),
            (
                "ref",
                |f| f.req.origin.git_ref = Some("refs/heads/x".into()),
                "refused",
            ),
            (
                "ancestry",
                |f| f.facts.set_head("owner/repo", HEAD_OF_MAIN),
                "refused",
            ),
            (
                "signature",
                |f| {
                    f.facts.set_signature(CommitSignature {
                        verified: false,
                        reason: String::new(),
                        fingerprint: None,
                    })
                },
                "refused",
            ),
            (
                "signer",
                |f| {
                    f.facts.set_signature(CommitSignature {
                        verified: true,
                        reason: String::new(),
                        fingerprint: Some(OTHER_FINGERPRINT.into()),
                    })
                },
                "refused",
            ),
            ("ci", |f| f.api.set_ci(&[]), "refused"),
            (
                "permit",
                |f| *f.permit.permit.lock().unwrap() = None,
                "refused",
            ),
            (
                "first activation",
                |f| {
                    let text = permit_toml().replace(
                        "first_activation = \"register 2026-12-18: the site goes live on landing\"\n",
                        "",
                    );
                    *f.permit.permit.lock().unwrap() = Some(text.into_bytes());
                },
                "not_activated",
            ),
            ("declaration", |f| f.api.remove_declaration(), "failed"),
            (
                "sums",
                |f| {
                    let path = f.root.path().join("other.sums");
                    std::fs::write(&path, "x\n").unwrap();
                    f.req.expect_sums = Some(path);
                },
                "failed",
            ),
            (
                "bindings",
                |f| {
                    let mut wrangler = default_wrangler("site");
                    wrangler["kv_namespaces"] =
                        json!([{"binding": "KV", "id": "not-in-the-permit"}]);
                    seed_release_with(&f.api, "site", wrangler, json!(false));
                },
                "failed",
            ),
        ];
        for (gate, setup, outcome) in gates {
            let mut fixture = guard_fixture();
            setup(&mut fixture);
            let result = run_with_poisoned_token(&fixture);
            assert_eq!(result.journal.outcome, outcome, "{gate}");
            let text = serde_json::to_string(&result.journal).unwrap();
            assert!(
                !text.contains("group or others"),
                "{gate}: the token file was opened: {text}"
            );
            assert!(fixture.provider.calls().is_empty(), "{gate}");
            assert!(fixture.uploader.calls().is_empty(), "{gate}");
        }
    }

    #[test]
    fn the_newest_status_decides_whatever_order_the_forge_lists_them_in() {
        let fixture = guard_fixture();
        let status = |state, created: &str| CommitStatus {
            state,
            context: "ci / release (push)".into(),
            description: String::new(),
            target_url: None,
            created: created.into(),
        };
        // Oldest first, with the newest being the failure.
        *fixture.api.ci.lock().unwrap() = vec![
            status(StatusState::Success, "2026-12-17T10:00:00Z"),
            status(StatusState::Failure, "2026-12-17T11:00:00Z"),
        ];
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "refused");
        // Oldest first, with the newest being the success.
        let fixture = guard_fixture();
        *fixture.api.ci.lock().unwrap() = vec![
            status(StatusState::Failure, "2026-12-17T10:00:00Z"),
            status(StatusState::Success, "2026-12-17T11:00:00Z"),
        ];
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "delivered");
    }

    // ---- the release-asset source ----

    fn release_source_fixture() -> Fixture {
        let permit = permit_toml().replacen(
            "worker = \"site\"\n",
            "worker = \"site\"\nsource = \"release\"\n",
            1,
        );
        Fixture::new(
            &decl_text(),
            &permit,
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        )
    }

    /// A unit: the release's own sums are the reference, which the permit says explicitly.
    fn unit_fixture() -> Fixture {
        let permit = permit_toml().replacen(
            "worker = \"site\"\n",
            "worker = \"site\"\nsource = \"release\"\nsums = \"release\"\n",
            1,
        );
        let mut fixture = Fixture::new(
            &decl_text(),
            &permit,
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture.req.expect_sums = None;
        fixture
    }

    fn tag() -> String {
        format!("delivery-site-{COMMIT}")
    }

    #[test]
    fn a_target_with_source_release_is_delivered_from_the_release_assets() {
        let fixture = release_source_fixture();
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "delivered");
        // The sums first, then the rest; every lookup is for this commit's release.
        assert_eq!(
            fixture.api.asset_lookups.lock().unwrap().clone(),
            vec![
                (tag(), "SHA256SUMS".to_owned()),
                (tag(), "release.json".to_owned()),
                (tag(), "bundle.tar.gz".to_owned()),
            ]
        );
        assert_eq!(
            fixture.download.served(),
            vec!["SHA256SUMS", "release.json", "bundle.tar.gz"]
        );
        // Nothing was read from the generic package registry.
        assert!(fixture.api.gets().is_empty());
        // The journal is a generic package file written with the package-write credential, not a release asset.
        assert_eq!(journal_puts(&fixture.api).len(), 1);
        assert_eq!(fixture.token_opened(), 1);
    }

    #[test]
    fn a_target_without_a_source_still_reads_the_package_registry() {
        let fixture = guard_fixture();
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "delivered");
        assert!(fixture.api.asset_lookups.lock().unwrap().is_empty());
        assert!(fixture.download.served().is_empty());
        assert!(fixture.api.gets().iter().any(|f| f == "bundle.tar.gz"));
    }

    #[test]
    fn release_assets_whose_sums_are_not_the_release_jobs_are_refused_before_the_bundle_is_downloaded(
    ) {
        let mut fixture = release_source_fixture();
        let path = fixture.root.path().join("other.sums");
        std::fs::write(
            &path,
            "0000000000000000000000000000000000000000000000000000000000000000  release.json\n",
        )
        .unwrap();
        fixture.req.expect_sums = Some(path);
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "failed");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "release")
            .unwrap();
        assert!(
            step.detail.contains("not the one the release job produced"),
            "{}",
            step.detail
        );
        assert_eq!(fixture.download.served(), vec!["SHA256SUMS"]);
        assert_eq!(fixture.token_opened(), 0);
        assert!(fixture.uploader.calls().is_empty());
    }

    #[test]
    fn an_asset_replaced_after_the_sums_were_read_is_refused() {
        for replaced in ["bundle.tar.gz", "release.json"] {
            let fixture = release_source_fixture();
            // Prepare the sums file first (the run reads it from the seeded files), then arm the replacement.
            let default_sums = fixture.root.path().join("expected.sums");
            expect_sums_file(&fixture.api, &default_sums);
            let mut forged = fixture.api.file_bytes(replaced);
            forged.extend_from_slice(b" ");
            *fixture.download.replace_after.lock().unwrap() =
                Some(("SHA256SUMS".to_owned(), replaced.to_owned(), forged));
            let result = fixture.run(&noop).unwrap();
            assert_eq!(result.journal.outcome, "failed", "{replaced}");
            let step = result
                .journal
                .steps
                .iter()
                .find(|s| s.step == "release")
                .unwrap();
            assert!(!step.ok, "{replaced}");
            assert!(
                step.detail.contains("mismatch") || step.detail.contains("differ"),
                "{replaced}: {}",
                step.detail
            );
            assert_eq!(fixture.token_opened(), 0, "{replaced}");
            assert!(fixture.uploader.calls().is_empty(), "{replaced}");
        }
    }

    #[test]
    fn a_release_without_one_of_the_assets_fails_before_the_token() {
        let fixture = release_source_fixture();
        fixture.api.files.lock().unwrap().remove("bundle.tar.gz");
        // `run` refreshes the sums file from the fixture's files, which no longer has the bundle: keep the
        // sums the fixture had.
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "failed");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "release")
            .unwrap();
        assert!(
            step.detail.contains("no asset bundle.tar.gz"),
            "{}",
            step.detail
        );
        assert_eq!(fixture.token_opened(), 0);
    }

    #[test]
    fn status_times_are_parsed_not_compared_as_text() {
        let status = |state, created: &str| CommitStatus {
            state,
            context: "ci / release (push)".into(),
            description: String::new(),
            target_url: None,
            created: created.into(),
        };
        // 09:00 UTC (failure) is later than 10:00+02:00 = 08:00 UTC (success), though the text sorts the other way.
        let fixture = guard_fixture();
        *fixture.api.ci.lock().unwrap() = vec![
            status(StatusState::Success, "2026-12-17T10:00:00+02:00"),
            status(StatusState::Failure, "2026-12-17T09:00:00Z"),
        ];
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "refused");
        // And the other way: the later instant is the success.
        let fixture = guard_fixture();
        *fixture.api.ci.lock().unwrap() = vec![
            status(StatusState::Failure, "2026-12-17T09:30:00Z"),
            status(StatusState::Success, "2026-12-17T12:00:00+02:00"),
        ];
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "delivered");
    }

    #[test]
    fn an_empty_or_unreadable_status_time_refuses_the_required_status() {
        for created in ["", "yesterday", "2026-12-17 10:00:00"] {
            let fixture = guard_fixture();
            *fixture.api.ci.lock().unwrap() = vec![CommitStatus {
                state: StatusState::Success,
                context: "ci / release (push)".into(),
                description: String::new(),
                target_url: None,
                created: created.into(),
            }];
            let result = fixture.run(&noop).unwrap();
            assert_eq!(result.journal.outcome, "refused", "{created:?}");
            let step = result
                .journal
                .steps
                .iter()
                .find(|s| s.step == "guard")
                .unwrap();
            assert!(
                step.detail.contains("cannot read"),
                "{created:?}: {}",
                step.detail
            );
            fixture.assert_untouched();
        }
    }

    #[test]
    fn an_unreadable_time_on_another_context_does_not_matter() {
        let fixture = guard_fixture();
        let mut statuses = fixture.api.ci.lock().unwrap().clone();
        statuses.push(CommitStatus {
            state: StatusState::Failure,
            context: "lint".into(),
            description: String::new(),
            target_url: None,
            created: "garbage".into(),
        });
        *fixture.api.ci.lock().unwrap() = statuses;
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "delivered");
    }

    // ---- what the release's source proves ----

    #[test]
    fn without_expect_sums_the_releases_own_sums_are_the_reference_and_the_journal_says_so() {
        let fixture = unit_fixture();
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "delivered");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "source")
            .unwrap();
        assert!(step.ok);
        assert!(
            step.detail.contains("created by job-token-identity"),
            "{}",
            step.detail
        );
        assert!(
            step.detail.contains("own SHA256SUMS is the reference"),
            "{}",
            step.detail
        );
    }

    #[test]
    fn a_release_replaced_consistently_is_delivered_without_expect_sums_and_refused_with_it() {
        // The stated limit: whoever can write the release can replace release.json, SHA256SUMS and the bundle
        // together, and a unit with no other copy of the sums cannot tell (here the `release-sums` status is
        // written for the replaced digest too: the same job token can write both). The writers of the repository and its job tokens can do that; the package source is stricter.
        let fixture = release_source_fixture();
        let original_sums = fixture.root.path().join("original.sums");
        expect_sums_file(&fixture.api, &original_sums);
        let mut wrangler = default_wrangler("site");
        wrangler["vars"] = json!({"PUBLIC": "replaced"});
        seed_release_with(&fixture.api, "site", wrangler, json!(false));

        let without = unit_fixture();
        let mut wrangler = default_wrangler("site");
        wrangler["vars"] = json!({"PUBLIC": "replaced"});
        seed_release_with(&without.api, "site", wrangler, json!(false));
        let result = without.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "delivered");

        let mut with = fixture;
        with.req.expect_sums = Some(original_sums);
        let result = with.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "failed");
        assert_eq!(with.token_opened(), 0);
    }

    #[test]
    fn a_release_json_for_another_commit_or_program_is_refused_whatever_the_sums_say() {
        for (field, value) in [("commit", "f".repeat(40)), ("program", "other".to_owned())] {
            let fixture = unit_fixture();
            // A consistent release (its own sums match) whose release.json names something else.
            let bundle = fixture.api.file_bytes("bundle.tar.gz");
            let mut release_json: serde_json::Value =
                serde_json::from_slice(&fixture.api.file_bytes("release.json")).unwrap();
            release_json[field] = json!(value);
            let release_bytes = release_json.to_string().into_bytes();
            let sums = format!(
                "{}  release.json\n{}  bundle.tar.gz\n",
                release::sha256_hex(&release_bytes),
                release::sha256_hex(&bundle)
            );
            fixture.api.seed("release.json", release_bytes);
            fixture.api.seed("SHA256SUMS", sums.into_bytes());
            let result = fixture.run(&noop).unwrap();
            assert_eq!(result.journal.outcome, "failed", "{field}");
            let step = result
                .journal
                .steps
                .iter()
                .find(|s| s.step == "release")
                .unwrap();
            assert!(step.detail.contains(field), "{field}: {}", step.detail);
            assert_eq!(fixture.token_opened(), 0, "{field}");
        }
    }

    #[test]
    fn a_missing_or_draft_release_is_refused_before_anything_is_downloaded() {
        let fixture = release_source_fixture();
        fixture.facts.releases.lock().unwrap().clear();
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "failed");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "source")
            .unwrap();
        assert!(
            step.detail.contains("there is no release delivery-site-"),
            "{}",
            step.detail
        );
        assert!(fixture.download.served().is_empty());
        assert_eq!(fixture.token_opened(), 0);

        let fixture = release_source_fixture();
        fixture.facts.releases.lock().unwrap().insert(
            tag(),
            guard::ReleaseInfo {
                author: "someone".into(),
                draft: true,
                assets: Vec::new(),
            },
        );
        let result = fixture.run(&noop).unwrap();
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "source")
            .unwrap();
        assert!(step.detail.contains("is a draft"), "{}", step.detail);
        assert!(fixture.download.served().is_empty());
        assert_eq!(fixture.token_opened(), 0);
    }

    #[test]
    fn a_permit_that_wants_external_sums_refuses_a_run_without_them() {
        // The default permit is sums = "external": leaving out --expect-sums cannot lower the level.
        for fixture in [release_source_fixture(), guard_fixture()] {
            let mut fixture = fixture;
            fixture.req.expect_sums = None;
            let result = fixture.run(&noop).unwrap();
            assert_eq!(result.journal.outcome, "failed");
            let step = result
                .journal
                .steps
                .iter()
                .find(|s| s.step == "sums")
                .unwrap();
            assert!(
                !step.ok && step.detail.contains("--expect-sums"),
                "{}",
                step.detail
            );
            assert!(fixture.download.served().is_empty());
            assert!(fixture.api.gets().is_empty());
            assert_eq!(fixture.token_opened(), 0);
        }
    }

    #[test]
    fn a_unit_permit_still_honours_expect_sums_when_it_is_given() {
        let mut fixture = unit_fixture();
        let path = fixture.root.path().join("other.sums");
        std::fs::write(&path, "x\n").unwrap();
        fixture.req.expect_sums = Some(path);
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "failed");
        assert_eq!(fixture.token_opened(), 0);
    }

    #[test]
    fn a_release_by_an_account_the_permit_does_not_list_is_refused_before_anything_is_downloaded() {
        let permit = permit_toml().replacen(
            "worker = \"site\"\n",
            "worker = \"site\"\nsource = \"release\"\nrelease_authors = [\"someone-else\"]\n",
            1,
        );
        let fixture = Fixture::new(
            &decl_text(),
            &permit,
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "failed");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "source")
            .unwrap();
        assert!(
            step.detail.contains("job-token-identity") && step.detail.contains("release_authors"),
            "{}",
            step.detail
        );
        assert!(fixture.download.served().is_empty());
        assert_eq!(fixture.token_opened(), 0);
    }

    #[test]
    fn a_release_by_a_listed_account_is_delivered() {
        let permit = permit_toml().replacen(
            "worker = \"site\"\n",
            "worker = \"site\"\nsource = \"release\"\nrelease_authors = [\"other\", \"job-token-identity\"]\n",
            1,
        );
        let fixture = Fixture::new(
            &decl_text(),
            &permit,
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "delivered");
    }

    // ---- the tamper-evident binding: the `release-sums` status ----

    fn set_release_sums(fixture: &Fixture, statuses: Vec<CommitStatus>) {
        *fixture.api.release_sums.lock().unwrap() = Some(statuses);
    }

    fn sums_digest(fixture: &Fixture) -> String {
        release::sha256_hex(&fixture.api.file_bytes("SHA256SUMS"))
    }

    #[test]
    fn a_release_whose_digest_is_recorded_on_the_commit_is_delivered_and_the_journal_says_so() {
        let fixture = release_source_fixture();
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "delivered");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "sums_binding")
            .unwrap();
        assert!(
            step.ok
                && step
                    .detail
                    .contains(&format!("release-sums/delivery-site-{COMMIT}")),
            "{}",
            step.detail
        );
    }

    #[test]
    fn a_release_without_a_release_sums_status_is_refused_before_the_token() {
        let fixture = release_source_fixture();
        set_release_sums(&fixture, vec![]);
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "failed");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "sums_binding")
            .unwrap();
        assert!(step.detail.contains("did not record"), "{}", step.detail);
        assert_eq!(fixture.token_opened(), 0);
        assert!(fixture.uploader.calls().is_empty());
    }

    #[test]
    fn a_digest_that_is_not_the_releases_is_refused() {
        let fixture = release_source_fixture();
        set_release_sums(
            &fixture,
            vec![sums_status(
                &format!("sha256:{}", "0".repeat(64)),
                StatusState::Success,
            )],
        );
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "failed");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "sums_binding")
            .unwrap();
        assert!(step.detail.contains("not the digest"), "{}", step.detail);
        assert_eq!(fixture.token_opened(), 0);
    }

    #[test]
    fn one_conflicting_status_among_correct_ones_refuses_the_delivery() {
        // A later replacement of the release can only ADD a status (statuses cannot be deleted): the conflict
        // is what makes it visible.
        let fixture = release_source_fixture();
        let right = format!("sha256:{}", sums_digest(&fixture));
        set_release_sums(
            &fixture,
            vec![
                sums_status(&format!("sha256:{}", "f".repeat(64)), StatusState::Success),
                sums_status(&right, StatusState::Success),
            ],
        );
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "failed");
        assert_eq!(fixture.token_opened(), 0);
        // The same digest written twice is no conflict.
        let fixture = release_source_fixture();
        let right = format!("sha256:{}", sums_digest(&fixture));
        set_release_sums(
            &fixture,
            vec![
                sums_status(&right, StatusState::Success),
                sums_status(&right, StatusState::Success),
            ],
        );
        assert_eq!(fixture.run(&noop).unwrap().journal.outcome, "delivered");
    }

    #[test]
    fn only_the_context_of_the_delivered_tag_counts_whatever_the_commit_also_carries() {
        // One commit holds several releases, each bound under its own tag: another release's status, right or wrong, is
        // none of this delivery's business.
        let other = format!("delivery-other-{COMMIT}");
        let fixture = release_source_fixture();
        let right = format!("sha256:{}", sums_digest(&fixture));
        let wrong = format!("sha256:{}", "0".repeat(64));
        set_release_sums(
            &fixture,
            vec![
                sums_status_of(&other, &wrong, StatusState::Success),
                sums_status(&right, StatusState::Success),
            ],
        );
        assert_eq!(fixture.run(&noop).unwrap().journal.outcome, "delivered");
        // The right digest under ANOTHER tag's context does not stand in for this release's own status.
        let fixture = release_source_fixture();
        let right = format!("sha256:{}", sums_digest(&fixture));
        set_release_sums(
            &fixture,
            vec![sums_status_of(&other, &right, StatusState::Success)],
        );
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "failed");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "sums_binding")
            .unwrap();
        assert!(step.detail.contains("did not record"), "{}", step.detail);
        assert_eq!(fixture.token_opened(), 0);
        // The old fixed context is no longer read either.
        let fixture = release_source_fixture();
        let right = format!("sha256:{}", sums_digest(&fixture));
        let mut old = sums_status(&right, StatusState::Success);
        old.context = "release-sums".into();
        set_release_sums(&fixture, vec![old]);
        assert_eq!(fixture.run(&noop).unwrap().journal.outcome, "failed");
    }

    #[test]
    fn a_release_sums_status_that_is_not_success_does_not_count() {
        let fixture = release_source_fixture();
        let right = format!("sha256:{}", sums_digest(&fixture));
        set_release_sums(&fixture, vec![sums_status(&right, StatusState::Pending)]);
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "failed");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "sums_binding")
            .unwrap();
        assert!(step.detail.contains("is success"), "{}", step.detail);
    }

    #[test]
    fn an_asset_newer_than_the_newest_required_success_is_refused() {
        let fixture = release_source_fixture();
        let mut info = fixture
            .facts
            .releases
            .lock()
            .unwrap()
            .get(&tag())
            .cloned()
            .unwrap();
        // The bundle was uploaded after the CI went green (00:00:00Z).
        info.assets[2].created_at = "2026-12-17T00:00:01Z".into();
        fixture.facts.releases.lock().unwrap().insert(tag(), info);
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "failed");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "source")
            .unwrap();
        assert!(
            step.detail.contains("bundle.tar.gz")
                && step.detail.contains("after the newest required status"),
            "{}",
            step.detail
        );
        assert!(fixture.download.served().is_empty());
        assert_eq!(fixture.token_opened(), 0);
        // An unreadable asset time refuses too, and a missing asset entry.
        for broken in ["", "soon"] {
            let fixture = release_source_fixture();
            let mut info = fixture
                .facts
                .releases
                .lock()
                .unwrap()
                .get(&tag())
                .cloned()
                .unwrap();
            info.assets[0].created_at = broken.into();
            fixture.facts.releases.lock().unwrap().insert(tag(), info);
            assert_eq!(
                fixture.run(&noop).unwrap().journal.outcome,
                "failed",
                "{broken:?}"
            );
        }
        let fixture = release_source_fixture();
        let mut info = fixture
            .facts
            .releases
            .lock()
            .unwrap()
            .get(&tag())
            .cloned()
            .unwrap();
        info.assets.pop();
        fixture.facts.releases.lock().unwrap().insert(tag(), info);
        assert_eq!(fixture.run(&noop).unwrap().journal.outcome, "failed");
    }

    #[test]
    fn an_asset_created_with_the_green_status_or_before_it_passes() {
        let fixture = release_source_fixture();
        let mut info = fixture
            .facts
            .releases
            .lock()
            .unwrap()
            .get(&tag())
            .cloned()
            .unwrap();
        for asset in &mut info.assets {
            asset.created_at = "2026-12-16T23:59:59+00:00".into();
        }
        fixture.facts.releases.lock().unwrap().insert(tag(), info);
        assert_eq!(fixture.run(&noop).unwrap().journal.outcome, "delivered");
    }

    #[test]
    fn the_package_source_needs_no_release_sums_status() {
        let fixture = guard_fixture();
        set_release_sums(&fixture, vec![]);
        assert_eq!(fixture.run(&noop).unwrap().journal.outcome, "delivered");
    }

    // ---- the spool source ----

    fn spool_fixture() -> (Fixture, tempfile::TempDir) {
        use std::os::unix::fs::PermissionsExt;
        let permit = permit_toml().replacen(
            "worker = \"site\"\n",
            "worker = \"site\"\nsource = \"spool\"\n",
            1,
        );
        let mut fixture = Fixture::new(
            &decl_text(),
            &permit,
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture.req.expect_sums = None;
        // The build unit's output: the fixture's release in a directory under /tmp (root-owned, sticky).
        let dir = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        for name in ["release.json", "SHA256SUMS", "bundle.tar.gz"] {
            let path = dir.path().join(name);
            std::fs::write(&path, fixture.api.file_bytes(name)).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let owner = std::fs::metadata("/proc/self").unwrap().uid();
        fixture.req.spool = Some(crate::spool::SpoolConfig {
            dir: dir.path().to_path_buf(),
            owner,
            // In a container root may be mapped to another uid: /tmp is trusted by whoever owns it here.
            ancestors_also_owned_by: vec![std::fs::metadata("/tmp").unwrap().uid()],
        });
        // Nothing of the release is served by the forge: only the spool has it.
        fixture.api.files.lock().unwrap().clear();
        set_release_sums(&fixture, vec![]);
        (fixture, dir)
    }

    use std::os::unix::fs::MetadataExt;

    #[test]
    fn a_spool_target_is_delivered_from_the_build_units_directory_without_the_forge() {
        let (fixture, _dir) = spool_fixture();
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "delivered");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "source")
            .unwrap();
        assert!(
            step.detail.contains("build unit's spool"),
            "{}",
            step.detail
        );
        // Neither the package registry nor a forge release was read, and no release-sums status is needed.
        assert!(fixture.api.gets().is_empty());
        assert!(fixture.api.asset_lookups.lock().unwrap().is_empty());
        assert!(fixture.download.served().is_empty());
        assert!(result
            .journal
            .steps
            .iter()
            .all(|s| s.step != "sums_binding"));
        // The journal is still a generic package file.
        assert_eq!(journal_puts(&fixture.api).len(), 1);
    }

    #[test]
    fn a_release_built_by_cidr_worker_build_is_delivered_from_its_spool() {
        use std::os::unix::fs::PermissionsExt;
        // The release of `cidr::fixture` (the real `cidr worker build`, program `ui`, Worker `example-ui`, commit COMMIT)
        // and a permit that names exactly its bindings: the whole delivery runs on what the builder wrote.
        assert_eq!(cidr::fixture::COMMIT, COMMIT);
        let decl = decl_text().replacen(
            "program = \"site\"",
            &format!("program = \"{}\"", cidr::fixture::PROGRAM),
            1,
        );
        let permit = format!(
            r#"
schema = 1
repository = "owner/repo"
allowed_signers = ["{FINGERPRINT}"]
required_statuses = ["ci / release (push)"]

[[target]]
name = "site"
program = "{}"
account = "{ACCOUNT}"
worker = "{}"
source = "spool"
first_activation = "register 2026-12-18: the site goes live on landing"
hosts = ["{HOST}"]

[target.bindings]
plain_text = true
assets = true
"#,
            cidr::fixture::PROGRAM,
            cidr::fixture::WORKER
        );
        let mut fixture = Fixture::new(
            &decl,
            &permit,
            vec![deployment(&[(OLD_VERSION, 100.0)])],
            identity_ok_responder,
            false,
        );
        fixture.req.expect_sums = None;
        let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let dir = root.path().join("spool");
        cidr::fixture::build_into(&dir).unwrap();
        fixture.req.spool = Some(crate::spool::SpoolConfig {
            dir,
            owner: std::fs::metadata("/proc/self").unwrap().uid(),
            ancestors_also_owned_by: vec![std::fs::metadata("/tmp").unwrap().uid()],
        });
        // Nothing of the release is served by the forge: only the builder's spool has it.
        fixture.api.files.lock().unwrap().clear();
        set_release_sums(&fixture, vec![]);
        let result = fixture.run(&noop).unwrap();
        let detail: Vec<String> = result
            .journal
            .steps
            .iter()
            .map(|s| format!("{} ok={} {}", s.step, s.ok, s.detail))
            .collect();
        assert_eq!(result.journal.outcome, "delivered", "{detail:#?}");
        assert!(fixture.api.gets().is_empty());
        assert_eq!(fixture.uploader.calls().len(), 1);
    }

    #[test]
    fn a_spool_file_changed_after_the_sums_were_written_is_refused() {
        let (fixture, dir) = spool_fixture();
        let path = dir.path().join("bundle.tar.gz");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[0] ^= 1;
        std::fs::write(&path, bytes).unwrap();
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "failed");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "release")
            .unwrap();
        assert!(step.detail.contains("mismatch"), "{}", step.detail);
        assert_eq!(fixture.token_opened(), 0);
    }

    #[test]
    fn a_spool_that_somebody_else_can_write_is_refused_before_the_token() {
        use std::os::unix::fs::PermissionsExt;
        let (fixture, dir) = spool_fixture();
        std::fs::set_permissions(
            dir.path().join("SHA256SUMS"),
            std::fs::Permissions::from_mode(0o666),
        )
        .unwrap();
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "failed");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "release")
            .unwrap();
        assert!(
            step.detail.contains("writable by group or others"),
            "{}",
            step.detail
        );
        assert_eq!(fixture.token_opened(), 0);
        assert!(fixture.uploader.calls().is_empty());

        let (fixture, dir) = spool_fixture();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let result = fixture.run(&noop).unwrap();
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "source")
            .unwrap();
        assert!(
            !step.ok && step.detail.contains("writable by group or others"),
            "{}",
            step.detail
        );
        assert_eq!(fixture.token_opened(), 0);
    }

    #[test]
    fn a_spool_target_without_a_bundle_dir_is_refused() {
        let (mut fixture, _dir) = spool_fixture();
        fixture.req.spool = None;
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "failed");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "source")
            .unwrap();
        assert!(step.detail.contains("--bundle-dir"), "{}", step.detail);
        assert_eq!(fixture.token_opened(), 0);
    }

    #[test]
    fn a_spool_of_another_commit_is_refused_whatever_its_sums_say() {
        let (fixture, dir) = spool_fixture();
        let mut release_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("release.json")).unwrap())
                .unwrap();
        release_json["commit"] = json!("f".repeat(40));
        let release_bytes = release_json.to_string().into_bytes();
        let bundle = std::fs::read(dir.path().join("bundle.tar.gz")).unwrap();
        let sums = format!(
            "{}  release.json\n{}  bundle.tar.gz\n",
            release::sha256_hex(&release_bytes),
            release::sha256_hex(&bundle)
        );
        std::fs::write(dir.path().join("release.json"), release_bytes).unwrap();
        std::fs::write(dir.path().join("SHA256SUMS"), sums).unwrap();
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "failed");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "release")
            .unwrap();
        assert!(step.detail.contains("commit"), "{}", step.detail);
        assert_eq!(fixture.token_opened(), 0);
    }

    #[test]
    fn the_gates_come_before_the_spool_is_opened() {
        let (mut fixture, _dir) = spool_fixture();
        // A spool that would be refused if it were looked at; the gate refuses first.
        fixture.req.spool = Some(crate::spool::SpoolConfig {
            dir: PathBuf::from("/nonexistent-spool"),
            owner: 0,
            ancestors_also_owned_by: Vec::new(),
        });
        fixture.api.set_ci(&[]);
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "refused");
        assert!(result.journal.steps.iter().all(|s| s.step != "source"));
        assert_eq!(fixture.token_opened(), 0);
    }

    #[test]
    fn expect_sums_is_still_honoured_for_a_spool() {
        let (mut fixture, dir) = spool_fixture();
        let other = dir.path().join("..").join("not-used");
        let _ = other;
        let path = fixture.root.path().join("other.sums");
        std::fs::write(&path, "x\n").unwrap();
        fixture.req.expect_sums = Some(path);
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "failed");
        assert_eq!(fixture.token_opened(), 0);
    }

    #[test]
    fn a_status_list_at_the_forges_cap_is_not_trusted() {
        // 1000 junk statuses push an old conflicting status off the list cidf returns; a list that long may be
        // cut short, so it refuses instead of looking clean.
        let junk = |n: usize| -> Vec<CommitStatus> {
            (0..n)
                .map(|i| CommitStatus {
                    state: StatusState::Success,
                    context: format!("junk-{i}"),
                    description: String::new(),
                    target_url: None,
                    created: "2026-12-17T00:00:00Z".into(),
                })
                .collect()
        };
        // For the CI gate.
        let fixture = guard_fixture();
        let mut all = fixture.api.ci.lock().unwrap().clone();
        all.extend(junk(guard::STATUS_LIST_CAP));
        *fixture.api.ci.lock().unwrap() = all;
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "refused");
        let step = result
            .journal
            .steps
            .iter()
            .find(|s| s.step == "guard")
            .unwrap();
        assert!(step.detail.contains("cut short"), "{}", step.detail);
        // For the release-sums binding.
        let fixture = release_source_fixture();
        let right = format!("sha256:{}", sums_digest(&fixture));
        let mut statuses = vec![sums_status(&right, StatusState::Success)];
        statuses.extend(junk(guard::STATUS_LIST_CAP - 1));
        // One CI status is added by the fixture, so the whole list reaches the cap.
        set_release_sums(&fixture, statuses);
        let result = fixture.run(&noop).unwrap();
        assert_eq!(result.journal.outcome, "refused");
        assert_eq!(fixture.token_opened(), 0);
        // Just under the cap is fine.
        let fixture = release_source_fixture();
        let right = format!("sha256:{}", sums_digest(&fixture));
        let mut statuses = vec![sums_status(&right, StatusState::Success)];
        statuses.extend(junk(guard::STATUS_LIST_CAP - 3));
        set_release_sums(&fixture, statuses);
        assert_eq!(fixture.run(&noop).unwrap().journal.outcome, "delivered");
    }

    #[test]
    fn a_status_list_the_client_says_is_cut_or_short_of_the_total_is_not_trusted() {
        // The client's own flag and the forge's total refuse even a short list, for both readers of statuses.
        for (truncated, total, what) in [
            (true, None, "cut short"),
            (false, Some(7u64), "has 7 statuses"),
        ] {
            let fixture = guard_fixture();
            *fixture.api.listing.lock().unwrap() = (truncated, total);
            let result = fixture.run(&noop).unwrap();
            assert_eq!(result.journal.outcome, "refused", "{what}");
            let step = result
                .journal
                .steps
                .iter()
                .find(|s| s.step == "guard")
                .unwrap();
            assert!(step.detail.contains(what), "{}", step.detail);
            assert_eq!(fixture.token_opened(), 0, "{what}");

            let fixture = release_source_fixture();
            *fixture.api.listing.lock().unwrap() = (truncated, total);
            let result = fixture.run(&noop).unwrap();
            assert_eq!(result.journal.outcome, "refused", "release-sums, {what}");
            assert_eq!(fixture.token_opened(), 0, "release-sums, {what}");
        }
        // A total that agrees with the rows read is fine.
        let fixture = release_source_fixture();
        let rows = cidf::Api::statuses(&*fixture.api, &RepoId::new("o", "r"), &"a".repeat(40))
            .unwrap()
            .len();
        *fixture.api.listing.lock().unwrap() = (false, Some(rows as u64));
        assert_eq!(fixture.run(&noop).unwrap().journal.outcome, "delivered");
    }
}
