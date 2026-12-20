//! Probe Cloudflare's Workers API with a scratch Worker that is always deleted.
//!
//! The probe settles three facts that decide whether delivery works: whether a deployment can give a
//! version 0% (and if not, the smallest share accepted), where Cloudflare reports version annotations,
//! and what the assets upload session asks for. It creates only a `cidd-probe-*` Worker after proving
//! that the name is unused, never routes it, disables workers.dev and preview URLs, and deletes it in
//! every path that created it.

use crate::journal::now;
use crate::permit::{is_account, is_worker_name};
use crate::secret::Secret;
use crate::upload::{next_boundary, Binding, Multipart, VersionUpload};
use cidf::http::{Http, Method, Request, Response};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod compatibility_date;
use compatibility_date::COMPATIBILITY_DATE;

const BASE: &str = "https://api.cloudflare.com/client/v4";
const PROBE_PREFIX: &str = "cidd-probe-";
const MODULE_V0: &str = "export default { fetch() { return new Response(\"probe v0\"); } };";
const MODULE_V1: &str = "export default { fetch() { return new Response(\"probe v1\"); } };";
const MODULE_V2: &str = "export default { fetch() { return new Response(\"probe v2\"); } };";
const ASSETS_HTML: &str = "<!doctype html><title>cidd probe</title><p>probe</p>";
const ASSETS_RELEASE: &str = "cidd probe assets\n";
/// Delays before the three retries of DELETE and of the verifying GET.
const DELETE_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(6),
];

/// One recorded probe step. `detail` never contains the credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeStep {
    pub step: String,
    pub ok: bool,
    pub detail: String,
}

/// The facts the probe gathers. Every field is present even when an earlier step failed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeFacts {
    pub zero_percent: Value,
    pub annotations_paths: Vec<String>,
    pub version_commit_found: bool,
    pub assets_session: Value,
    /// Subdomain state reported by the GET before the disabling POST (the default after create).
    pub workers_dev_after_create: Value,
    /// Subdomain state reported by the GET after the disabling POST.
    pub workers_dev_after_disable: Value,
    /// For `deploy_v1` and `stage_zero`: the POST answer, the next GET's newest entry, and
    /// whether they have the same id, versions as a set, and `created_on` string.
    pub deployments_representations: Value,
    /// Cloudflare's error code for a GET of a missing script, at preflight and after delete.
    pub missing_script_error_codes: Value,
    pub percentages: String,
}

/// The result of one probe run, serialized as the single JSON line on stdout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeReport {
    pub probe: String,
    pub account: String,
    pub at: String,
    pub facts: ProbeFacts,
    pub steps: Vec<ProbeStep>,
    pub deleted: bool,
    #[serde(skip)]
    pub fatal: bool,
    #[serde(skip)]
    pub delete_failed: bool,
}

impl ProbeReport {
    fn new(account: &str, name: &str) -> Self {
        Self {
            probe: name.to_owned(),
            account: account.to_owned(),
            at: now(),
            facts: ProbeFacts {
                zero_percent: Value::Null,
                annotations_paths: Vec::new(),
                version_commit_found: false,
                assets_session: Value::Null,
                workers_dev_after_create: Value::Null,
                workers_dev_after_disable: Value::Null,
                deployments_representations: json!({
                    "deploy_v1": {"post": null, "get": null, "same_representation": false},
                    "stage_zero": {"post": null, "get": null, "same_representation": false},
                }),
                missing_script_error_codes: json!({"preflight": null, "delete_verify": null}),
                percentages: String::new(),
            },
            steps: Vec::new(),
            deleted: false,
            fatal: false,
            delete_failed: false,
        }
    }

    /// 0 when the Worker was deleted after a complete run (negative facts are still facts),
    /// 2 when a step failed or the Worker could not be created, 3 when deletion failed.
    pub fn exit_code(&self) -> u8 {
        if self.delete_failed {
            3
        } else if self.deleted && !self.fatal {
            0
        } else {
            2
        }
    }

    /// Pair with `Delete it by hand` on stderr when deletion failed.
    pub fn delete_failure_message(&self) -> String {
        format!(
            "!!!!!!!!!! WARNING: DELETE FAILED: scratch Worker {:?} was NOT deleted; delete it by hand: \
             DELETE {BASE}/accounts/{}/workers/scripts/{}",
            self.probe,
            cidf::url::encode_path(&self.account),
            cidf::url::encode_path(&self.probe)
        )
    }

    /// Human-readable lines to print to stderr, one per step.
    pub fn human_lines(&self) -> Vec<String> {
        self.steps
            .iter()
            .map(|step| {
                format!(
                    "{} {}: {}",
                    if step.ok { "ok" } else { "FAILED" },
                    step.step,
                    step.detail
                )
            })
            .collect()
    }
}

/// Generate the default scratch Worker name: `cidd-probe-` and 8 random lowercase hex characters.
pub fn default_name() -> String {
    let mut bytes = [0u8; 4];
    if let Ok(mut file) = fs::File::open("/dev/urandom") {
        if file.read_exact(&mut bytes).is_ok() {
            return format!("{PROBE_PREFIX}{}", hex::encode(bytes));
        }
    }
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let mixed = nanos ^ ((std::process::id() as u64) << 32);
    format!("{PROBE_PREFIX}{:08x}", mixed as u32)
}

/// Whether `name` is a valid Worker name reserved for the probe.
pub fn is_probe_name(name: &str) -> bool {
    name.starts_with(PROBE_PREFIX) && is_worker_name(name)
}

/// The JSON paths whose string value equals `needle`, for example
/// `result.metadata.annotations["workers/message"]` or `result.items[0].name`.
pub fn json_paths_of(value: &Value, needle: &str) -> Vec<String> {
    let mut paths = Vec::new();
    collect_json_paths(value, "", needle, &mut paths);
    paths
}

fn collect_json_paths(value: &Value, path: &str, needle: &str, paths: &mut Vec<String>) {
    match value {
        Value::String(text) if text == needle => {
            paths.push(if path.is_empty() {
                "$".to_owned()
            } else {
                path.to_owned()
            });
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                let child = format!("{path}[{index}]");
                collect_json_paths(item, &child, needle, paths);
            }
        }
        Value::Object(object) => {
            for (key, item) in object {
                let child = join_json_path(path, key);
                collect_json_paths(item, &child, needle, paths);
            }
        }
        _ => {}
    }
}

fn join_json_path(parent: &str, key: &str) -> String {
    let simple = !key.is_empty()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if simple {
        if parent.is_empty() {
            key.to_owned()
        } else {
            format!("{parent}.{key}")
        }
    } else {
        let quoted = serde_json::to_string(key).unwrap_or_else(|_| format!("{key:?}"));
        format!("{parent}[{quoted}]")
    }
}

/// Probe Cloudflare with `token` against `account`, touching only the scratch Worker `name`.
/// Deletion runs after every failure path once the Worker was created or creation was attempted.
pub fn probe(
    http: &dyn Http,
    token: &Secret,
    account: &str,
    name: &str,
    interrupted: &AtomicBool,
) -> ProbeReport {
    probe_with_wait(http, token, account, name, interrupted, &mut |delay| {
        std::thread::sleep(delay)
    })
}

/// Like [`probe`], with the delay between delete and verification retries supplied by `wait`.
pub fn probe_with_wait(
    http: &dyn Http,
    token: &Secret,
    account: &str,
    name: &str,
    interrupted: &AtomicBool,
    wait: &mut dyn FnMut(Duration),
) -> ProbeReport {
    let mut runner = Runner {
        http,
        token,
        account,
        name,
        interrupted,
        wait,
        report: ProbeReport::new(account, name),
        must_delete: false,
        fatal: false,
        stopped: false,
        v1: None,
        v2: None,
    };
    if !is_account(account) {
        runner.record(
            "validate",
            false,
            format!("account {account:?} must be 32 hex characters"),
        );
        runner.fatal = true;
        runner.stopped = true;
    } else if !is_probe_name(name) {
        runner.record(
            "validate",
            false,
            format!("probe Worker name {name:?} must start with {PROBE_PREFIX:?} and match ^[a-z][a-z0-9-]{{0,62}}$"),
        );
        runner.fatal = true;
        runner.stopped = true;
    } else {
        // A panic in any step must not skip the delete: catch it, record it, and delete below.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runner.run()));
        if outcome.is_err() {
            runner.fatal = true;
            runner.stopped = true;
            runner.record(
                "panic",
                false,
                "a probe step panicked; stopping and deleting the scratch Worker",
            );
        }
    }
    if runner.must_delete {
        // A panic during the delete itself must still produce a report and the loud exit 3 line.
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runner.delete_worker()));
        if outcome.is_err() {
            runner.fatal = true;
            runner.stopped = true;
            runner.report.deleted = false;
            runner.report.delete_failed = true;
            runner.record(
                "delete",
                false,
                "panic during delete; scratch Worker may remain; delete it by hand",
            );
        }
    }
    runner.report.fatal = runner.fatal;
    runner.report
}

struct Runner<'a, 'w> {
    http: &'a dyn Http,
    token: &'a Secret,
    account: &'a str,
    name: &'a str,
    interrupted: &'a AtomicBool,
    wait: &'w mut dyn FnMut(Duration),
    report: ProbeReport,
    must_delete: bool,
    fatal: bool,
    stopped: bool,
    v1: Option<String>,
    v2: Option<String>,
}

impl Runner<'_, '_> {
    fn record(&mut self, step: &str, ok: bool, detail: impl AsRef<str>) {
        self.report.steps.push(ProbeStep {
            step: step.to_owned(),
            ok,
            detail: self.token.redact(detail.as_ref()),
        });
    }

    fn interrupted(&mut self) -> bool {
        if self.interrupted.load(Ordering::SeqCst) && !self.stopped {
            self.fatal = true;
            self.stopped = true;
            self.record(
                "interrupt",
                false,
                "interrupted by SIGTERM/SIGINT; stopping probe steps and deleting the scratch Worker",
            );
        }
        self.stopped
    }

    fn script_url(&self, suffix: &str) -> String {
        format!(
            "{BASE}/accounts/{}/workers/scripts/{}{suffix}",
            cidf::url::encode_path(self.account),
            cidf::url::encode_path(self.name)
        )
    }

    fn request(&self, method: Method, url: String) -> Request {
        Request::new(method, url)
            .header("Authorization", format!("Bearer {}", self.token.expose()))
            .header("Accept", "application/json")
    }

    fn run(&mut self) {
        if !self.preflight() {
            return;
        }
        if self.interrupted() {
            return;
        }
        self.must_delete = true;
        if !self.create() {
            return;
        }
        if self.interrupted() || !self.no_subdomain() {
            return;
        }
        if self.interrupted() || !self.upload_v1() {
            return;
        }
        if self.interrupted() || !self.upload_v2() {
            return;
        }
        if self.interrupted() || !self.deploy_v1() {
            return;
        }
        if self.interrupted() {
            return;
        }
        self.stage_zero();
        if self.stopped {
            return;
        }
        if self.interrupted() {
            return;
        }
        self.annotations();
        if self.stopped {
            return;
        }
        if self.interrupted() {
            return;
        }
        self.deployments_shape();
    }

