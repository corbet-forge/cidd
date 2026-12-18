//! The guard that runs before the Cloudflare token is opened.
//!
//! Delivery is one job of the repository's pipeline. The job's secret is visible to every run a push starts in the
//! organisation, so the first thing `cidd` does is refuse a delivery that is not what a delivery must be:
//!
//! 1. the event is the expected one (a `push`; a `workflow_dispatch` for a rollback) and the ref is
//!    `refs/heads/main`;
//! 2. the commit is the forge's current `main` head or an ancestor of it (so a branch cannot pretend to be main);
//! 3. the forge reports the commit's signature as verified, and the key is one of the permit's
//!    `allowed_signers`.
//!
//! Step 3 needs the permit, which `cidd` reads from the private declarations repository between steps 2 and 3
//! (see [`read_permit`] and [`GitPermitSource`]): a shallow `git fetch` of that repository's `main` over SSH with
//! the read-only fetch key the job already has, never from the delivered repository.
//!
//! This stops a delivery from a branch. It does not protect the token from a workflow file edited on a branch,
//! which can read the secret itself: that residual risk is accepted.

use crate::permit::{permit_path, Permit};
use crate::{Error, Result};
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use base64::Engine;
use cidf::http::{Http, Method, Request};
use cidf::{Api, Forge, Kind, RepoId};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The branch a delivery must come from.
pub const MAIN_REF: &str = "refs/heads/main";
/// The branch name of [`MAIN_REF`].
pub const MAIN_BRANCH: &str = "main";

/// A branch as the forge reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchInfo {
    /// The commit the branch points at.
    pub head: String,
}

/// What the forge says about a commit's signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitSignature {
    /// The forge's own verdict: the signature is valid and the key belongs to a known account.
    pub verified: bool,
    /// The forge's reason (for the journal).
    pub reason: String,
    /// The fingerprint (`SHA256:...`) of the SSH key that signed, read from the signature itself; `None` for a
    /// signature that is not an SSH signature.
    pub fingerprint: Option<String>,
}

/// The forge facts `cidf` does not model yet: a branch's head and a commit's signature verdict.
///
/// TODO(cidf): move these two calls into `cidf::Api` as `branch` (head commit id and protection) and
/// `commit_signature` (the forge's verification verdict and the signature text), then delete [`ForgejoFacts`].
pub trait ForgeFacts {
    /// The branch `name`; `None` when it does not exist.
    fn branch(&self, repo: &RepoId, name: &str) -> Result<Option<BranchInfo>>;
    /// The signature of the commit `sha`.
    fn commit_signature(&self, repo: &RepoId, sha: &str) -> Result<CommitSignature>;
    /// The release with tag `tag`; `None` when there is none.
    fn release(&self, repo: &RepoId, tag: &str) -> Result<Option<ReleaseInfo>>;
}

/// What the forge says about a release itself (not its files).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    /// The login of the account that created the release (the job token's identity or a writer).
    pub author: String,
    /// A draft is not published.
    pub draft: bool,
    /// The release's assets with the time each was created (RFC 3339, as the forge writes it).
    pub assets: Vec<ReleaseAssetInfo>,
}

/// One asset of a release as the forge lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAssetInfo {
    pub name: String,
    pub created_at: String,
}

/// [`ForgeFacts`] over Forgejo's REST API.
pub struct ForgejoFacts {
    http: Arc<dyn Http>,
    api: String,
    token: String,
}

impl ForgejoFacts {
    pub fn new(forge: &Forge, http: Arc<dyn Http>, token: &str) -> Result<Self> {
        if !matches!(forge.kind, Kind::Forgejo | Kind::Gitea) {
            return Err(Error::Input(format!(
                "the delivery guard reads branch heads and signatures from Forgejo; {} is not supported yet",
                forge.kind.name()
            )));
        }
        Ok(Self {
            http,
            api: forge.api_base(),
            token: token.to_owned(),
        })
    }

    fn get(&self, path: &str) -> Result<cidf::http::Response> {
        let request = Request::new(Method::Get, format!("{}{path}", self.api))
            .header("Accept", "application/json")
            .header("Authorization", format!("Bearer {}", self.token));
        Ok(self.http.send(&request)?)
    }
}

fn repo_path(repo: &RepoId) -> String {
    format!(
        "{}/{}",
        cidf::url::encode(&repo.owner),
        cidf::url::encode(&repo.name)
    )
}

fn failure(answer: &cidf::http::Response) -> Error {
    match answer.status {
        401 => Error::Forge(cidf::Error::Unauthorized),
        403 => Error::Forge(cidf::Error::Forbidden(answer.excerpt())),
        status => Error::Forge(cidf::Error::Status {
            status,
            body: answer.excerpt(),
        }),
    }
}