    fn preflight(&mut self) -> bool {
        if self.interrupted() {
            return false;
        }
        let url = self.script_url("");
        let request = self.request(Method::Get, url);
        let answer = match self.http.send(&request) {
            Ok(answer) => answer,
            Err(error) => {
                let detail = self.token.redact(&format!("request failed: {error}"));
                self.record("preflight", false, detail);
                self.fatal = true;
                self.stopped = true;
                return false;
            }
        };
        if answer.status == 404 {
            let code = serde_json::from_slice::<Value>(&answer.body)
                .ok()
                .and_then(|value| error_code(&value));
            self.report.facts.missing_script_error_codes["preflight"] = json!(code);
            self.record(
                "preflight",
                true,
                format!(
                    "Worker {:?} does not exist (HTTP 404, Cloudflare error code {})",
                    self.name,
                    code.map_or_else(|| "none".to_owned(), |code| code.to_string())
                ),
            );
            return true;
        }
        let value = match parse_json(&answer, self.token) {
            Ok(value) => value,
            Err(error) => {
                self.record("preflight", false, error);
                self.fatal = true;
                self.stopped = true;
                return false;
            }
        };
        if answer.status == 200 && value.get("success").and_then(Value::as_bool) == Some(true) {
            self.record(
                "preflight",
                false,
                format!(
                    "Worker {:?} already exists; refusing to overwrite or delete a Worker the probe did not create",
                    self.name
                ),
            );
            self.fatal = true;
            self.stopped = true;
            return false;
        }
        if has_error_code(&value, 10007) {
            let code = error_code(&value).unwrap_or(10007);
            self.report.facts.missing_script_error_codes["preflight"] = json!(code);
            self.record(
                "preflight",
                true,
                format!(
                    "Worker {:?} does not exist (Cloudflare error code {code})",
                    self.name
                ),
            );
            return true;
        }
        let detail = match cloudflare_error(&value, answer.status, self.token) {
            Some((code, message)) => format!(
                "cannot prove Worker {:?} is absent: cloudflare error {code}: {message}",
                self.name
            ),
            None => format!(
                "cannot prove Worker {:?} is absent: unexpected HTTP {}",
                self.name, answer.status
            ),
        };
        self.record("preflight", false, detail);
        self.fatal = true;
        self.stopped = true;
        false
    }

    fn create(&mut self) -> bool {
        let mut form = Multipart::new(next_boundary());
        let metadata =
            format!(r#"{{"main_module":"index.js","compatibility_date":"{COMPATIBILITY_DATE}"}}"#);
        form.field("metadata", metadata.as_bytes());
        form.file(
            "index.js",
            "index.js",
            "application/javascript+module",
            MODULE_V0.as_bytes(),
        );
        let boundary = form.boundary().to_owned();
        let body = form.into_body();
        let url = self.script_url("");
        let mut request = self.request(Method::Put, url).header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        );
        request.body = Some(body);
        let answer = match self.http.send(&request) {
            Ok(answer) => answer,
            Err(error) => {
                let detail = self.token.redact(&format!("request failed: {error}"));
                self.record("create", false, detail);
                self.fatal = true;
                self.stopped = true;
                return false;
            }
        };
        let value = match parse_json(&answer, self.token) {
            Ok(value) => value,
            Err(error) => {
                self.record("create", false, error);
                self.fatal = true;
                self.stopped = true;
                return false;
            }
        };
        if let Some((code, message)) = cloudflare_error(&value, answer.status, self.token) {
            self.record(
                "create",
                false,
                format!("cloudflare error {code}: {message}"),
            );
            self.fatal = true;
            self.stopped = true;
            return false;
        }
        self.record(
            "create",
            true,
            format!("created scratch Worker {:?}", self.name),
        );
        true
    }

    fn get_subdomain_state(&self) -> std::result::Result<(Value, String), String> {
        let url = self.script_url("/subdomain");
        let request = self.request(Method::Get, url);
        let answer = self
            .http
            .send(&request)
            .map_err(|error| self.token.redact(&format!("request failed: {error}")))?;
        let value = parse_json(&answer, self.token)?;
        if let Some((code, message)) = cloudflare_error(&value, answer.status, self.token) {
            return Err(format!("GET refused: cloudflare error {code}: {message}"));
        }
        let mut state = value
            .get("result")
            .cloned()
            .unwrap_or_else(|| value.clone());
        redact_value(&mut state, self.token);
        let detail = format!("GET result {state}");
        Ok((state, detail))
    }

    fn no_subdomain(&mut self) -> bool {
        let url = self.script_url("/subdomain");
        let (before_ok, before_detail) = match self.get_subdomain_state() {
            Ok((state, detail)) => {
                self.report.facts.workers_dev_after_create = state;
                (true, detail)
            }
            Err(error) => (false, format!("before disable: {error}")),
        };
        if self.interrupted() {
            return false;
        }

        let body = json!({"enabled": false, "previews_enabled": false});
        let request = self.request(Method::Post, url.clone()).json(&body);
        let mut post_ok = true;
        let post_detail = match self.http.send(&request) {
            Ok(answer) => match parse_json(&answer, self.token) {
                Ok(value) => {
                    if let Some((code, message)) =
                        cloudflare_error(&value, answer.status, self.token)
                    {
                        post_ok = false;
                        format!("POST refused: cloudflare error {code}: {message}")
                    } else {
                        "POST disabled workers.dev and preview URLs".to_owned()
                    }
                }
                Err(error) => {
                    post_ok = false;
                    format!("POST answer: {error}")
                }
            },
            Err(error) => {
                post_ok = false;
                format!("POST failed: {}", self.token.redact(&error.to_string()))
            }
        };
        if self.interrupted() {
            return false;
        }

        let (after_ok, after_detail) = match self.get_subdomain_state() {
            Ok((state, detail)) => {
                self.report.facts.workers_dev_after_disable = state;
                (true, format!("after disable: {detail}"))
            }
            Err(error) => (false, format!("after disable: {error}")),
        };
        let ok = before_ok && post_ok && after_ok;
        let detail = format!("before disable: {before_detail}; {post_detail}; {after_detail}");
        self.record("no_subdomain", ok, detail);
        if !ok {
            self.fatal = true;
            self.stopped = true;
        }
        ok
    }

    fn upload_v1(&mut self) -> bool {
        let work = match tempfile::tempdir() {
            Ok(work) => work,
            Err(error) => {
                self.record(
                    "upload_v1",
                    false,
                    format!("cannot create temp dir: {error}"),
                );
                self.fatal = true;
                self.stopped = true;
                return false;
            }
        };
        if let Err(error) = write_file(work.path(), "worker/index.js", MODULE_V1.as_bytes()) {
            self.record("upload_v1", false, error);
            self.fatal = true;
            self.stopped = true;
            return false;
        }
        let message = self.probe_message();
        let bindings: Vec<Binding> = Vec::new();
        let req = VersionUpload {
            account: self.account,
            script: self.name,
            dir: work.path(),
            main_module: Some("index.js"),
            compatibility_date: COMPATIBILITY_DATE,
            compatibility_flags: &[],
            bindings: &bindings,
            assets_config: None,
            tag: "probe",
            message: &message,
        };
        match crate::upload::upload_version(self.http, self.token, &req) {
            Ok(id) => {
                self.v1 = Some(id.clone());
                self.record("upload_v1", true, format!("uploaded version {id}"));
                true
            }
            Err(error) => {
                self.record(
                    "upload_v1",
                    false,
                    format!("upload failed: {}", self.token.redact(&error.to_string())),
                );
                self.fatal = true;
                self.stopped = true;
                false
            }
        }
    }

    fn upload_v2(&mut self) -> bool {
        let work = match tempfile::tempdir() {
            Ok(work) => work,
            Err(error) => {
                self.record(
                    "upload_v2",
                    false,
                    format!("cannot create temp dir: {error}"),
                );
                self.fatal = true;
                self.stopped = true;
                return false;
            }
        };
        let writes = [
            ("worker/index.js", MODULE_V2.as_bytes()),
            ("assets/index.html", ASSETS_HTML.as_bytes()),
            ("assets/__release.txt", ASSETS_RELEASE.as_bytes()),
        ];
        for (path, bytes) in writes {
            if let Err(error) = write_file(work.path(), path, bytes) {
                self.record("upload_v2", false, error);
                self.fatal = true;
                self.stopped = true;
                return false;
            }
        }
        let message = self.probe_message();
        let bindings: Vec<Binding> = Vec::new();
        let req = VersionUpload {
            account: self.account,
            script: self.name,
            dir: work.path(),
            main_module: Some("index.js"),
            compatibility_date: COMPATIBILITY_DATE,
            compatibility_flags: &[],
            bindings: &bindings,
            assets_config: None,
            tag: "probe",
            message: &message,
        };
        let capture_state = Arc::new(Mutex::new(CaptureState::default()));
        let capture = CaptureHttp {
            inner: self.http,
            token: self.token,
            interrupted: self.interrupted,
            state: capture_state.clone(),
        };
        let result = crate::upload::upload_version(&capture, self.token, &req);
        let session = capture_state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let manifest_entries = session.manifest_entries.unwrap_or(0);
        let buckets_asked = session.buckets_asked.clone();
        let buckets_len = buckets_asked.len();
        let hashes_asked: usize = buckets_asked.iter().map(Vec::len).sum();
        let session_jwt_returned = session.session_jwt_returned.unwrap_or(false);
        let completion_jwt_returned =
            session.completion_jwt_returned || (buckets_len == 0 && session_jwt_returned);
        let mut assets_session = json!({
            "manifest_entries": manifest_entries,
            "manifest_hashes": session.manifest_hashes.clone(),
            "session_accepted": session.session_accepted.unwrap_or(false),
            "session_jwt_returned": session_jwt_returned,
            "buckets_asked": buckets_asked,
            "bucket_count": buckets_len,
            "hashes_asked": hashes_asked,
            "uploads": session.uploads,
            "completion_jwt_returned": completion_jwt_returned,
            "error": session.session_error.clone(),
        });
        drop(session);
        redact_value(&mut assets_session, self.token);
        self.report.facts.assets_session = assets_session;
        if result.is_err() && self.interrupted() {
            return false;
        }
        match result {
            Ok(id) => {
                self.v2 = Some(id.clone());
                self.record(
                    "upload_v2",
                    true,
                    format!(
                        "uploaded version {id} (assets: {manifest_entries} manifest entries, {buckets_len} bucket(s), {hashes_asked} hash(es) asked, completion JWT returned: {completion_jwt_returned})"
                    ),
                );
                true
            }
            Err(error) => {
                self.record(
                    "upload_v2",
                    false,
                    format!("upload failed: {}", self.token.redact(&error.to_string())),
                );
                self.fatal = true;
                self.stopped = true;
                false
            }
        }
    }

    fn get_deployments_envelope(&self) -> std::result::Result<Value, String> {
        let url = self.script_url("/deployments");
        let request = self.request(Method::Get, url);
        let answer = self
            .http
            .send(&request)
            .map_err(|error| self.token.redact(&format!("request failed: {error}")))?;
        let value = parse_json(&answer, self.token)?;
        if let Some((code, message)) = cloudflare_error(&value, answer.status, self.token) {
            return Err(format!("cloudflare error {code}: {message}"));
        }
        Ok(value)
    }

    fn record_deployment_pair(
        &mut self,
        name: &str,
        post: Value,
        get: Value,
        get_error: Option<String>,
        same: bool,
    ) {
        let mut pair = json!({
            "post": post,
            "get": get,
            "same_representation": same,
        });
        if let Some(error) = get_error {
            pair["get_error"] = json!(error);
        }
        redact_value(&mut pair, self.token);
        self.report.facts.deployments_representations[name] = pair;
    }