impl ForgeFacts for ForgejoFacts {
    fn branch(&self, repo: &RepoId, name: &str) -> Result<Option<BranchInfo>> {
        let answer = self.get(&format!(
            "/repos/{}/branches/{}",
            repo_path(repo),
            cidf::url::encode(name)
        ))?;
        match answer.status {
            200 => {
                let body = answer.json()?;
                let head = body
                    .pointer("/commit/id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        Error::Forge(cidf::Error::Answer("branch without a commit id".into()))
                    })?
                    .to_ascii_lowercase();
                Ok(Some(BranchInfo { head }))
            }
            404 => Ok(None),
            _ => Err(failure(&answer)),
        }
    }

    fn release(&self, repo: &RepoId, tag: &str) -> Result<Option<ReleaseInfo>> {
        let answer = self.get(&format!(
            "/repos/{}/releases/tags/{}",
            repo_path(repo),
            cidf::url::encode(tag)
        ))?;
        match answer.status {
            200 => {
                let body = answer.json()?;
                let author = body
                    .pointer("/author/login")
                    .or_else(|| body.pointer("/author/username"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned();
                let draft = body.get("draft").and_then(Value::as_bool).unwrap_or(false);
                let assets = body
                    .get("assets")
                    .and_then(Value::as_array)
                    .map(|list| {
                        list.iter()
                            .filter_map(|asset| {
                                Some(ReleaseAssetInfo {
                                    name: asset.get("name")?.as_str()?.to_owned(),
                                    created_at: asset
                                        .get("created_at")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_owned(),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(Some(ReleaseInfo {
                    author,
                    draft,
                    assets,
                }))
            }
            404 => Ok(None),
            _ => Err(failure(&answer)),
        }
    }

    fn commit_signature(&self, repo: &RepoId, sha: &str) -> Result<CommitSignature> {
        let answer = self.get(&format!("/repos/{}/git/commits/{sha}", repo_path(repo)))?;
        if answer.status != 200 {
            return Err(failure(&answer));
        }
        let body = answer.json()?;
        let verification = body
            .pointer("/commit/verification")
            .or_else(|| body.get("verification"));
        let Some(verification) = verification else {
            return Ok(CommitSignature {
                verified: false,
                reason: "the forge reports no verification for the commit".into(),
                fingerprint: None,
            });
        };
        let verified = verification
            .get("verified")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let reason = verification
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let fingerprint = verification
            .get("signature")
            .and_then(Value::as_str)
            .and_then(ssh_signature_fingerprint);
        Ok(CommitSignature {
            verified,
            reason,
            fingerprint,
        })
    }
}

/// The fingerprint (`SHA256:...`, as `ssh-keygen -l` prints it) of the key inside an armored SSH signature
/// (`-----BEGIN SSH SIGNATURE-----`), or `None` when the text is not one.
pub fn ssh_signature_fingerprint(armored: &str) -> Option<String> {
    let mut lines = armored.lines().map(str::trim).filter(|l| !l.is_empty());
    if lines.next()? != "-----BEGIN SSH SIGNATURE-----" {
        return None;
    }
    let mut body = String::new();
    let mut ended = false;
    for line in lines {
        if line == "-----END SSH SIGNATURE-----" {
            ended = true;
            break;
        }
        body.push_str(line);
    }
    if !ended {
        return None;
    }
    let blob = STANDARD.decode(body).ok()?;
    let rest = blob.strip_prefix(b"SSHSIG")?;
    // u32 version, then the public key as an SSH string (u32 length and bytes).
    let rest = rest.get(4..)?;
    let length = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
    let key = rest.get(4..4usize.checked_add(length)?)?;
    if key.is_empty() {
        return None;
    }
    Some(format!(
        "SHA256:{}",
        STANDARD_NO_PAD.encode(Sha256::digest(key))
    ))
}

/// What the run needs to know to apply the guard.
#[derive(Debug, Clone)]
pub struct GuardRequest<'a> {
    pub repo: &'a RepoId,
    pub commit: &'a str,
    /// The event that started the job (`GITHUB_EVENT_NAME`); `None` in a delivery unit, which no job event
    /// starts. A given event is always checked.
    pub event: Option<&'a str>,
    /// The ref the job runs for (`GITHUB_REF`); `None` in a delivery unit. A given ref is always checked.
    pub git_ref: Option<&'a str>,
    /// The only event this run accepts: `push` for a delivery, `workflow_dispatch` for a rollback.
    pub expected_event: &'a str,
}

/// A refusal of the guard. It is final: the token is never opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal(pub String);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Section (a), first half: the event, the ref and the commit's place on `main`.
pub fn check_origin(
    request: &GuardRequest<'_>,
    api: &dyn Api,
    facts: &dyn ForgeFacts,
) -> Result<std::result::Result<(), Refusal>> {
    if let Some(event) = request.event {
        if event != request.expected_event {
            return Ok(Err(Refusal(format!(
                "the event is {event:?}, not {:?}",
                request.expected_event
            ))));
        }
    }
    if let Some(git_ref) = request.git_ref {
        if git_ref != MAIN_REF {
            return Ok(Err(Refusal(format!(
                "the ref is {git_ref:?}, not {MAIN_REF:?}"
            ))));
        }
    }
    let Some(main) = facts.branch(request.repo, MAIN_BRANCH)? else {
        return Ok(Err(Refusal("the forge has no main branch".into())));
    };
    if main.head == request.commit {
        return Ok(Ok(()));
    }
    match api.is_ancestor(request.repo, request.commit, &main.head) {
        Ok(true) => Ok(Ok(())),
        Ok(false) => Ok(Err(Refusal(format!(
            "commit {} is neither the head of main nor an ancestor of it",
            short(request.commit)
        )))),
        Err(cidf::Error::Status { status: 404, .. }) => Ok(Err(Refusal(format!(
            "commit {} is unknown to the forge",
            short(request.commit)
        )))),
        Err(e) => Err(Error::Forge(e)),
    }
}

/// Section (a), second half: the forge's verdict on the signature and the permit's allowed keys.
pub fn check_signature(
    request: &GuardRequest<'_>,
    facts: &dyn ForgeFacts,
    allowed_signers: &[String],
) -> Result<std::result::Result<(), Refusal>> {
    let signature = facts.commit_signature(request.repo, request.commit)?;
    if !signature.verified {
        let reason = if signature.reason.is_empty() {
            "no reason given".to_owned()
        } else {
            signature.reason
        };
        return Ok(Err(Refusal(format!(
            "the forge does not report the signature of commit {} as verified ({reason})",
            short(request.commit)
        ))));
    }
    let Some(fingerprint) = signature.fingerprint else {
        return Ok(Err(Refusal(format!(
            "commit {} is verified but not signed with an SSH key; only SSH signatures are accepted",
            short(request.commit)
        ))));
    };
    if !allowed_signers.contains(&fingerprint) {
        return Ok(Err(Refusal(format!(
            "commit {} is signed by {fingerprint}, which the permit does not allow",
            short(request.commit)
        ))));
    }
    Ok(Ok(()))
}

/// A file of the declarations repository at the head of its `main`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermitFile {
    /// The commit the file was read at.
    pub head: String,
    /// The file's bytes; `None` when `main` has no such file.
    pub bytes: Option<Vec<u8>>,
}

/// Where the permit comes from: the private declarations repository.
pub trait PermitSource {
    /// Read `path` at the head of `main`. The head commit is resolved once and the file read at that commit.
    fn read(&self, path: &str) -> Result<PermitFile>;
}

/// The most statuses `cidf` lists for a commit: 20 pages of 50, newest first. Kept as a fallback: a list this long is
/// refused even when the client did not say it was cut, in case a forge's answer hides that.
pub const STATUS_LIST_CAP: usize = 1000;

/// A list that may be cut short is not trusted: a conflict or a failure may sit in the part that is missing (a
/// writer can push an old status out of the list with junk statuses). The list is refused when the client says it
/// stopped with a next page left (`truncated`), when the forge's own total (`X-Total-Count`) is larger than the rows
/// read, and, as a fallback, when it reaches [`STATUS_LIST_CAP`].
fn status_list_is_complete(
    list: &cidf::StatusList,
    commit: &str,
) -> std::result::Result<(), Refusal> {
    if list.truncated {
        return Err(Refusal(format!(
            "commit {} has more statuses than the forge's list returned (the list is cut short); cidd cannot see every one",
            short(commit)
        )));
    }
    if let Some(total) = list.total {
        if total > list.items.len() as u64 {
            return Err(Refusal(format!(
                "commit {} has {total} statuses but the forge's list returned {}; cidd cannot see every one",
                short(commit),
                list.items.len()
            )));
        }
    }
    if list.items.len() >= STATUS_LIST_CAP {
        return Err(Refusal(format!(
            "commit {} has {} or more statuses; the forge's list may be cut short and cidd cannot see every one",
            short(commit),
            STATUS_LIST_CAP
        )));
    }
    Ok(())
}

/// The CI gate: every status context the permit requires must be `success` on the commit (the newest status of
/// each context decides). A missing, pending, failed or errored context refuses the delivery.
pub fn check_statuses(
    api: &dyn Api,
    repo: &RepoId,
    commit: &str,
    required: &[String],
) -> Result<std::result::Result<time::OffsetDateTime, Refusal>> {
    let listing = api.statuses_listing(repo, commit)?;
    if let Err(refusal) = status_list_is_complete(&listing, commit) {
        return Ok(Err(refusal));
    }
    let statuses = listing.items;
    let mut latest: Option<time::OffsetDateTime> = None;
    for context in required {
        // The newest status of the context decides. Do not rely on the forge's order or on the text of the
        // time: parse every `created` (RFC 3339, any offset) and take the latest instant; on equal instants the
        // forge's own order (newest first) decides. A time that cannot be read refuses the required status.
        let mut newest: Option<(time::OffsetDateTime, &cidf::model::CommitStatus)> = None;
        for status in statuses.iter().filter(|status| &status.context == context) {
            let Ok(created) = time::OffsetDateTime::parse(
                &status.created,
                &time::format_description::well_known::Rfc3339,
            ) else {
                return Ok(Err(Refusal(format!(
                    "a status {context:?} of commit {} has a creation time cidd cannot read ({:?})",
                    short(commit),
                    status.created
                ))));
            };
            if newest.is_none_or(|(best, _)| created > best) {
                newest = Some((created, status));
            }
        }
        match newest {
            Some((created, status)) if status.state == cidf::model::StatusState::Success => {
                latest = Some(latest.map_or(created, |best| best.max(created)));
            }
            Some((_, status)) => {
                return Ok(Err(Refusal(format!(
                    "the status {context:?} of commit {} is {}, not success",
                    short(commit),
                    status.state.as_str()
                ))))
            }
            None => {
                return Ok(Err(Refusal(format!(
                    "commit {} has no status {context:?}",
                    short(commit)
                ))))
            }
        }
    }
    // `required` is never empty (the permit insists), so there is a latest time; the epoch is a safe floor.
    Ok(Ok(latest.unwrap_or(time::OffsetDateTime::UNIX_EPOCH)))
}

/// The prefix of the commit status context under which the release job records the digest of the release's `SHA256SUMS`;
/// the release's own tag follows the slash.
pub const RELEASE_SUMS_PREFIX: &str = "release-sums/";

/// The context of the release `tag`: `release-sums/<tag>` (for a delivery, `release-sums/delivery-<program>-<commit>`). One
/// commit can hold several releases; each is bound under its own context, and `cidd` reads only the one of the tag it
/// delivers.
pub fn release_sums_context(tag: &str) -> String {
    format!("{RELEASE_SUMS_PREFIX}{tag}")
}

/// The description of a `release-sums` status: `sha256:` and the lower-case hex SHA-256 of the `SHA256SUMS` bytes.
pub fn release_sums_description(digest: &str) -> String {
    format!("sha256:{digest}")
}

/// The tamper-evident binding of a release to the run that was green: the release job wrote a status
/// `release-sums/<tag>` on the delivered commit whose description is the digest of the `SHA256SUMS` it published.
/// Every status of the context of this release's `tag` on the commit must carry the same digest and it must equal the digest of the
/// `SHA256SUMS` cidd fetched, and at least one must be `success`. A statuses cannot be deleted on the forge, so a
/// later replacement of the release can only add a conflicting status: tamper-evident, not tamper-proof (the same
/// job token can write both).
pub fn check_release_sums(
    api: &dyn Api,
    repo: &RepoId,
    commit: &str,
    tag: &str,
    digest: &str,
) -> Result<std::result::Result<(), Refusal>> {
    let wanted = release_sums_description(digest);
    let context = release_sums_context(tag);
    let listing = api.statuses_listing(repo, commit)?;
    if let Err(refusal) = status_list_is_complete(&listing, commit) {
        return Ok(Err(refusal));
    }
    let statuses = listing.items;
    let mut any_success = false;
    let mut seen = 0usize;
    for status in statuses.iter().filter(|s| s.context == context) {
        seen += 1;
        if status.description.trim() != wanted {
            return Ok(Err(Refusal(format!(
                "a status {context:?} of commit {} says {:?}, not the digest of the release's SHA256SUMS ({wanted})",
                short(commit),
                status.description
            ))));
        }
        if status.state == cidf::model::StatusState::Success {
            any_success = true;
        }
    }
    if seen == 0 {
        return Ok(Err(Refusal(format!(
            "commit {} has no status {context:?}: the release job did not record its SHA256SUMS",
            short(commit)
        ))));
    }
    if !any_success {
        return Ok(Err(Refusal(format!(
            "no status {context:?} of commit {} is success",
            short(commit)
        ))));
    }
    Ok(Ok(()))
}

/// No asset of the release may be newer than the newest required success status: a file uploaded after the CI
/// went green is not what the run produced.
pub fn check_assets_not_newer(
    info: &ReleaseInfo,
    names: &[&str],
    green_at: time::OffsetDateTime,
) -> std::result::Result<(), Refusal> {
    for name in names {
        let Some(asset) = info.assets.iter().find(|asset| asset.name == *name) else {
            return Err(Refusal(format!("the release lists no asset {name}")));
        };
        let Ok(created) = time::OffsetDateTime::parse(
            &asset.created_at,
            &time::format_description::well_known::Rfc3339,
        ) else {
            return Err(Refusal(format!(
                "the asset {name} has a creation time cidd cannot read ({:?})",
                asset.created_at
            )));
        };
        if created > green_at {
            return Err(Refusal(format!(
                "the asset {name} was created at {}, after the newest required status turned success ({green_at})",
                asset.created_at
            )));
        }
    }
    Ok(())
}

/// Section (b): the permit of `repo`, read from `delivery/<name>.toml` at the head of the declarations repository's
/// `main`. Returns the permit and the commit it was read at.
pub fn read_permit(source: &dyn PermitSource, repo: &RepoId) -> Result<(Permit, String)> {
    let path = permit_path(repo);
    let file = source.read(&path)?;
    let Some(bytes) = file.bytes else {
        return Err(Error::Permit(format!(
            "no {path} in the declarations repository at main ({})",
            short(&file.head)
        )));
    };
    Ok((Permit::parse(&bytes, repo)?, file.head))
}

/// The largest permit file `cidd` reads.
const PERMIT_FILE_LIMIT: usize = 1024 * 1024;
/// The longest a `git` call of [`GitPermitSource`] may take.
const GIT_TIMEOUT: Duration = Duration::from_secs(60);

/// [`PermitSource`] over `git` and SSH: a shallow fetch of `main` into a scratch repository, then the file is read
/// from the fetched commit (nothing is checked out, so no hook, filter or submodule runs).
///
/// The SSH command comes from `GIT_SSH_COMMAND`, which `ccid`'s job runtime sets from the job's read-only
/// fetch key with `StrictHostKeyChecking=yes` and a pinned `known_hosts`. `git` runs with a cleared environment
/// (no Cloudflare or forge token reaches it), no system or user configuration, no prompt, and only the SSH
/// transport.
pub struct GitPermitSource {
    url: String,
    ssh_command: String,
    protocol: &'static str,
}

impl GitPermitSource {
    /// `url` must be an `ssh://` URL; `ssh_command` is the job's `GIT_SSH_COMMAND` and must not be empty.
    pub fn new(url: &str, ssh_command: &str) -> Result<Self> {
        let valid = url.strip_prefix("ssh://").is_some_and(|rest| {
            let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
            !authority.is_empty()
                && !authority.starts_with('-')
                && !path.is_empty()
                && !url.chars().any(|c| c.is_whitespace() || c.is_control())
        });
        if !valid {
            return Err(Error::Input(format!(
                "the declarations repository {url:?} must be an ssh:// URL"
            )));
        }
        if ssh_command.trim().is_empty() {
            return Err(Error::Input(
                "GIT_SSH_COMMAND is empty: the job must provide the read-only fetch key".into(),
            ));
        }
        Ok(Self {
            url: url.to_owned(),
            ssh_command: ssh_command.to_owned(),
            protocol: "ssh",
        })
    }

    fn git(&self, dir: &Path, args: &[&str]) -> Command {
        let mut command = Command::new("git");
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", dir)
            .env("GIT_SSH_COMMAND", &self.ssh_command)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("LC_ALL", "C")
            .current_dir(dir)
            .args(["-c", "protocol.allow=never"])
            .args(["-c", &format!("protocol.{}.allow=always", self.protocol)])
            .args(args);
        command
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Result<(ExitStatus, Vec<u8>, String)> {
        let mut child = self
            .git(dir, args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error::Permit(format!("cannot run git: {e}")))?;
        let read = |pipe: Option<Box<dyn Read + Send>>| {
            std::thread::spawn(move || {
                let mut bytes = Vec::new();
                if let Some(pipe) = pipe {
                    let _ = pipe
                        .take(PERMIT_FILE_LIMIT as u64 + 1)
                        .read_to_end(&mut bytes);
                }
                bytes
            })
        };
        let out = read(
            child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
        );
        let err = read(
            child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
        );
        let start = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if start.elapsed() < GIT_TIMEOUT => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Error::Permit(format!(
                        "git {} timed out after {} s",
                        args.first().copied().unwrap_or(""),
                        GIT_TIMEOUT.as_secs()
                    )));
                }
                Err(e) => return Err(Error::Permit(format!("cannot wait for git: {e}"))),
            }
        };
        let stdout = out.join().unwrap_or_default();
        let stderr = String::from_utf8_lossy(&err.join().unwrap_or_default())
            .trim()
            .chars()
            .take(300)
            .collect();
        Ok((status, stdout, stderr))
    }
}

impl PermitSource for GitPermitSource {
    fn read(&self, path: &str) -> Result<PermitFile> {
        let scratch = tempfile::tempdir()?;
        let dir = scratch.path();
        let fail = |what: &str, detail: String| {
            Error::Permit(format!(
                "cannot read the permit: git {what} failed: {detail}"
            ))
        };
        let (status, _, stderr) = self.run(dir, &["init", "-q", "--template="])?;
        if !status.success() {
            return Err(fail("init", stderr));
        }
        let (status, _, stderr) = self.run(
            dir,
            &[
                "fetch",
                "-q",
                "--depth=1",
                "--no-tags",
                "--no-recurse-submodules",
                &self.url,
                "refs/heads/main",
            ],
        )?;
        if !status.success() {
            return Err(fail("fetch of main", stderr));
        }
        let (status, stdout, stderr) =
            self.run(dir, &["rev-parse", "--verify", "FETCH_HEAD^{commit}"])?;
        if !status.success() {
            return Err(fail("rev-parse", stderr));
        }
        let head = String::from_utf8_lossy(&stdout).trim().to_ascii_lowercase();
        if head.len() != 40 || !head.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(fail("rev-parse", "no commit id".into()));
        }
        let (status, stdout, stderr) = self.run(dir, &["ls-tree", "-z", &head, "--", path])?;
        if !status.success() {
            return Err(fail("ls-tree", stderr));
        }
        // "<mode> blob <id>\t<path>\0": only a regular file counts (not a symlink, a tree or a submodule).
        let entry = String::from_utf8_lossy(&stdout).into_owned();
        if entry.is_empty() {
            return Ok(PermitFile { head, bytes: None });
        }
        if !(entry.starts_with("100644 blob ") || entry.starts_with("100755 blob ")) {
            return Err(Error::Permit(format!(
                "{path} in the declarations repository is not a regular file"
            )));
        }
        let (status, stdout, stderr) =
            self.run(dir, &["cat-file", "blob", &format!("{head}:{path}")])?;
        if !status.success() {
            return Err(fail("cat-file", stderr));
        }
        if stdout.len() > PERMIT_FILE_LIMIT {
            return Err(Error::Permit(format!(
                "{path} is larger than {PERMIT_FILE_LIMIT} bytes"
            )));
        }
        Ok(PermitFile {
            head,
            bytes: Some(stdout),
        })
    }
}

fn short(commit: &str) -> String {
    commit.chars().take(12).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The status context and description are one contract between the tool that writes them (`cidr::release::binding`) and this
    /// one that reads them: the two sets of functions must give the same text for the same tag and digest, or no release is
    /// ever found bound. Both literal forms are pinned too, so a change of either side fails here and not at a delivery.
    #[test]
    fn the_release_sums_status_is_the_one_cidr_writes() {
        use cidr::release::binding;
        assert_eq!(RELEASE_SUMS_PREFIX, binding::CONTEXT_PREFIX);
        let digest = "0123456789abcdef".repeat(4);
        for tag in [
            "cli-v0.1.1",
            "v1.2.3-rc.1+build",
            "delivery-ui-0123456789abcdef0123456789abcdef01234567",
        ] {
            assert_eq!(
                binding::context(tag).unwrap(),
                release_sums_context(tag),
                "{tag}"
            );
        }
        assert_eq!(
            release_sums_context("cli-v0.1.1"),
            "release-sums/cli-v0.1.1"
        );
        assert_eq!(
            binding::description(&digest),
            release_sums_description(&digest)
        );
        assert_eq!(release_sums_description("ab"), "sha256:ab");
    }

    /// An SSH signature armor around a made-up key blob.
    fn armor(key: &[u8]) -> String {
        let mut blob = b"SSHSIG".to_vec();
        blob.extend_from_slice(&1u32.to_be_bytes());
        blob.extend_from_slice(&(key.len() as u32).to_be_bytes());
        blob.extend_from_slice(key);
        blob.extend_from_slice(b"tail that is not read");
        let body = STANDARD.encode(blob);
        let mut text = String::from("-----BEGIN SSH SIGNATURE-----\n");
        for chunk in body.as_bytes().chunks(70) {
            text.push_str(std::str::from_utf8(chunk).unwrap());
            text.push('\n');
        }
        text.push_str("-----END SSH SIGNATURE-----\n");
        text
    }

    #[test]
    fn fingerprint_is_the_sha256_of_the_key_blob() {
        let key = b"a public key blob";
        let expected = format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(key)));
        assert_eq!(ssh_signature_fingerprint(&armor(key)), Some(expected));
        assert!(crate::permit::is_fingerprint(
            &ssh_signature_fingerprint(&armor(key)).unwrap()
        ));
    }

    #[test]
    fn anything_that_is_not_an_ssh_signature_has_no_fingerprint() {
        assert_eq!(ssh_signature_fingerprint(""), None);
        assert_eq!(
            ssh_signature_fingerprint(
                "-----BEGIN PGP SIGNATURE-----\nabc\n-----END PGP SIGNATURE-----\n"
            ),
            None
        );
        // No end line.
        assert_eq!(
            ssh_signature_fingerprint("-----BEGIN SSH SIGNATURE-----\nU1NIU0lH\n"),
            None
        );
        // Wrong magic.
        let body = STANDARD.encode(b"NOTSIG\0\0\0\x01\0\0\0\x01k");
        assert_eq!(
            ssh_signature_fingerprint(&format!(
                "-----BEGIN SSH SIGNATURE-----\n{body}\n-----END SSH SIGNATURE-----\n"
            )),
            None
        );
        // A key length that runs past the end.
        let mut blob = b"SSHSIG".to_vec();
        blob.extend_from_slice(&1u32.to_be_bytes());
        blob.extend_from_slice(&1000u32.to_be_bytes());
        blob.extend_from_slice(b"short");
        let body = STANDARD.encode(blob);
        assert_eq!(
            ssh_signature_fingerprint(&format!(
                "-----BEGIN SSH SIGNATURE-----\n{body}\n-----END SSH SIGNATURE-----\n"
            )),
            None
        );
    }

    use cidf::http::Response;
    use std::sync::Mutex;

    struct Canned {
        status: u16,
        body: String,
        seen: Mutex<Vec<Request>>,
    }

    impl Http for Canned {
        fn send(&self, request: &Request) -> cidf::Result<Response> {
            self.seen.lock().unwrap().push(request.clone());
            Ok(Response {
                status: self.status,
                headers: Vec::new(),
                body: self.body.clone().into_bytes(),
                url: request.url.clone(),
            })
        }
    }

    fn facts(status: u16, body: &str) -> (ForgejoFacts, Arc<Canned>) {
        let http = Arc::new(Canned {
            status,
            body: body.to_owned(),
            seen: Mutex::new(Vec::new()),
        });
        let forge = Forge::new(Kind::Forgejo, "https://forge.example").unwrap();
        (
            ForgejoFacts::new(&forge, http.clone(), "job-token").unwrap(),
            http,
        )
    }

    fn repo() -> RepoId {
        RepoId::new("owner", "repo")
    }

    #[test]
    fn the_branch_head_and_protection_are_read_from_the_branches_endpoint() {
        let (facts, http) = facts(
            200,
            r#"{"name":"main","protected":true,"commit":{"id":"ABCDEF0123456789abcdef0123456789abcdef01"}}"#,
        );
        let branch = facts.branch(&repo(), "main").unwrap().unwrap();
        assert_eq!(branch.head, "abcdef0123456789abcdef0123456789abcdef01");
        let seen = http.seen.lock().unwrap();
        assert_eq!(
            seen[0].url,
            "https://forge.example/api/v1/repos/owner/repo/branches/main"
        );
        let auth = seen[0]
            .headers
            .iter()
            .find(|(k, _)| k == "Authorization")
            .unwrap();
        assert_eq!(auth.1, "Bearer job-token");
    }

    #[test]
    fn a_missing_branch_is_none_and_other_answers_are_errors() {
        let (missing, _) = facts(404, "{}");
        assert_eq!(missing.branch(&repo(), "main").unwrap(), None);
        let (broken, _) = facts_with_error(500);
        assert!(broken.branch(&repo(), "main").is_err());
        let (unauthorized, _) = facts_with_error(401);
        assert!(matches!(
            unauthorized.branch(&repo(), "main"),
            Err(Error::Forge(cidf::Error::Unauthorized))
        ));
        let (no_id, _) = facts(200, r#"{"commit":{}}"#);
        assert!(no_id.branch(&repo(), "main").is_err());
    }

    fn facts_with_error(status: u16) -> (ForgejoFacts, Arc<Canned>) {
        facts(status, r#"{"message":"no"}"#)
    }

    #[test]
    fn the_signature_verdict_and_the_ssh_key_come_from_the_commit() {
        let key = b"a public key blob";
        let body = serde_json::json!({
            "sha": COMMIT_FOR_TESTS,
            "commit": {"verification": {
                "verified": true,
                "reason": "gpg.signature.good",
                "signature": armor(key),
            }}
        })
        .to_string();
        let (facts, http) = facts(200, &body);
        let signature = facts.commit_signature(&repo(), COMMIT_FOR_TESTS).unwrap();
        assert!(signature.verified);
        assert_eq!(signature.reason, "gpg.signature.good");
        assert_eq!(
            signature.fingerprint,
            Some(format!(
                "SHA256:{}",
                STANDARD_NO_PAD.encode(Sha256::digest(key))
            ))
        );
        assert_eq!(
            http.seen.lock().unwrap()[0].url,
            format!("https://forge.example/api/v1/repos/owner/repo/git/commits/{COMMIT_FOR_TESTS}")
        );
    }

    const COMMIT_FOR_TESTS: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn an_unverified_unsigned_or_gpg_signed_commit_has_no_trusted_key() {
        let unverified = r#"{"commit":{"verification":{"verified":false,"reason":"gpg.error.not_signed_commit","signature":""}}}"#;
        let (facts_a, _) = facts(200, unverified);
        let a = facts_a.commit_signature(&repo(), COMMIT_FOR_TESTS).unwrap();
        assert!(!a.verified);
        assert_eq!(a.fingerprint, None);

        let gpg = r#"{"commit":{"verification":{"verified":true,"reason":"gpg.signature.good","signature":"-----BEGIN PGP SIGNATURE-----\nabc\n-----END PGP SIGNATURE-----"}}}"#;
        let (facts_b, _) = facts(200, gpg);
        let b = facts_b.commit_signature(&repo(), COMMIT_FOR_TESTS).unwrap();
        assert!(b.verified);
        assert_eq!(b.fingerprint, None);

        let (facts_c, _) = facts(200, r#"{"commit":{}}"#);
        let c = facts_c.commit_signature(&repo(), COMMIT_FOR_TESTS).unwrap();
        assert!(!c.verified);

        let (facts_d, _) = facts(404, "{}");
        assert!(facts_d.commit_signature(&repo(), COMMIT_FOR_TESTS).is_err());
    }

    #[test]
    fn only_forgejo_answers_the_guard() {
        let forge = Forge::new(Kind::Github, "https://github.example").unwrap();
        let http: Arc<dyn Http> = Arc::new(Canned {
            status: 200,
            body: String::new(),
            seen: Mutex::new(Vec::new()),
        });
        let err = ForgejoFacts::new(&forge, http, "t")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("Forgejo"), "{err}");
    }

    // ---- the permit over git and SSH, against a local repository behind a stand-in `ssh` ----

    use std::os::unix::fs::PermissionsExt;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.test",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    struct Declarations {
        root: tempfile::TempDir,
        ssh: String,
        dump: std::path::PathBuf,
        url: String,
    }

    /// A bare declarations repository whose `main` holds `files`, and a stand-in for `ssh` that records its
    /// environment and runs the command git asks for locally.
    fn declarations(files: &[(&str, &str)]) -> Declarations {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        for (path, text) in files {
            let target = work.join(path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(target, text).unwrap();
        }
        git(&work, &["add", "-A"]);
        git(
            &work,
            &["commit", "-q", "-m", "declarations", "--allow-empty"],
        );
        let bare = root.path().join("decl.git");
        git(
            root.path(),
            &[
                "clone",
                "-q",
                "--bare",
                work.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );
        let dump = root.path().join("ssh-env");
        let ssh = root.path().join("fake-ssh");
        std::fs::write(
            &ssh,
            format!(
                "#!/bin/sh\nenv > {}\nfor last; do :; done\nexec sh -c \"$last\"\n",
                dump.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        Declarations {
            url: format!("ssh://git@declarations.test{}", bare.display()),
            ssh: ssh.display().to_string(),
            dump,
            root,
        }
    }

    #[test]
    fn the_permit_is_read_from_the_fetched_main_at_its_head_commit() {
        let d = declarations(&[("delivery/repo.toml", "schema = 1\n"), ("README", "x")]);
        std::env::set_var("CIDD_TEST_SECRET_TOKEN", "must-not-reach-git");
        let source = GitPermitSource::new(&d.url, &d.ssh).unwrap();
        let file = source.read("delivery/repo.toml").unwrap();
        assert_eq!(file.bytes.as_deref(), Some(b"schema = 1\n".as_slice()));
        let head = git(&d.root.path().join("work"), &["rev-parse", "HEAD"]);
        assert_eq!(file.head, head);
        // git ran with a cleared environment: the job's tokens never reach it or the ssh command.
        let seen = std::fs::read_to_string(&d.dump).unwrap();
        assert!(
            !seen.contains("CIDD_TEST_SECRET_TOKEN") && !seen.contains("must-not-reach-git"),
            "{seen}"
        );
        assert!(!seen.contains("CIDD_"), "{seen}");
    }

    #[test]
    fn a_file_main_does_not_have_is_none_and_a_directory_or_missing_branch_is_refused() {
        let d = declarations(&[("delivery/repo.toml", "schema = 1\n")]);
        let source = GitPermitSource::new(&d.url, &d.ssh).unwrap();
        assert_eq!(source.read("delivery/other.toml").unwrap().bytes, None);
        let err = source.read("delivery").unwrap_err().to_string();
        assert!(err.contains("not a regular file"), "{err}");
        // main is the only branch read: a repository whose branch is called differently has none.
        let work = d.root.path().join("work");
        git(&work, &["branch", "-m", "trunk"]);
        let bare = d.root.path().join("decl.git");
        git(
            &work,
            &["push", "-q", "--force", bare.to_str().unwrap(), "trunk"],
        );
        git(&bare, &["update-ref", "-d", "refs/heads/main"]);
        let err = source.read("delivery/repo.toml").unwrap_err().to_string();
        assert!(err.contains("fetch of main"), "{err}");
    }

    #[test]
    fn a_symlink_in_place_of_the_permit_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir_all(work.join("delivery")).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        std::os::unix::fs::symlink("/etc/passwd", work.join("delivery/repo.toml")).unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "link"]);
        let bare = root.path().join("decl.git");
        git(
            root.path(),
            &[
                "clone",
                "-q",
                "--bare",
                work.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );
        let ssh = root.path().join("fake-ssh");
        std::fs::write(
            &ssh,
            "#!/bin/sh\nfor last; do :; done\nexec sh -c \"$last\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let source = GitPermitSource::new(
            &format!("ssh://git@declarations.test{}", bare.display()),
            &ssh.display().to_string(),
        )
        .unwrap();
        let err = source.read("delivery/repo.toml").unwrap_err().to_string();
        assert!(err.contains("not a regular file"), "{err}");
    }

    #[test]
    fn only_the_ssh_transport_is_allowed_and_a_failing_ssh_is_an_error() {
        let d = declarations(&[("delivery/repo.toml", "schema = 1\n")]);
        // A file:// URL is refused at construction, and git itself would refuse it too.
        assert!(GitPermitSource::new("file:///tmp/x", &d.ssh).is_err());
        let mut source = GitPermitSource::new(&d.url, "false").unwrap();
        let err = source.read("delivery/repo.toml").unwrap_err().to_string();
        assert!(err.contains("fetch of main"), "{err}");
        // With the ssh protocol not allowed in git's own configuration the same URL is refused.
        source.ssh_command = d.ssh.clone();
        source.protocol = "never";
        let err = source.read("delivery/repo.toml").unwrap_err().to_string();
        assert!(err.contains("fetch of main"), "{err}");
    }

    #[test]
    fn the_permit_url_and_ssh_command_are_validated() {
        for url in [
            "owner/decl",
            "https://forge.test/o/d.git",
            "git@forge.test:o/d.git",
            "ssh://-oX=1/d",
            "ssh://host",
            "ssh://host/a b",
        ] {
            assert!(GitPermitSource::new(url, "ssh").is_err(), "{url}");
        }
        assert!(GitPermitSource::new("ssh://git@forge.test:2222/o/d.git", "ssh -i k").is_ok());
        assert!(GitPermitSource::new("ssh://git@forge.test/o/d.git", "  ").is_err());
    }

    struct Fixed(PermitFile);
    impl PermitSource for Fixed {
        fn read(&self, _path: &str) -> Result<PermitFile> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn read_permit_parses_the_file_for_the_repository_and_names_a_missing_one() {
        let text = "schema = 1\nrepository = \"owner/repo\"\nallowed_signers = [\"SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\"]\nrequired_statuses = [\"ci\"]\n";
        let head = "d".repeat(40);
        let ok = Fixed(PermitFile {
            head: head.clone(),
            bytes: Some(text.as_bytes().to_vec()),
        });
        let (permit, read_at) = read_permit(&ok, &repo()).unwrap();
        assert_eq!(read_at, head);
        assert!(permit.targets.is_empty());
        let missing = Fixed(PermitFile { head, bytes: None });
        let err = read_permit(&missing, &repo()).unwrap_err().to_string();
        assert!(err.contains("delivery/repo.toml"), "{err}");
    }

    #[test]
    fn a_release_is_read_by_tag_with_its_author_and_draft_flag() {
        let (facts, http) = facts(
            200,
            r#"{"tag_name":"delivery-site-abc","draft":false,"author":{"login":"actions-bot"},"assets":[{"name":"bundle.tar.gz","created_at":"2026-12-17T10:00:00Z"},{"name":"release.json"}]}"#,
        );
        let info = facts
            .release(&repo(), "delivery-site-abc")
            .unwrap()
            .unwrap();
        assert_eq!(
            info,
            ReleaseInfo {
                author: "actions-bot".into(),
                draft: false,
                assets: vec![
                    ReleaseAssetInfo {
                        name: "bundle.tar.gz".into(),
                        created_at: "2026-12-17T10:00:00Z".into()
                    },
                    ReleaseAssetInfo {
                        name: "release.json".into(),
                        created_at: String::new()
                    },
                ],
            }
        );
        assert_eq!(
            http.seen.lock().unwrap()[0].url,
            "https://forge.example/api/v1/repos/owner/repo/releases/tags/delivery-site-abc"
        );
        let (draft, _) = facts_with_body(200, r#"{"draft":true}"#);
        let info = draft.release(&repo(), "t").unwrap().unwrap();
        assert!(info.draft);
        assert_eq!(info.author, "unknown");
        let (missing, _) = facts_with_body(404, "{}");
        assert_eq!(missing.release(&repo(), "t").unwrap(), None);
        let (broken, _) = facts_with_body(500, "{}");
        assert!(broken.release(&repo(), "t").is_err());
    }

    fn facts_with_body(status: u16, body: &str) -> (ForgejoFacts, Arc<Canned>) {
        facts(status, body)
    }
}