    fn deploy_v1(&mut self) -> bool {
        let v1 = match &self.v1 {
            Some(v1) => v1.clone(),
            None => return false,
        };
        let message = self.probe_message();
        match self.post_deploy(&[(v1, 100.0)], &message) {
            Ok(DeployAnswer::Accepted(result)) => {
                let id = result
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
                    .to_owned();
                if self.interrupted() {
                    self.record_deployment_pair("deploy_v1", result, Value::Null, None, false);
                    return false;
                }
                match self.get_deployments_envelope() {
                    Ok(envelope) => {
                        let newest = newest_deployment(&envelope);
                        let same = same_representation(&result, &newest);
                        self.record_deployment_pair("deploy_v1", result, newest, None, same);
                        self.record(
                            "deploy_v1",
                            true,
                            format!(
                                "deployed [v1 100] (deployment {id}); GET newest same_representation: {same}"
                            ),
                        );
                        true
                    }
                    Err(error) => {
                        self.record_deployment_pair(
                            "deploy_v1",
                            result,
                            Value::Null,
                            Some(error.clone()),
                            false,
                        );
                        self.record(
                            "deploy_v1",
                            false,
                            format!(
                                "deployed [v1 100] (deployment {id}); GET /deployments failed: {error}"
                            ),
                        );
                        self.fatal = true;
                        self.stopped = true;
                        false
                    }
                }
            }
            Ok(DeployAnswer::Refused { code, message }) => {
                let post =
                    json!({"success": false, "errors": [{"code": code, "message": message}]});
                self.record_deployment_pair("deploy_v1", post, Value::Null, None, false);
                self.record(
                    "deploy_v1",
                    false,
                    format!("refused: cloudflare error {code}: {message}"),
                );
                self.fatal = true;
                self.stopped = true;
                false
            }
            Err(error) => {
                let post = json!({"error": error});
                self.record_deployment_pair("deploy_v1", post, Value::Null, None, false);
                self.record("deploy_v1", false, error);
                self.fatal = true;
                self.stopped = true;
                false
            }
        }
    }

    fn stage_zero(&mut self) {
        let (Some(v1), Some(v2)) = (self.v1.clone(), self.v2.clone()) else {
            return;
        };
        let message = self.probe_message();
        let zero_versions = vec![(v1, 100.0), (v2, 0.0)];
        let zero_requested = requested_json(&zero_versions);
        match self.post_deploy(&zero_versions, &message) {
            Ok(DeployAnswer::Accepted(result)) => {
                self.report.facts.zero_percent = json!({
                    "requested": zero_requested,
                    "accepted": true,
                    "error": null,
                });
                if self.interrupted() {
                    self.record_deployment_pair("stage_zero", result, Value::Null, None, false);
                    return;
                }
                match self.get_deployments_envelope() {
                    Ok(envelope) => {
                        let newest = newest_deployment(&envelope);
                        let same = same_representation(&result, &newest);
                        self.record_deployment_pair("stage_zero", result, newest, None, same);
                        self.record(
                            "stage_zero",
                            true,
                            format!(
                                "accepted [v1 100, v2 0]; GET newest same_representation: {same}"
                            ),
                        );
                    }
                    Err(error) => {
                        self.record_deployment_pair(
                            "stage_zero",
                            result,
                            Value::Null,
                            Some(error.clone()),
                            false,
                        );
                        self.record(
                            "stage_zero",
                            false,
                            format!("accepted [v1 100, v2 0]; GET /deployments failed: {error}"),
                        );
                        self.fatal = true;
                        self.stopped = true;
                    }
                }
            }
            Ok(DeployAnswer::Refused {
                code,
                message: refusal,
            }) => {
                self.report.facts.zero_percent = json!({
                    "requested": zero_requested,
                    "accepted": false,
                    "error": {"code": code, "message": refusal},
                });
                let post = json!({
                    "success": false,
                    "errors": [{"code": code, "message": refusal}],
                });
                if self.interrupted() {
                    self.record_deployment_pair("stage_zero", post, Value::Null, None, false);
                    return;
                }
                match self.get_deployments_envelope() {
                    Ok(envelope) => {
                        let newest = newest_deployment(&envelope);
                        self.record_deployment_pair("stage_zero", post, newest, None, false);
                        self.record(
                            "stage_zero",
                            false,
                            format!(
                                "refused [v1 100, v2 0]: cloudflare error {code}: {refusal}; continuing without staging"
                            ),
                        );
                    }
                    Err(get_error) => {
                        self.record_deployment_pair(
                            "stage_zero",
                            post,
                            Value::Null,
                            Some(get_error.clone()),
                            false,
                        );
                        self.record(
                            "stage_zero",
                            false,
                            format!(
                                "refused [v1 100, v2 0]: cloudflare error {code}: {refusal}; GET /deployments failed: {get_error}"
                            ),
                        );
                        self.fatal = true;
                        self.stopped = true;
                    }
                }
            }
            Err(error) => {
                self.report.facts.zero_percent = json!({
                    "requested": zero_requested,
                    "accepted": false,
                    "error": {"code": 0, "message": error},
                });
                let post = json!({"error": error});
                self.record_deployment_pair("stage_zero", post, Value::Null, None, false);
                self.record("stage_zero", false, error);
                self.fatal = true;
                self.stopped = true;
            }
        }
    }

    fn annotations(&mut self) {
        let Some(v2) = self.v2.clone() else {
            return;
        };
        let url = self.script_url(&format!("/versions/{}", cidf::url::encode_path(&v2)));
        let request = self.request(Method::Get, url);
        let answer = match self.http.send(&request) {
            Ok(answer) => answer,
            Err(error) => {
                let detail = self.token.redact(&format!("request failed: {error}"));
                self.record("annotations", false, detail);
                self.fatal = true;
                self.stopped = true;
                return;
            }
        };
        let value = match parse_json(&answer, self.token) {
            Ok(value) => value,
            Err(error) => {
                self.record("annotations", false, error);
                self.fatal = true;
                self.stopped = true;
                return;
            }
        };
        if let Some((code, message)) = cloudflare_error(&value, answer.status, self.token) {
            self.record(
                "annotations",
                false,
                format!("cloudflare error {code}: {message}"),
            );
            self.fatal = true;
            self.stopped = true;
            return;
        }
        let message = self.probe_message();
        let tag_paths = json_paths_of(&value, "probe");
        let message_paths = json_paths_of(&value, &message);
        let mut seen = HashSet::new();
        let mut paths = Vec::new();
        for path in tag_paths.iter().chain(message_paths.iter()) {
            if seen.insert(path.clone()) {
                paths.push(path.clone());
            }
        }
        let found = version_commit_finds_message(&value, &message);
        self.report.facts.annotations_paths =
            paths.iter().map(|path| self.token.redact(path)).collect();
        self.report.facts.version_commit_found = found;
        self.record(
            "annotations",
            true,
            format!(
                "tag \"probe\" at {tag_paths:?}; message {message:?} at {message_paths:?}; Cloudflare::version_commit finds the message: {found}"
            ),
        );
    }

    fn deployments_shape(&mut self) {
        let url = self.script_url("/deployments");
        let request = self.request(Method::Get, url);
        let answer = match self.http.send(&request) {
            Ok(answer) => answer,
            Err(error) => {
                let detail = self.token.redact(&format!("request failed: {error}"));
                self.record("deployments_shape", false, detail);
                self.fatal = true;
                self.stopped = true;
                return;
            }
        };
        let value = match parse_json(&answer, self.token) {
            Ok(value) => value,
            Err(error) => {
                self.record("deployments_shape", false, error);
                self.fatal = true;
                self.stopped = true;
                return;
            }
        };
        if let Some((code, message)) = cloudflare_error(&value, answer.status, self.token) {
            self.record(
                "deployments_shape",
                false,
                format!("cloudflare error {code}: {message}"),
            );
            self.fatal = true;
            self.stopped = true;
            return;
        }
        let numbers = percentage_number_texts(&value);
        let shape = if numbers
            .iter()
            .any(|text| text.contains('.') || text.contains('e') || text.contains('E'))
        {
            "fraction"
        } else {
            "integer"
        };
        self.report.facts.percentages = shape.to_owned();
        self.record(
            "deployments_shape",
            true,
            format!("percentage number text {numbers:?} -> {shape}"),
        );
    }

    fn post_deploy(
        &self,
        versions: &[(String, f64)],
        message: &str,
    ) -> std::result::Result<DeployAnswer, String> {
        let list: Vec<Value> = versions
            .iter()
            .map(|(id, percentage)| json!({"version_id": id, "percentage": percentage}))
            .collect();
        let body = json!({
            "strategy": "percentage",
            "versions": list,
            "annotations": {"workers/message": message},
        });
        let url = self.script_url("/deployments");
        let request = self.request(Method::Post, url).json(&body);
        let answer = self
            .http
            .send(&request)
            .map_err(|error| self.token.redact(&format!("request failed: {error}")))?;
        let value = parse_json(&answer, self.token)?;
        if value.get("success").and_then(Value::as_bool) == Some(true) {
            return Ok(DeployAnswer::Accepted(
                value.get("result").cloned().unwrap_or(Value::Null),
            ));
        }
        if let Some(errors) = value.get("errors").and_then(Value::as_array) {
            if let Some(first) = errors.first() {
                let code = first.get("code").and_then(Value::as_i64).unwrap_or(0);
                let message = first
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("no message");
                return Ok(DeployAnswer::Refused {
                    code,
                    message: self.token.redact(message),
                });
            }
        }
        Err(self
            .token
            .redact(&format!("HTTP {}: {}", answer.status, answer.excerpt())))
    }

    fn delete_once(&self, request: &Request) -> DeleteOutcome {
        match self.http.send(request) {
            Ok(answer) if answer.status == 404 => {
                let code = serde_json::from_slice::<Value>(&answer.body)
                    .ok()
                    .and_then(|value| error_code(&value));
                DeleteOutcome::NotFound(format!(
                    "DELETE HTTP 404 (Cloudflare error code {})",
                    code.map_or_else(|| "none".to_owned(), |code| code.to_string())
                ))
            }
            Ok(answer) => match parse_json(&answer, self.token) {
                Ok(value) => match cloudflare_error(&value, answer.status, self.token) {
                    Some((code, message)) => DeleteOutcome::Failed(format!(
                        "DELETE HTTP {}: cloudflare error {code}: {message}",
                        answer.status
                    )),
                    None => DeleteOutcome::Ok(format!("DELETE HTTP {}", answer.status)),
                },
                Err(error) => {
                    DeleteOutcome::Failed(format!("DELETE HTTP {}: {error}", answer.status))
                }
            },
            Err(error) => DeleteOutcome::Failed(format!(
                "DELETE failed: {}",
                self.token.redact(&error.to_string())
            )),
        }
    }

    fn verify_delete_once(&mut self, request: &Request) -> VerifyOutcome {
        match self.http.send(request) {
            Ok(answer) if answer.status == 404 => {
                let code = serde_json::from_slice::<Value>(&answer.body)
                    .ok()
                    .and_then(|value| error_code(&value));
                self.report.facts.missing_script_error_codes["delete_verify"] = json!(code);
                VerifyOutcome::Gone(format!(
                    "GET answered HTTP 404 (gone; Cloudflare error code {})",
                    code.map_or_else(|| "none".to_owned(), |code| code.to_string())
                ))
            }
            Ok(answer) if (200..300).contains(&answer.status) => {
                let detail = match parse_json(&answer, self.token) {
                    Ok(value) => match cloudflare_error(&value, answer.status, self.token) {
                        Some((code, message)) => format!(
                            "GET answered HTTP {} (still exists): cloudflare error {code}: {message}",
                            answer.status
                        ),
                        None => format!("GET answered HTTP {} (still exists)", answer.status),
                    },
                    Err(_) => format!(
                        "GET answered HTTP {} (still exists; script content returned)",
                        answer.status
                    ),
                };
                VerifyOutcome::Exists(detail)
            }
            Ok(answer) => {
                let detail = match parse_json(&answer, self.token) {
                    Ok(value) => match cloudflare_error(&value, answer.status, self.token) {
                        Some((code, message)) => format!(
                            "GET HTTP {}: cloudflare error {code}: {message}",
                            answer.status
                        ),
                        None => format!("GET HTTP {}: unexpected answer", answer.status),
                    },
                    Err(error) => format!("GET HTTP {}: {error}", answer.status),
                };
                VerifyOutcome::Failed(detail)
            }
            Err(error) => VerifyOutcome::Failed(format!(
                "GET failed: {}",
                self.token.redact(&error.to_string())
            )),
        }
    }

    fn delete_worker(&mut self) {
        let url = self.script_url("");
        let mut delete_details = Vec::new();
        for attempt in 0..=DELETE_RETRY_DELAYS.len() {
            if attempt > 0 {
                let delay = DELETE_RETRY_DELAYS[attempt - 1];
                (self.wait)(delay);
                delete_details.push(format!("retry after {}s", delay.as_secs()));
            }
            let request = self.request(Method::Delete, url.clone());
            match self.delete_once(&request) {
                DeleteOutcome::Ok(detail) => {
                    delete_details.push(detail);
                    break;
                }
                DeleteOutcome::NotFound(detail) => {
                    delete_details.push(detail);
                    break;
                }
                DeleteOutcome::Failed(detail) => {
                    delete_details.push(detail);
                }
            }
        }

        let verify_url = self.script_url("");
        let mut get_details = Vec::new();
        let mut deleted = false;
        for attempt in 0..=DELETE_RETRY_DELAYS.len() {
            if attempt > 0 {
                let delay = DELETE_RETRY_DELAYS[attempt - 1];
                (self.wait)(delay);
                get_details.push(format!("retry after {}s", delay.as_secs()));
            }
            let request = self.request(Method::Get, verify_url.clone());
            match self.verify_delete_once(&request) {
                VerifyOutcome::Gone(detail) => {
                    get_details.push(detail);
                    deleted = true;
                    break;
                }
                VerifyOutcome::Exists(detail) => {
                    get_details.push(detail);
                    break;
                }
                VerifyOutcome::Failed(detail) => {
                    get_details.push(detail);
                }
            }
        }

        let delete_detail = delete_details.join("; ");
        let get_detail = get_details.join("; ");
        self.record(
            "delete",
            deleted,
            format!("DELETE {delete_detail}; {get_detail}"),
        );
        if deleted {
            self.report.deleted = true;
        } else {
            self.report.deleted = false;
            self.report.delete_failed = true;
        }
    }

    fn probe_message(&self) -> String {
        format!("probe {}", self.name)
    }
}

enum DeployAnswer {
    Accepted(Value),
    Refused { code: i64, message: String },
}

enum DeleteOutcome {
    Ok(String),
    NotFound(String),
    Failed(String),
}

enum VerifyOutcome {
    Gone(String),
    Exists(String),
    Failed(String),
}

fn error_code(value: &Value) -> Option<i64> {
    value
        .get("errors")
        .and_then(Value::as_array)
        .and_then(|errors| errors.first())
        .and_then(|error| error.get("code"))
        .and_then(Value::as_i64)
}

fn newest_deployment(envelope: &Value) -> Value {
    envelope
        .get("result")
        .and_then(|result| result.get("deployments"))
        .and_then(Value::as_array)
        .and_then(|deployments| deployments.first())
        .cloned()
        .unwrap_or(Value::Null)
}

fn same_representation(post: &Value, get: &Value) -> bool {
    let post_versions = versions_as_set(post.get("versions"));
    let get_versions = versions_as_set(get.get("versions"));
    post_versions.is_some()
        && post_versions == get_versions
        && post.get("id") == get.get("id")
        && post.get("created_on") == get.get("created_on")
}

fn versions_as_set(value: Option<&Value>) -> Option<BTreeSet<String>> {
    let items = value?.as_array()?;
    let mut set = BTreeSet::new();
    for item in items {
        let object = item.as_object()?;
        object.get("version_id")?;
        set.insert(canonical_json(item));
    }
    Some(set)
}

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number
            .as_f64()
            .map(|number| number.to_string())
            .unwrap_or_else(|| number.to_string()),
        Value::String(text) => serde_json::to_string(text).unwrap_or_else(|_| format!("{text:?}")),
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",")
        ),
        Value::Object(object) => {
            let mut keys: Vec<&String> = object.keys().collect();
            keys.sort();
            let entries: Vec<String> = keys
                .into_iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_else(|_| format!("{key:?}")),
                        canonical_json(&object[key])
                    )
                })
                .collect();
            format!("{{{}}}", entries.join(","))
        }
    }
}

fn requested_json(versions: &[(String, f64)]) -> Value {
    Value::Array(
        versions
            .iter()
            .map(|(id, percentage)| json!({"version_id": id, "percentage": percentage}))
            .collect(),
    )
}

fn write_file(root: &Path, relative: &str, bytes: &[u8]) -> std::result::Result<(), String> {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create directory {}: {error}", parent.display()))?;
    }
    fs::write(&path, bytes).map_err(|error| format!("cannot write {}: {error}", path.display()))
}

fn parse_json(answer: &Response, token: &Secret) -> std::result::Result<Value, String> {
    serde_json::from_slice(&answer.body).map_err(|error| {
        token.redact(&format!(
            "HTTP {} answer is not JSON ({error}): {}",
            answer.status,
            answer.excerpt()
        ))
    })
}

fn has_error_code(value: &Value, code: i64) -> bool {
    value
        .get("errors")
        .and_then(Value::as_array)
        .is_some_and(|errors| {
            errors
                .iter()
                .any(|error| error.get("code").and_then(Value::as_i64) == Some(code))
        })
}

fn cloudflare_error(value: &Value, status: u16, token: &Secret) -> Option<(i64, String)> {
    if value.get("success").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if let Some(errors) = value.get("errors").and_then(Value::as_array) {
        if let Some(first) = errors.first() {
            let code = first.get("code").and_then(Value::as_i64).unwrap_or(0);
            let message = first
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("no message");
            return Some((code, token.redact(message)));
        }
    }
    Some((0, token.redact(&format!("HTTP {status}: {}", value))))
}

fn redact_value(value: &mut Value, token: &Secret) {
    if token.expose().is_empty() {
        return;
    }
    match value {
        Value::String(text) => {
            if text.contains(token.expose()) {
                *text = token.redact(text);
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_value(item, token);
            }
        }
        Value::Object(object) => {
            let mut redacted = serde_json::Map::new();
            for (key, mut item) in std::mem::take(object) {
                redact_value(&mut item, token);
                redacted.insert(token.redact(&key), item);
            }
            *object = redacted;
        }
        _ => {}
    }
}

/// Whether `Cloudflare::version_commit`'s lookup paths hold `message`.
fn version_commit_finds_message(value: &Value, message: &str) -> bool {
    let result = value.get("result");
    let from_metadata = result
        .and_then(|result| result.get("metadata"))
        .and_then(|metadata| metadata.get("annotations"))
        .and_then(|annotations| annotations.get("workers/message"))
        .and_then(Value::as_str);
    let from_result = result
        .and_then(|result| result.get("annotations"))
        .and_then(|annotations| annotations.get("workers/message"))
        .and_then(Value::as_str);
    from_metadata == Some(message) || from_result == Some(message)
}

fn percentage_number_texts(value: &Value) -> Vec<String> {
    let mut texts = Vec::new();
    if let Some(deployments) = value
        .get("result")
        .and_then(|result| result.get("deployments"))
        .and_then(Value::as_array)
    {
        for deployment in deployments {
            if let Some(versions) = deployment.get("versions").and_then(Value::as_array) {
                for version in versions {
                    if let Some(number) = version.get("percentage").and_then(Value::as_number) {
                        texts.push(number.to_string());
                    }
                }
            }
        }
    }
    texts
}

#[derive(Default)]
struct CaptureState {
    manifest_entries: Option<usize>,
    manifest_hashes: Vec<String>,
    session_accepted: Option<bool>,
    session_jwt_returned: Option<bool>,
    buckets_asked: Vec<Vec<String>>,
    uploads: usize,
    completion_jwt_returned: bool,
    session_error: Option<String>,
}

struct CaptureHttp<'a> {
    inner: &'a dyn Http,
    token: &'a Secret,
    interrupted: &'a AtomicBool,
    state: Arc<Mutex<CaptureState>>,
}

impl Http for CaptureHttp<'_> {
    fn send(&self, request: &Request) -> cidf::Result<Response> {
        // Check the interrupt flag between upload_version's requests (session, bucket, version).
        if self.interrupted.load(Ordering::SeqCst) {
            return Err(cidf::Error::Transport {
                kind: cidf::TransportKind::Connect,
                detail: "interrupted before request".into(),
            });
        }
        let is_session =
            request.method == Method::Post && request.url.ends_with("/assets-upload-session");
        let is_upload =
            request.method == Method::Post && request.url.contains("/workers/assets/upload");
        if is_session {
            if let Some(body) = &request.body {
                if let Ok(value) = serde_json::from_slice::<Value>(body) {
                    if let Some(manifest) = value.get("manifest").and_then(Value::as_object) {
                        let mut state = self.state.lock().unwrap();
                        state.manifest_entries = Some(manifest.len());
                        state.manifest_hashes = manifest
                            .values()
                            .filter_map(|entry| {
                                entry.get("hash").and_then(Value::as_str).map(str::to_owned)
                            })
                            .collect();
                    }
                }
            }
        }
        let answer = self.inner.send(request)?;
        let parsed = serde_json::from_slice::<Value>(&answer.body).ok();
        if is_session {
            let mut state = self.state.lock().unwrap();
            let Some(value) = parsed else {
                state.session_accepted = Some(false);
                state.session_jwt_returned = Some(false);
                state.session_error = Some(self.token.redact(&format!(
                    "HTTP {} answer is not JSON: {}",
                    answer.status,
                    answer.excerpt()
                )));
                return Ok(answer);
            };
            let success = value.get("success").and_then(Value::as_bool) == Some(true);
            let result = value.get("result");
            let jwt_returned = result
                .and_then(|result| result.get("jwt"))
                .and_then(Value::as_str)
                .is_some_and(|jwt| !jwt.is_empty());
            state.session_jwt_returned = Some(jwt_returned);
            let buckets = result
                .and_then(|result| result.get("buckets"))
                .and_then(Value::as_array);
            if let Some(buckets) = buckets {
                state.buckets_asked = buckets
                    .iter()
                    .map(|bucket| {
                        bucket
                            .as_array()
                            .map(|hashes| {
                                hashes
                                    .iter()
                                    .filter_map(|hash| hash.as_str().map(str::to_owned))
                                    .collect()
                            })
                            .unwrap_or_default()
                    })
                    .collect();
                state.session_accepted = Some(success && jwt_returned);
            } else {
                state.session_accepted = Some(false);
            }
            if !success {
                state.session_error = Some(
                    cloudflare_error(&value, answer.status, self.token)
                        .map(|(code, message)| format!("cloudflare error {code}: {message}"))
                        .unwrap_or_else(|| "session refused".to_owned()),
                );
            }
        } else if is_upload {
            let mut state = self.state.lock().unwrap();
            state.uploads += 1;
            if let Some(value) = parsed {
                let jwt_returned = value
                    .get("result")
                    .and_then(|result| result.get("jwt"))
                    .and_then(Value::as_str)
                    .is_some_and(|jwt| !jwt.is_empty());
                if jwt_returned {
                    state.completion_jwt_returned = true;
                }
            }
        }
        Ok(answer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cidf::TransportKind;
    use std::sync::atomic::AtomicUsize;

    type Responder = Box<dyn FnMut(&Request) -> (u16, Value) + Send>;

    struct FakeHttp {
        seen: Mutex<Vec<Request>>,
        calls: AtomicUsize,
        responder: Mutex<Responder>,
    }

    impl FakeHttp {
        fn new<F>(responder: F) -> Arc<Self>
        where
            F: FnMut(&Request) -> (u16, Value) + Send + 'static,
        {
            Arc::new(Self {
                seen: Mutex::new(Vec::new()),
                calls: AtomicUsize::new(0),
                responder: Mutex::new(Box::new(responder)),
            })
        }

        fn requests(&self) -> Vec<Request> {
            self.seen
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
        }
    }

    impl Http for FakeHttp {
        fn send(&self, request: &Request) -> cidf::Result<Response> {
            self.seen
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(request.clone());
            self.calls.fetch_add(1, Ordering::SeqCst);
            let (status, value) = {
                let mut responder = self
                    .responder
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                (responder)(request)
            };
            Ok(Response {
                status,
                headers: vec![("content-type".into(), "application/json".into())],
                body: value.to_string().into_bytes(),
                url: request.url.clone(),
            })
        }
    }

    const ACCOUNT: &str = "0123456789abcdef0123456789abcdef";
    const NAME: &str = "cidd-probe-0a1b2c3d";
    const TOKEN: &str = "probe-api-token-secret";

    fn not_found() -> (u16, Value) {
        (
            404,
            json!({"success": false, "errors": [{"code": 10007, "message": "Worker not found"}]}),
        )
    }

    fn manifest_hashes(request: &Request) -> Vec<String> {
        let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        body["manifest"]
            .as_object()
            .unwrap()
            .values()
            .map(|entry| entry["hash"].as_str().unwrap().to_owned())
            .collect()
    }

    fn header_value<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
        request
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn normalize_versions(versions: &Value) -> Value {
        Value::Array(
            versions
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|version| {
                    let percentage = version["percentage"].as_f64().unwrap_or(0.0);
                    let percentage = if percentage.fract() == 0.0 {
                        json!(percentage as i64)
                    } else {
                        json!(percentage)
                    };
                    json!({
                        "version_id": version["version_id"].clone(),
                        "percentage": percentage,
                    })
                })
                .collect(),
        )
    }

    fn happy_responder(
        script_name: &'static str,
        annotation_result: Value,
    ) -> impl FnMut(&Request) -> (u16, Value) + Send + 'static {
        let script_base = format!("{BASE}/accounts/{ACCOUNT}/workers/scripts/{script_name}");
        let script_subdomain = format!("{script_base}/subdomain");
        let script_versions = format!("{script_base}/versions?bindings_inherit=strict");
        let session_url = format!("{script_base}/assets-upload-session");
        let versions_prefix = format!("{script_base}/versions/");
        let deployments_url = format!("{script_base}/deployments");
        let delete_url = script_base.clone();
        let asset_upload_url =
            format!("{BASE}/accounts/{ACCOUNT}/workers/assets/upload?base64=true");
        let mut version_count = 0usize;
        let mut deployed = 0usize;
        let mut subdomain_disabled = false;
        let mut latest_deployment: Option<Value> = None;
        move |request| {
            let url = request.url.as_str();
            if request.method == Method::Get && url == script_base {
                return not_found();
            }
            if request.method == Method::Put && url == script_base {
                return (200, json!({"success": true, "result": {"id": script_name}}));
            }
            if request.method == Method::Post && url == script_subdomain {
                let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
                assert_eq!(body, json!({"enabled": false, "previews_enabled": false}));
                subdomain_disabled = true;
                return (200, json!({"success": true, "result": {"enabled": false}}));
            }
            if request.method == Method::Get && url == script_subdomain {
                if subdomain_disabled {
                    return (
                        200,
                        json!({"success": true, "result": {"enabled": false, "previews_enabled": false}}),
                    );
                }
                return (
                    200,
                    json!({"success": true, "result": {"enabled": true, "previews_enabled": true}}),
                );
            }
            if request.method == Method::Post && url == session_url {
                let hashes = manifest_hashes(request);
                assert_eq!(hashes.len(), 2);
                return (
                    200,
                    json!({"success": true, "result": {"jwt": "session-jwt", "buckets": [hashes]}}),
                );
            }
            if request.method == Method::Post && url == asset_upload_url {
                return (
                    200,
                    json!({"success": true, "result": {"jwt": "completion-jwt"}}),
                );
            }
            if request.method == Method::Post && url == script_versions {
                version_count += 1;
                let id = if version_count == 1 { "v1" } else { "v2" };
                return (200, json!({"success": true, "result": {"id": id}}));
            }
            if request.method == Method::Post && url == deployments_url {
                deployed += 1;
                let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
                let deployment = json!({
                    "id": format!("d{deployed}"),
                    "created_on": "2026-12-17T00:00:00Z",
                    "strategy": "percentage",
                    "versions": normalize_versions(&body["versions"]),
                });
                latest_deployment = Some(deployment.clone());
                return (200, json!({"success": true, "result": deployment}));
            }
            if request.method == Method::Get && url.starts_with(&versions_prefix) {
                return (200, json!({"success": true, "result": annotation_result}));
            }
            if request.method == Method::Get && url == deployments_url {
                let deployments: Vec<Value> = latest_deployment.iter().cloned().collect();
                return (
                    200,
                    json!({"success": true, "result": {"deployments": deployments}}),
                );
            }
            if request.method == Method::Delete && url == delete_url {
                return (200, json!({"success": true, "result": {"id": script_name}}));
            }
            panic!("unexpected request {} {}", request.method.as_str(), url);
        }
    }

    fn standard_annotation_result() -> Value {
        json!({
            "id": "v2",
            "metadata": {
                "annotations": {
                    "workers/tag": "probe",
                    "workers/message": format!("probe {NAME}"),
                }
            }
        })
    }

    #[test]
    fn default_name_has_the_probe_prefix_and_eight_hex_characters() {
        let name = default_name();
        assert!(is_probe_name(&name), "{name}");
        assert_eq!(name.len(), "cidd-probe-".len() + 8);
        assert!(name["cidd-probe-".len()..]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()));
        let second = default_name();
        assert_ne!(name, second);
        assert!(!is_probe_name("site"));
        assert!(!is_probe_name("cidd-probe-ZZZZZZZZ"));
        assert!(!is_probe_name("cidd-probe-bad_name"));
    }

    #[test]
    fn json_paths_of_finds_nested_keys_and_array_indices() {
        let value = json!({
            "result": {
                "metadata": {"annotations": {"workers/message": "probe x", "workers/tag": "probe"}},
                "items": [{"name": "other"}, {"name": "probe", "deep": [[{"v": "probe x"}]]}]
            }
        });
        let tag_paths = json_paths_of(&value, "probe");
        assert!(tag_paths.contains(&"result.metadata.annotations[\"workers/tag\"]".to_owned()));
        assert!(tag_paths.contains(&"result.items[1].name".to_owned()));
        assert_eq!(tag_paths.len(), 2, "{tag_paths:?}");

        let message_paths = json_paths_of(&value, "probe x");
        assert!(
            message_paths.contains(&"result.metadata.annotations[\"workers/message\"]".to_owned())
        );
        assert!(message_paths.contains(&"result.items[1].deep[0][0].v".to_owned()));
        assert_eq!(message_paths.len(), 2, "{message_paths:?}");
    }

    #[test]
    fn version_commit_lookup_knows_both_annotation_locations() {
        let message = format!("probe {NAME}");
        let nested = json!({"result": {"metadata": {"annotations": {"workers/message": message}}}});
        assert!(version_commit_finds_message(&nested, &message));
        let top = json!({"result": {"annotations": {"workers/message": message}}});
        assert!(version_commit_finds_message(&top, &message));
        let elsewhere = json!({"result": {"tags": {"workers/message": message}}});
        assert!(!version_commit_finds_message(&elsewhere, &message));
    }

    #[test]
    fn same_representation_compares_id_created_on_and_versions_as_a_set() {
        let post = json!({
            "id": "d2",
            "created_on": "2026-12-17T00:00:00Z",
            "versions": [
                {"version_id": "v1", "percentage": 100},
                {"version_id": "v2", "percentage": 0}
            ]
        });
        let reordered = json!({
            "id": "d2",
            "created_on": "2026-12-17T00:00:00Z",
            "versions": [
                {"version_id": "v2", "percentage": 0.0},
                {"version_id": "v1", "percentage": 100.0}
            ]
        });
        assert!(same_representation(&post, &reordered));
        let different_created_on = json!({
            "id": "d2",
            "created_on": "2026-12-17T00:00:00.123Z",
            "versions": post["versions"]
        });
        assert!(!same_representation(&post, &different_created_on));
        let different_id = json!({
            "id": "d3",
            "created_on": "2026-12-17T00:00:00Z",
            "versions": post["versions"]
        });
        assert!(!same_representation(&post, &different_id));
        let different_versions = json!({
            "id": "d2",
            "created_on": "2026-12-17T00:00:00Z",
            "versions": [
                {"version_id": "v1", "percentage": 100},
                {"version_id": "v2", "percentage": 0.01}
            ]
        });
        assert!(!same_representation(&post, &different_versions));
    }

    #[test]
    fn happy_sequence_requests_in_order_names_only_probe_worker_and_records_all_facts() {
        let http = FakeHttp::new(happy_responder(NAME, standard_annotation_result()));
        let token = Secret::new(TOKEN);
        let interrupted = AtomicBool::new(false);
        let mut waits = Vec::new();
        let report = probe_with_wait(
            http.as_ref(),
            &token,
            ACCOUNT,
            NAME,
            &interrupted,
            &mut |delay| waits.push(delay),
        );
        assert!(waits.is_empty());
        assert_eq!(report.exit_code(), 0);
        assert!(report.deleted);
        assert!(!report.delete_failed);

        let requests = http.requests();
        let script_base = format!("{BASE}/accounts/{ACCOUNT}/workers/scripts/{NAME}");
        let session_url = format!("{script_base}/assets-upload-session");
        let asset_upload = format!("{BASE}/accounts/{ACCOUNT}/workers/assets/upload?base64=true");
        let versions_url = format!("{script_base}/versions?bindings_inherit=strict");
        let deployments_url = format!("{script_base}/deployments");
        let subdomain_url = format!("{script_base}/subdomain");
        let expected = vec![
            (Method::Get, script_base.clone()),
            (Method::Put, script_base.clone()),
            (Method::Get, subdomain_url.clone()),
            (Method::Post, subdomain_url.clone()),
            (Method::Get, subdomain_url.clone()),
            (Method::Post, versions_url.clone()),
            (Method::Post, session_url.clone()),
            (Method::Post, asset_upload.clone()),
            (Method::Post, versions_url.clone()),
            (Method::Post, deployments_url.clone()),
            (Method::Get, deployments_url.clone()),
            (Method::Post, deployments_url.clone()),
            (Method::Get, deployments_url.clone()),
            (Method::Get, format!("{script_base}/versions/v2")),
            (Method::Get, deployments_url.clone()),
            (Method::Delete, script_base.clone()),
            (Method::Get, script_base.clone()),
        ];
        assert_eq!(requests.len(), expected.len());
        for (request, (method, url)) in requests.iter().zip(expected.iter()) {
            assert_eq!(request.method, *method, "{}", request.url);
            assert_eq!(&request.url, url);
            assert!(
                !request.url.contains("force=true"),
                "DELETE must not use force=true: {}",
                request.url
            );
            let allowed = request.url.contains(&format!("/workers/scripts/{NAME}"))
                || request.url == asset_upload;
            assert!(allowed, "unexpected URL {}", request.url);
            if !request
                .url
                .starts_with(&format!("{BASE}/accounts/{ACCOUNT}/workers/assets/upload"))
            {
                assert_eq!(
                    header_value(request, "authorization"),
                    Some(format!("Bearer {TOKEN}").as_str()),
                    "{}",
                    request.url
                );
            }
        }
        assert_eq!(requests[requests.len() - 2].method, Method::Delete);
        assert_eq!(requests.last().unwrap().method, Method::Get);

        assert_eq!(
            report.facts.workers_dev_after_create,
            json!({"enabled": true, "previews_enabled": true})
        );
        assert_eq!(
            report.facts.workers_dev_after_disable,
            json!({"enabled": false, "previews_enabled": false})
        );
        assert_eq!(report.facts.zero_percent["accepted"], true);
        assert_eq!(report.facts.assets_session["manifest_entries"], 2);
        assert_eq!(report.facts.assets_session["session_accepted"], true);
        assert_eq!(report.facts.assets_session["bucket_count"], 1);
        assert_eq!(report.facts.assets_session["hashes_asked"], 2);
        assert_eq!(report.facts.assets_session["uploads"], 1);
        assert_eq!(report.facts.assets_session["completion_jwt_returned"], true);
        assert!(report.facts.version_commit_found);
        assert_eq!(
            report.facts.annotations_paths,
            vec![
                "result.metadata.annotations[\"workers/tag\"]".to_owned(),
                "result.metadata.annotations[\"workers/message\"]".to_owned(),
            ]
        );
        assert_eq!(report.facts.percentages, "integer");
        for name in ["deploy_v1", "stage_zero"] {
            let pair = &report.facts.deployments_representations[name];
            assert_eq!(pair["same_representation"], true, "{name}: {pair}");
            assert!(pair["post"].is_object(), "{name}: {pair}");
            assert!(pair["get"].is_object(), "{name}: {pair}");
            assert_eq!(pair["post"]["id"], pair["get"]["id"], "{name}");
        }
        assert_eq!(
            report.facts.missing_script_error_codes["preflight"],
            json!(10007)
        );
        assert_eq!(
            report.facts.missing_script_error_codes["delete_verify"],
            json!(10007)
        );

        let json_line = serde_json::to_string(&report).unwrap();
        let parsed: Value = serde_json::from_str(&json_line).unwrap();
        assert_eq!(parsed["probe"], NAME);
        assert_eq!(parsed["account"], ACCOUNT);
        assert!(parsed["at"].as_str().unwrap().ends_with('Z'));
        assert!(parsed["facts"]["zero_percent"].is_object());
        assert!(parsed["facts"]["annotations_paths"].is_array());
        assert!(parsed["facts"]["version_commit_found"].is_boolean());
        assert!(parsed["facts"]["assets_session"].is_object());
        assert!(parsed["facts"]["workers_dev_after_create"].is_object());
        assert!(parsed["facts"]["workers_dev_after_disable"].is_object());
        assert!(parsed["facts"]["deployments_representations"].is_object());
        assert!(parsed["facts"]["missing_script_error_codes"].is_object());
        assert_eq!(parsed["facts"]["percentages"], "integer");
        assert!(parsed["steps"].is_array());
        assert_eq!(parsed["deleted"], true);
        assert!(parsed.get("fatal").is_none());
        assert!(parsed.get("delete_failed").is_none());

        let mut text = json_line;
        for line in report.human_lines() {
            text.push('\n');
            text.push_str(&line);
        }
        text.push_str(&report.delete_failure_message());
        assert!(!text.contains(TOKEN), "token appeared in output");
    }

    #[test]
    fn zero_percent_refused_is_recorded_and_probe_continues_without_staging() {
        let script_base = format!("{BASE}/accounts/{ACCOUNT}/workers/scripts/{NAME}");
        let deployments_url = format!("{script_base}/deployments");
        let deployments_url_in = deployments_url.clone();
        let mut base = happy_responder(NAME, standard_annotation_result());
        let http = FakeHttp::new(move |request| {
            let url = request.url.as_str();
            if request.method == Method::Post && url == deployments_url_in {
                let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
                let versions = body["versions"].as_array().unwrap();
                let is_zero_stage = versions.iter().any(|version| {
                    version["version_id"] == "v2" && version["percentage"].as_f64() == Some(0.0)
                });
                if is_zero_stage {
                    return (
                        400,
                        json!({
                            "success": false,
                            "errors": [{"code": 10042, "message": format!("zero percent refused for {TOKEN}")}]
                        }),
                    );
                }
                return base(request);
            }
            base(request)
        });
        let token = Secret::new(TOKEN);
        let interrupted = AtomicBool::new(false);
        let mut waits = Vec::new();
        let report = probe_with_wait(
            http.as_ref(),
            &token,
            ACCOUNT,
            NAME,
            &interrupted,
            &mut |delay| waits.push(delay),
        );
        assert!(waits.is_empty());
        assert_eq!(report.exit_code(), 0);
        assert!(report.deleted);
        assert_eq!(report.facts.zero_percent["accepted"], false);
        assert_eq!(report.facts.zero_percent["error"]["code"], 10042);
        assert!(report.facts.zero_percent.get("fallback").is_none());
        let error_text = report.facts.zero_percent["error"]["message"]
            .as_str()
            .unwrap();
        assert!(error_text.contains("[redacted]"), "{error_text}");
        assert!(!error_text.contains(TOKEN), "{error_text}");
        assert_eq!(
            report.facts.deployments_representations["stage_zero"]["same_representation"],
            false
        );
        assert_eq!(
            report.facts.deployments_representations["stage_zero"]["post"]["errors"][0]["code"],
            10042
        );
        let stage_zero_step = report
            .steps
            .iter()
            .find(|step| step.step == "stage_zero")
            .unwrap();
        assert!(!stage_zero_step.ok);
        assert!(
            stage_zero_step
                .detail
                .contains("continuing without staging"),
            "{}",
            stage_zero_step.detail
        );
        assert!(report
            .steps
            .iter()
            .any(|step| step.step == "annotations" && step.ok));
        assert!(report
            .steps
            .iter()
            .any(|step| step.step == "deployments_shape" && step.ok));

        let requests = http.requests();
        let deploy_posts: Vec<&Request> = requests
            .iter()
            .filter(|request| request.method == Method::Post && request.url == deployments_url)
            .collect();
        assert_eq!(deploy_posts.len(), 2, "deploy_v1 and zero stage only");
        for request in deploy_posts {
            let body = serde_json::from_slice::<Value>(request.body.as_deref().unwrap()).unwrap();
            let versions = body["versions"].as_array().unwrap();
            assert!(
                versions.iter().all(|version| {
                    let percentage = version["percentage"].as_f64().unwrap();
                    percentage != 99.99 && percentage != 0.01
                }),
                "probe must not stage at 99.99/0.01: {body}"
            );
        }
        assert!(!requests
            .iter()
            .any(|request| request.url.contains("force=true")));
        assert_eq!(requests[requests.len() - 2].method, Method::Delete);
        assert_eq!(requests.last().unwrap().method, Method::Get);

        let mut text = serde_json::to_string(&report).unwrap();
        for line in report.human_lines() {
            text.push_str(&line);
        }
        assert!(!text.contains(TOKEN));
    }

    #[test]
    fn upload_failure_still_deletes_and_exits_two() {
        let script_base = format!("{BASE}/accounts/{ACCOUNT}/workers/scripts/{NAME}");
        let mut base = happy_responder(NAME, standard_annotation_result());
        let http = FakeHttp::new(move |request| {
            let url = request.url.as_str();
            if request.method == Method::Post && url.ends_with("/assets-upload-session") {
                return (
                    500,
                    json!({"success": false, "errors": [{"code": 10099, "message": "session failed"}]}),
                );
            }
            if request.method == Method::Delete && url == script_base {
                return (200, json!({"success": true, "result": {"id": NAME}}));
            }
            base(request)
        });
        let token = Secret::new(TOKEN);
        let interrupted = AtomicBool::new(false);
        let mut waits = Vec::new();
        let report = probe_with_wait(
            http.as_ref(),
            &token,
            ACCOUNT,
            NAME,
            &interrupted,
            &mut |delay| waits.push(delay),
        );
        assert!(waits.is_empty());
        assert_eq!(report.exit_code(), 2);
        assert!(report.deleted);
        assert!(report
            .steps
            .iter()
            .any(|step| step.step == "upload_v2" && !step.ok));
        assert_eq!(report.steps.last().unwrap().step, "delete");
        assert!(report.steps.last().unwrap().ok);
        assert_eq!(report.facts.assets_session["session_accepted"], false);
        let requests = http.requests();
        assert_eq!(requests[requests.len() - 2].method, Method::Delete);
        assert!(requests
            .last()
            .unwrap()
            .url
            .ends_with(&format!("/workers/scripts/{NAME}")));
        assert!(!requests
            .iter()
            .any(|request| request.url.contains("force=true")));
    }

    #[test]
    fn delete_failure_exits_three_and_names_the_worker_loudly() {
        let script_base = format!("{BASE}/accounts/{ACCOUNT}/workers/scripts/{NAME}");
        let mut base = happy_responder(NAME, standard_annotation_result());
        let mut script_gets = 0usize;
        let http = FakeHttp::new(move |request| {
            let url = request.url.as_str();
            if request.method == Method::Get && url == script_base {
                script_gets += 1;
                if script_gets > 1 {
                    return (200, json!({"success": true, "result": {"id": NAME}}));
                }
            }
            if request.method == Method::Delete && url == script_base {
                return (
                    500,
                    json!({"success": false, "errors": [{"code": 10000, "message": "delete failed"}]}),
                );
            }
            base(request)
        });
        let token = Secret::new(TOKEN);
        let interrupted = AtomicBool::new(false);
        let mut waits = Vec::new();
        let report = probe_with_wait(
            http.as_ref(),
            &token,
            ACCOUNT,
            NAME,
            &interrupted,
            &mut |delay| waits.push(delay),
        );
        assert_eq!(report.exit_code(), 3);
        assert!(!report.deleted);
        assert!(report.delete_failed);
        assert_eq!(
            waits,
            vec![
                Duration::from_secs(1),
                Duration::from_secs(3),
                Duration::from_secs(6),
            ]
        );
        let requests = http.requests();
        let deletes = requests
            .iter()
            .filter(|request| request.method == Method::Delete)
            .count();
        assert_eq!(deletes, 4, "initial DELETE plus three retries");
        let delete_step = report.steps.last().unwrap();
        assert_eq!(delete_step.step, "delete");
        assert!(!delete_step.ok);
        let loud = report.delete_failure_message();
        assert!(loud.contains(NAME), "{loud}");
        assert!(loud.contains("NOT deleted"), "{loud}");
        assert!(loud.contains("delete it by hand"), "{loud}");
        assert!(!loud.contains("force=true"), "{loud}");
        assert!(!loud.contains(TOKEN));
    }

    #[test]
    fn existing_worker_is_refused_before_any_write() {
        let http = FakeHttp::new(|request| {
            assert_eq!(request.method, Method::Get);
            assert!(request.url.ends_with(&format!("/workers/scripts/{NAME}")));
            (
                200,
                json!({"success": true, "result": {"id": NAME, "etag": "x"}}),
            )
        });
        let token = Secret::new(TOKEN);
        let interrupted = AtomicBool::new(false);
        let report = probe(http.as_ref(), &token, ACCOUNT, NAME, &interrupted);
        assert_eq!(report.exit_code(), 2);
        assert!(!report.deleted);
        assert!(!report.delete_failed);
        let requests = http.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, Method::Get);
        assert_eq!(report.steps.len(), 1);
        assert_eq!(report.steps[0].step, "preflight");
        assert!(!report.steps[0].ok);
        assert!(report.steps[0].detail.contains("already exists"));
        assert!(!report.human_lines().join("\n").contains(TOKEN));
    }

    #[test]
    fn interrupt_after_create_stops_facts_but_still_deletes() {
        let script_base = format!("{BASE}/accounts/{ACCOUNT}/workers/scripts/{NAME}");
        let mut base = happy_responder(NAME, standard_annotation_result());
        let interrupt_flag = Arc::new(AtomicBool::new(false));
        let flag = interrupt_flag.clone();
        let http = FakeHttp::new(move |request| {
            if request.method == Method::Put {
                flag.store(true, Ordering::SeqCst);
                return (200, json!({"success": true, "result": {"id": NAME}}));
            }
            if request.method == Method::Delete && request.url == script_base {
                return (200, json!({"success": true, "result": {"id": NAME}}));
            }
            base(request)
        });
        let token = Secret::new(TOKEN);
        let report = probe(http.as_ref(), &token, ACCOUNT, NAME, &interrupt_flag);
        assert_eq!(report.exit_code(), 2);
        assert!(report.deleted);
        assert!(report
            .steps
            .iter()
            .any(|step| step.step == "interrupt" && !step.ok));
        let requests = http.requests();
        assert_eq!(requests[requests.len() - 2].method, Method::Delete);
        assert_eq!(requests.last().unwrap().method, Method::Get);
        assert!(!requests
            .iter()
            .any(|request| request.url.contains("force=true")));
        assert!(!requests
            .iter()
            .any(|request| request.url.ends_with("/deployments")));
    }

    #[test]
    fn fractional_deployment_shape_is_reported_as_fraction() {
        let script_base = format!("{BASE}/accounts/{ACCOUNT}/workers/scripts/{NAME}");
        let deployments_url = format!("{script_base}/deployments");
        let deployments = json!({
            "success": true,
            "result": {"deployments": [{
                "id": "d",
                "created_on": "2026-12-17T00:00:00Z",
                "strategy": "percentage",
                "versions": [
                    {"version_id": "v1", "percentage": 99.99},
                    {"version_id": "v2", "percentage": 0.01}
                ]
            }]}
        });
        let mut base = happy_responder(NAME, standard_annotation_result());
        let deployments_in = deployments_url.clone();
        let http = FakeHttp::new(move |request| {
            if request.method == Method::Get && request.url == deployments_in {
                return (200, deployments.clone());
            }
            base(request)
        });
        let token = Secret::new(TOKEN);
        let interrupted = AtomicBool::new(false);
        let report = probe(http.as_ref(), &token, ACCOUNT, NAME, &interrupted);
        assert_eq!(report.exit_code(), 0);
        assert!(report.deleted);
        assert_eq!(report.facts.percentages, "fraction");
    }

    #[test]
    fn invalid_name_is_refused_without_requests() {
        let http = FakeHttp::new(|_| panic!("no request expected"));
        let token = Secret::new(TOKEN);
        let interrupted = AtomicBool::new(false);
        let report = probe(http.as_ref(), &token, ACCOUNT, "site", &interrupted);
        assert_eq!(report.exit_code(), 2);
        assert!(!report.deleted);
        assert!(http.requests().is_empty());
    }

    // ---- Ported reviewer fake and scenarios ------------------------------------------------

    /// The happy sequence, by index (17 requests after the extra GETs and plain DELETE).
    const STEPS: [&str; 17] = [
        "GET script (preflight)",
        "PUT script (create)",
        "GET subdomain (before disable)",
        "POST subdomain (disable)",
        "GET subdomain (after disable)",
        "POST versions (v1)",
        "POST assets-upload-session",
        "POST assets upload (bucket)",
        "POST versions (v2)",
        "POST deployments (v1 100)",
        "GET deployments (after v1)",
        "POST deployments (v1 100, v2 0)",
        "GET deployments (after zero stage)",
        "GET versions/v2",
        "GET deployments (shape)",
        "DELETE script",
        "GET script (verify)",
    ];

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Fail {
        /// The request never reached Cloudflare (connect refused).
        Transport,
        /// Cloudflare applied the request, but the answer was lost (timeout).
        AppliedThenTimeout,
        /// HTTP 500 with a Cloudflare error envelope.
        Http500,
        /// HTTP 502 with an HTML body.
        NotJson,
        /// The code handling this request panics.
        Panic,
    }

    #[derive(Default)]
    struct State {
        calls: usize,
        exists: bool,
        created_by_someone_else: bool,
        versions: usize,
        deployed: usize,
        subdomain_disabled: bool,
        latest_deployment: Option<Value>,
        log: Vec<(Method, String, Option<Vec<u8>>)>,
    }

    struct FakeCf {
        state: Mutex<State>,
        fail_at: Option<(usize, Fail)>,
        interrupt_at: Option<usize>,
        flag: Arc<AtomicBool>,
        /// Someone else creates the same name between the probe's preflight GET and its PUT.
        foreign_create_before_put: bool,
        /// DELETE answers 404 without deleting the Worker that still exists.
        delete_returns_404_while_exists: bool,
        /// Every DELETE fails transport-level.
        always_fail_delete: bool,
        /// Every GET script after a DELETE attempt fails transport-level.
        always_fail_verify_get: bool,
    }

    fn err(code: i64, message: &str) -> (u16, String) {
        (
            if code == 10007 { 404 } else { 400 },
            json!({"success": false, "errors": [{"code": code, "message": message}]}).to_string(),
        )
    }

    fn ok(result: Value) -> (u16, String) {
        (200, json!({"success": true, "result": result}).to_string())
    }

    impl FakeCf {
        fn new(fail_at: Option<(usize, Fail)>, interrupt_at: Option<usize>) -> Self {
            Self {
                state: Mutex::new(State::default()),
                fail_at,
                interrupt_at,
                flag: Arc::new(AtomicBool::new(false)),
                foreign_create_before_put: false,
                delete_returns_404_while_exists: false,
                always_fail_delete: false,
                always_fail_verify_get: false,
            }
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, State> {
            self.state.lock().unwrap_or_else(|error| error.into_inner())
        }

        /// Cloudflare's behaviour for one request, applied to the world.
        fn apply(&self, request: &Request) -> (u16, String) {
            let script = format!("{BASE}/accounts/{ACCOUNT}/workers/scripts/{NAME}");
            let url = request.url.as_str();
            let mut s = self.lock();
            match (request.method, url) {
                (Method::Get, u) if u == script => {
                    if s.exists {
                        // The real endpoint answers the script content, not JSON.
                        (200, "export default { fetch() {} }".to_owned())
                    } else {
                        err(10007, "This Worker does not exist on your account.")
                    }
                }
                (Method::Put, u) if u == script => {
                    s.exists = true;
                    ok(json!({"id": NAME}))
                }
                (Method::Delete, u) if u == script => {
                    if s.exists {
                        if self.delete_returns_404_while_exists {
                            err(10007, "This Worker does not exist on your account.")
                        } else {
                            s.exists = false;
                            ok(Value::Null)
                        }
                    } else {
                        err(10007, "This Worker does not exist on your account.")
                    }
                }
                (_, u) if !s.exists && u.starts_with(&script) => {
                    err(10007, "This Worker does not exist on your account.")
                }
                (Method::Get, u) if u == format!("{script}/subdomain") => {
                    if s.subdomain_disabled {
                        ok(json!({"enabled": false, "previews_enabled": false}))
                    } else {
                        ok(json!({"enabled": true, "previews_enabled": true}))
                    }
                }
                (Method::Post, u) if u == format!("{script}/subdomain") => {
                    let body: Value =
                        serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
                    assert_eq!(body, json!({"enabled": false, "previews_enabled": false}));
                    s.subdomain_disabled = true;
                    ok(json!({"enabled": false, "previews_enabled": false}))
                }
                (Method::Post, u) if u == format!("{script}/versions?bindings_inherit=strict") => {
                    s.versions += 1;
                    ok(json!({"id": format!("v{}", s.versions)}))
                }
                (Method::Post, u) if u == format!("{script}/assets-upload-session") => {
                    let body: Value =
                        serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
                    let hashes: Vec<Value> = body["manifest"]
                        .as_object()
                        .unwrap()
                        .values()
                        .map(|value| value["hash"].clone())
                        .collect();
                    ok(json!({"jwt": "session-jwt", "buckets": [hashes]}))
                }
                (Method::Post, u)
                    if u == format!(
                        "{BASE}/accounts/{ACCOUNT}/workers/assets/upload?base64=true"
                    ) =>
                {
                    (
                        201,
                        json!({"success": true, "result": {"jwt": "completion-jwt"}}).to_string(),
                    )
                }
                (Method::Post, u) if u == format!("{script}/deployments") => {
                    let body: Value =
                        serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
                    s.deployed += 1;
                    let deployment = json!({
                        "id": format!("dep{}", s.deployed),
                        "created_on": "2026-12-17T00:00:00Z",
                        "strategy": "percentage",
                        "versions": normalize_versions(&body["versions"]),
                    });
                    s.latest_deployment = Some(deployment.clone());
                    ok(deployment)
                }
                (Method::Get, u) if u == format!("{script}/deployments") => {
                    let deployments: Vec<Value> = s.latest_deployment.iter().cloned().collect();
                    ok(json!({"deployments": deployments}))
                }
                (Method::Get, u) if u.starts_with(&format!("{script}/versions/")) => ok(json!({
                    "id": "v2",
                    "metadata": {"annotations": {"workers/tag": "probe", "workers/message": format!("probe {NAME}")}}
                })),
                _ => (
                    404,
                    json!({"success": false, "errors": [{"code": 7003, "message": "No route"}]})
                        .to_string(),
                ),
            }
        }
    }

    impl Http for FakeCf {
        fn send(&self, request: &Request) -> cidf::Result<Response> {
            let index = {
                let mut s = self.lock();
                s.log
                    .push((request.method, request.url.clone(), request.body.clone()));
                let index = s.calls;
                s.calls += 1;
                index
            };
            if self.interrupt_at == Some(index) {
                self.flag.store(true, Ordering::SeqCst);
            }
            if self.foreign_create_before_put && request.method == Method::Put {
                let mut s = self.lock();
                s.exists = true;
                s.created_by_someone_else = true;
            }
            let script_url = format!("{BASE}/accounts/{ACCOUNT}/workers/scripts/{NAME}");
            let transport_error = || cidf::Error::Transport {
                kind: TransportKind::Connect,
                detail: "connection refused".into(),
            };
            if self.always_fail_delete && request.method == Method::Delete {
                return Err(transport_error());
            }
            if self.always_fail_verify_get
                && request.method == Method::Get
                && request.url == script_url
                && self
                    .lock()
                    .log
                    .iter()
                    .any(|(method, _, _)| *method == Method::Delete)
            {
                return Err(transport_error());
            }
            let respond = |(status, body): (u16, String)| Response {
                status,
                headers: vec![("content-type".into(), "application/json".into())],
                body: body.into_bytes(),
                url: request.url.clone(),
            };
            match self.fail_at {
                Some((at, mode)) if at == index => match mode {
                    Fail::Transport => Err(transport_error()),
                    Fail::AppliedThenTimeout => {
                        let _ = self.apply(request);
                        Err(cidf::Error::Transport {
                            kind: TransportKind::Timeout,
                            detail: "timed out".into(),
                        })
                    }
                    Fail::Http500 => Ok(respond((
                        500,
                        json!({"success": false, "errors": [{"code": 10013, "message": "internal"}]})
                            .to_string(),
                    ))),
                    Fail::NotJson => Ok(respond((502, "<html>bad gateway</html>".into()))),
                    Fail::Panic => panic!("review: simulated panic at request {index}"),
                },
                _ => Ok(respond(self.apply(request))),
            }
        }
    }

    struct ReviewOutcome {
        exists_at_end: bool,
        exit: u8,
        delete_failed: bool,
        deleted: bool,
        calls: usize,
        output: String,
        log: Vec<(Method, String, Option<Vec<u8>>)>,
        waits: Vec<Duration>,
    }

    fn run_review(fake: &FakeCf) -> ReviewOutcome {
        let token = Secret::new(TOKEN);
        let mut waits = Vec::new();
        let report = probe_with_wait(fake, &token, ACCOUNT, NAME, &fake.flag, &mut |delay| {
            waits.push(delay)
        });
        let s = fake.lock();
        let mut output = serde_json::to_string(&report).unwrap();
        output.push('\n');
        output.push_str(&report.human_lines().join("\n"));
        output.push('\n');
        output.push_str(&report.delete_failure_message());
        ReviewOutcome {
            exists_at_end: s.exists,
            exit: report.exit_code(),
            delete_failed: report.delete_failed,
            deleted: report.deleted,
            calls: s.calls,
            output,
            log: s.log.clone(),
            waits,
        }
    }

    fn assert_never_touches_anything_else(outcome: &ReviewOutcome, label: &str) {
        let script = format!("{BASE}/accounts/{ACCOUNT}/workers/scripts/{NAME}");
        let upload = format!("{BASE}/accounts/{ACCOUNT}/workers/assets/upload?base64=true");
        for (method, url, body) in &outcome.log {
            let allowed = url == &script
                || url.starts_with(&format!("{script}/"))
                || url.starts_with(&format!("{script}?"))
                || url == &upload;
            assert!(
                allowed,
                "{label}: request outside the scratch Worker: {method:?} {url}"
            );
            assert!(
                !url.contains("force=true"),
                "{label}: force delete used: {url}"
            );
            assert!(
                !url.contains("/routes") && !url.contains("/domains"),
                "{label}: {url}"
            );
            if url.ends_with("/subdomain") && *method == Method::Post {
                let value: Value = serde_json::from_slice(body.as_deref().unwrap()).unwrap();
                assert_eq!(
                    value,
                    json!({"enabled": false, "previews_enabled": false}),
                    "{label}"
                );
            }
        }
        assert!(!outcome.output.contains(TOKEN), "{label}: token in output");
    }

    /// The dangerous direction: the Worker is left behind and the report does not say so. The other
    /// direction (the report says "not deleted" although it is gone) is a false alarm and is returned.
    fn assert_invariant(outcome: &ReviewOutcome, label: &str) -> bool {
        assert!(
            !outcome.exists_at_end || outcome.delete_failed,
            "{label}: Worker left behind silently (exit {}, deleted {}, calls {})",
            outcome.exit,
            outcome.deleted,
            outcome.calls
        );
        if outcome.exists_at_end {
            assert_eq!(outcome.exit, 3, "{label}: leftover must exit 3 loud");
        }
        assert_never_touches_anything_else(outcome, label);
        !outcome.exists_at_end && outcome.delete_failed
    }

    /// Run the probe, catching a panic that escapes it.
    fn run_catching(fake: &FakeCf) -> Result<ReviewOutcome, String> {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_review(fake)));
        result.map_err(|_| {
            let s = fake.lock();
            format!(
                "PANIC ESCAPED probe(): no report, no JSON line, no loud message; Worker exists at end: {}",
                s.exists
            )
        })
    }

    #[test]
    fn reviewer_happy_path_deletes() {
        let fake = FakeCf::new(None, None);
        let outcome = run_review(&fake);
        assert_eq!(outcome.calls, STEPS.len(), "happy sequence length");
        assert!(!outcome.exists_at_end);
        assert_eq!(outcome.exit, 0);
        assert!(outcome.waits.is_empty());
        assert_invariant(&outcome, "happy");
    }

    #[test]
    fn reviewer_every_failure_at_every_step_leaves_nothing_or_says_so() {
        let mut table = Vec::new();
        for (index, step) in STEPS.iter().enumerate() {
            for mode in [
                Fail::Transport,
                Fail::AppliedThenTimeout,
                Fail::Http500,
                Fail::NotJson,
                Fail::Panic,
            ] {
                let fake = FakeCf::new(Some((index, mode)), None);
                let label = format!("fail {mode:?} at #{index} {step}");
                match run_catching(&fake) {
                    Ok(outcome) => {
                        let false_alarm = assert_invariant(&outcome, &label);
                        table.push(format!(
                            "{label}: exit {} exists_at_end {} delete_failed {}{}",
                            outcome.exit,
                            outcome.exists_at_end,
                            outcome.delete_failed,
                            if false_alarm { "  (false alarm)" } else { "" }
                        ));
                    }
                    Err(message) => table.push(format!("{label}: {message}")),
                }
            }
        }
        eprintln!("{}", table.join("\n"));
    }

    #[test]
    fn reviewer_interrupt_at_every_step_leaves_nothing() {
        let mut table = Vec::new();
        for (index, step) in STEPS.iter().enumerate() {
            let fake = FakeCf::new(None, Some(index));
            let outcome = run_review(&fake);
            let label = format!("interrupt at #{index} {step}");
            assert_invariant(&outcome, &label);
            assert!(
                !outcome.exists_at_end,
                "{label}: an interrupt must never leave the Worker"
            );
            table.push(format!(
                "{label}: exit {} calls {} exists_at_end {}",
                outcome.exit, outcome.calls, outcome.exists_at_end
            ));
        }
        eprintln!("{}", table.join("\n"));
    }

    #[test]
    fn reviewer_interrupt_combined_with_failure_at_every_step() {
        for (index, step) in STEPS.iter().enumerate() {
            for mode in [Fail::Transport, Fail::AppliedThenTimeout, Fail::Http500] {
                let fake = FakeCf::new(Some((index, mode)), Some(index));
                let outcome = run_review(&fake);
                let label = format!("interrupt+{mode:?} at #{index} {step}");
                if assert_invariant(&outcome, &label) {
                    eprintln!("{label}: false alarm (gone, but reported as not deleted)");
                }
            }
        }
    }

    #[test]
    fn interrupt_inside_upload_v2_stops_between_requests() {
        for (index, label) in [
            (6usize, "session"),
            (7usize, "bucket upload"),
            (8usize, "version upload"),
        ] {
            let fake = FakeCf::new(None, Some(index));
            let outcome = run_review(&fake);
            let step_label = format!("interrupt at upload_v2 {label} (#{index})");
            assert_invariant(&outcome, &step_label);
            assert!(!outcome.exists_at_end, "{step_label}");
            let version_posts = outcome
                .log
                .iter()
                .filter(|(method, url, _)| {
                    *method == Method::Post && url.ends_with("/versions?bindings_inherit=strict")
                })
                .count();
            let bucket_posts = outcome
                .log
                .iter()
                .filter(|(method, url, _)| {
                    *method == Method::Post && url.contains("/workers/assets/upload")
                })
                .count();
            match label {
                "session" => {
                    assert_eq!(version_posts, 1, "v2 version request must not be sent");
                    assert_eq!(bucket_posts, 0, "bucket upload must not be sent");
                }
                "bucket upload" => {
                    assert_eq!(version_posts, 1, "v2 version request must not be sent");
                    assert_eq!(bucket_posts, 1);
                }
                "version upload" => {
                    assert_eq!(version_posts, 2);
                    assert!(
                        !outcome
                            .log
                            .iter()
                            .any(|(method, url, _)| *method == Method::Post
                                && url.ends_with("/deployments")),
                        "deploy must not follow an interrupt during upload_v2"
                    );
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn delete_is_retried_after_a_transient_failure() {
        let fake = FakeCf::new(Some((15, Fail::Transport)), None);
        let outcome = run_review(&fake);
        assert!(!outcome.exists_at_end);
        assert_eq!(outcome.exit, 0);
        let deletes = outcome
            .log
            .iter()
            .filter(|(method, _, _)| *method == Method::Delete)
            .count();
        assert_eq!(deletes, 2, "one failed DELETE, one successful retry");
        assert_eq!(outcome.waits, vec![Duration::from_secs(1)]);
        assert_invariant(&outcome, "delete transient");
    }

    #[test]
    fn delete_retries_three_times_then_reports_loudly() {
        let mut fake = FakeCf::new(None, None);
        fake.always_fail_delete = true;
        let outcome = run_review(&fake);
        assert!(outcome.exists_at_end);
        assert_eq!(outcome.exit, 3);
        assert!(outcome.delete_failed);
        let deletes = outcome
            .log
            .iter()
            .filter(|(method, _, _)| *method == Method::Delete)
            .count();
        assert_eq!(deletes, 4, "initial DELETE plus three retries");
        assert_eq!(
            outcome.waits,
            vec![
                Duration::from_secs(1),
                Duration::from_secs(3),
                Duration::from_secs(6),
            ]
        );
        assert!(outcome.output.contains("NOT deleted"));
        assert!(outcome.output.contains("delete it by hand"));
        assert!(!outcome.output.contains("force=true"));
        assert_invariant(&outcome, "delete always fails");
    }

    #[test]
    fn verify_get_failure_is_retried_and_not_a_false_alarm() {
        let fake = FakeCf::new(Some((16, Fail::Transport)), None);
        let outcome = run_review(&fake);
        assert!(!outcome.exists_at_end);
        assert_eq!(outcome.exit, 0);
        assert!(outcome.deleted);
        assert!(!outcome.delete_failed);
        assert_eq!(outcome.waits, vec![Duration::from_secs(1)]);
        assert_invariant(&outcome, "verify get transient");
    }

    #[test]
    fn verify_get_failure_after_all_retries_is_loud() {
        let mut fake = FakeCf::new(None, None);
        fake.always_fail_verify_get = true;
        let outcome = run_review(&fake);
        assert!(!outcome.exists_at_end);
        assert_eq!(outcome.exit, 3);
        assert!(outcome.delete_failed);
        assert_eq!(
            outcome.waits,
            vec![
                Duration::from_secs(1),
                Duration::from_secs(3),
                Duration::from_secs(6),
            ]
        );
        let gets = outcome
            .log
            .iter()
            .filter(|(method, url, _)| {
                *method == Method::Get && url.ends_with(&format!("/scripts/{NAME}"))
            })
            .count();
        assert_eq!(gets, 5, "preflight plus four verify GETs");
        assert!(outcome.output.contains("NOT deleted"));
    }

    #[test]
    fn delete_404_counts_deleted_only_when_verify_get_also_answers_404() {
        let mut fake = FakeCf::new(None, None);
        fake.delete_returns_404_while_exists = true;
        let outcome = run_review(&fake);
        assert!(outcome.exists_at_end);
        assert_eq!(outcome.exit, 3);
        assert!(outcome.delete_failed);
        assert!(!outcome.deleted);
        let deletes = outcome
            .log
            .iter()
            .filter(|(method, _, _)| *method == Method::Delete)
            .count();
        assert_eq!(deletes, 1, "a 404 DELETE is not retried");
        assert!(outcome.output.contains("NOT deleted"));
        assert_invariant(&outcome, "delete 404 but worker exists");

        let fake = FakeCf::new(Some((15, Fail::AppliedThenTimeout)), None);
        let outcome = run_review(&fake);
        assert!(!outcome.exists_at_end);
        assert_eq!(outcome.exit, 0);
        assert!(outcome.deleted);
        assert!(!outcome.delete_failed);
        assert_invariant(&outcome, "delete applied then timeout");
    }

    #[test]
    fn name_race_deletes_plain_without_force() {
        let mut fake = FakeCf::new(None, None);
        fake.foreign_create_before_put = true;
        let outcome = run_review(&fake);
        let s = fake.lock();
        assert!(s.created_by_someone_else);
        assert!(
            outcome
                .log
                .iter()
                .any(|(method, _, _)| *method == Method::Put),
            "the probe PUT over the foreign Worker"
        );
        let script = format!("{BASE}/accounts/{ACCOUNT}/workers/scripts/{NAME}");
        assert!(
            outcome
                .log
                .iter()
                .any(|(method, url, _)| *method == Method::Delete && url == &script),
            "the probe deleted the foreign Worker with a plain DELETE"
        );
        assert!(
            !outcome
                .log
                .iter()
                .any(|(_, url, _)| url.contains("force=true")),
            "force=true must never be used"
        );
        assert!(!outcome.output.contains("force=true"));
    }
}
