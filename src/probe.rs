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
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const BASE: &str = "https://api.cloudflare.com/client/v4";
const PROBE_PREFIX: &str = "cidd-probe-";
const COMPATIBILITY_DATE: &str = "2026-12-01";
const MODULE_V0: &str = "export default { fetch() { return new Response(\"probe v0\"); } };";
const MODULE_V1: &str = "export default { fetch() { return new Response(\"probe v1\"); } };";
const MODULE_V2: &str = "export default { fetch() { return new Response(\"probe v2\"); } };";
const ASSETS_HTML: &str = "<!doctype html><title>cidd probe</title><p>probe</p>";
const ASSETS_RELEASE: &str = "cidd probe assets\n";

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
    pub workers_dev_after_create: Value,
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
             DELETE {BASE}/accounts/{}/workers/scripts/{}?force=true",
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
    let mut runner = Runner {
        http,
        token,
        account,
        name,
        interrupted,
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
        runner.delete_worker();
    }
    runner.report.fatal = runner.fatal;
    runner.report
}

struct Runner<'a> {
    http: &'a dyn Http,
    token: &'a Secret,
    account: &'a str,
    name: &'a str,
    interrupted: &'a AtomicBool,
    report: ProbeReport,
    must_delete: bool,
    fatal: bool,
    stopped: bool,
    v1: Option<String>,
    v2: Option<String>,
}

impl Runner<'_> {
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
            self.record(
                "preflight",
                true,
                format!("Worker {:?} does not exist (HTTP 404)", self.name),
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
            self.record(
                "preflight",
                true,
                format!("Worker {:?} does not exist (Cloudflare 10007)", self.name),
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
        form.field(
            "metadata",
            br#"{"main_module":"index.js","compatibility_date":"2026-12-01"}"#,
        );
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

    fn no_subdomain(&mut self) -> bool {
        let url = self.script_url("/subdomain");
        let body = json!({"enabled": false, "previews_enabled": false});
        let request = self.request(Method::Post, url.clone()).json(&body);
        let mut post_ok = true;
        let mut post_detail = String::new();
        match self.http.send(&request) {
            Ok(answer) => match parse_json(&answer, self.token) {
                Ok(value) => {
                    if let Some((code, message)) =
                        cloudflare_error(&value, answer.status, self.token)
                    {
                        post_ok = false;
                        post_detail = format!("POST refused: cloudflare error {code}: {message}");
                    }
                }
                Err(error) => {
                    post_ok = false;
                    post_detail = format!("POST answer: {error}");
                }
            },
            Err(error) => {
                post_ok = false;
                post_detail = format!("POST failed: {}", self.token.redact(&error.to_string()));
            }
        }

        let get_request = self.request(Method::Get, url);
        let mut get_ok = true;
        let mut state = Value::Null;
        let get_detail = match self.http.send(&get_request) {
            Ok(answer) => match parse_json(&answer, self.token) {
                Ok(value) => {
                    if let Some((code, message)) =
                        cloudflare_error(&value, answer.status, self.token)
                    {
                        get_ok = false;
                        let mut fallback = value;
                        redact_value(&mut fallback, self.token);
                        state = fallback;
                        format!("GET refused: cloudflare error {code}: {message}")
                    } else {
                        state = value
                            .get("result")
                            .cloned()
                            .unwrap_or_else(|| value.clone());
                        redact_value(&mut state, self.token);
                        format!("GET result {state}")
                    }
                }
                Err(error) => {
                    get_ok = false;
                    format!("GET answer: {error}")
                }
            },
            Err(error) => {
                get_ok = false;
                format!("GET failed: {}", self.token.redact(&error.to_string()))
            }
        };
        if get_ok {
            self.report.facts.workers_dev_after_create = state;
        }
        let ok = post_ok && get_ok;
        let detail = if post_ok {
            format!("POST disabled workers.dev and preview URLs; {get_detail}")
        } else if get_detail.is_empty() {
            post_detail
        } else {
            format!("{post_detail}; {get_detail}")
        };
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
            state: capture_state.clone(),
        };
        let result = crate::upload::upload_version(&capture, self.token, &req);
        let session = capture_state.lock().unwrap();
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

    fn deploy_v1(&mut self) -> bool {
        let v1 = match &self.v1 {
            Some(v1) => v1.clone(),
            None => return false,
        };
        let message = self.probe_message();
        match self.post_deploy(&[(v1, 100.0)], &message) {
            Ok(DeployAnswer::Accepted(result)) => {
                let id = result.get("id").and_then(Value::as_str).unwrap_or("?");
                self.record(
                    "deploy_v1",
                    true,
                    format!("deployed [v1 100] (deployment {id})"),
                );
                true
            }
            Ok(DeployAnswer::Refused { code, message }) => {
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
        let zero_versions = vec![(v1.clone(), 100.0), (v2.clone(), 0.0)];
        let zero_requested = requested_json(&zero_versions);
        match self.post_deploy(&zero_versions, &message) {
            Ok(DeployAnswer::Accepted(_)) => {
                self.report.facts.zero_percent = json!({
                    "requested": zero_requested,
                    "accepted": true,
                    "error": null,
                });
                self.record("stage_zero", true, "accepted [v1 100, v2 0]");
            }
            Ok(DeployAnswer::Refused {
                code,
                message: error,
            }) => {
                self.report.facts.zero_percent = json!({
                    "requested": zero_requested,
                    "accepted": false,
                    "error": {"code": code, "message": error},
                });
                self.record(
                    "stage_zero",
                    false,
                    format!("refused [v1 100, v2 0]: cloudflare error {code}: {error}"),
                );
                if self.interrupted() {
                    return;
                }
                let fallback_versions = vec![(v1, 99.99), (v2, 0.01)];
                let fallback_requested = requested_json(&fallback_versions);
                match self.post_deploy(&fallback_versions, &message) {
                    Ok(DeployAnswer::Accepted(_)) => {
                        self.report.facts.zero_percent["fallback"] = json!({
                            "requested": fallback_requested,
                            "accepted": true,
                            "error": null,
                        });
                        self.record("stage_fallback", true, "accepted [v1 99.99, v2 0.01]");
                    }
                    Ok(DeployAnswer::Refused {
                        code,
                        message: error,
                    }) => {
                        self.report.facts.zero_percent["fallback"] = json!({
                            "requested": fallback_requested,
                            "accepted": false,
                            "error": {"code": code, "message": error},
                        });
                        self.record(
                            "stage_fallback",
                            false,
                            format!(
                                "refused [v1 99.99, v2 0.01]: cloudflare error {code}: {error}"
                            ),
                        );
                    }
                    Err(error) => {
                        self.report.facts.zero_percent["fallback"] = json!({
                            "requested": fallback_requested,
                            "accepted": false,
                            "error": {"code": 0, "message": error},
                        });
                        self.record("stage_fallback", false, error);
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

    fn delete_worker(&mut self) {
        let url = self.script_url("?force=true");
        let request = self.request(Method::Delete, url);
        let delete_detail = match self.http.send(&request) {
            Ok(answer) => match parse_json(&answer, self.token) {
                Ok(value) => match cloudflare_error(&value, answer.status, self.token) {
                    Some((code, message)) => {
                        format!(
                            "DELETE HTTP {}: cloudflare error {code}: {message}",
                            answer.status
                        )
                    }
                    None => format!("DELETE HTTP {}", answer.status),
                },
                Err(_) if answer.status == 404 => "DELETE HTTP 404".to_owned(),
                Err(error) => format!("DELETE HTTP {}: {error}", answer.status),
            },
            Err(error) => format!("DELETE failed: {}", self.token.redact(&error.to_string())),
        };

        let verify_url = self.script_url("");
        let get_request = self.request(Method::Get, verify_url);
        let (deleted, get_detail) = match self.http.send(&get_request) {
            Ok(answer) if answer.status == 404 => (true, "GET answered HTTP 404 (gone)".to_owned()),
            Ok(answer) => {
                let detail = match parse_json(&answer, self.token) {
                    Ok(value) => match cloudflare_error(&value, answer.status, self.token) {
                        Some((code, message)) => format!(
                            "GET answered HTTP {} (still exists): cloudflare error {code}: {message}",
                            answer.status
                        ),
                        None => format!("GET answered HTTP {} (still exists)", answer.status),
                    },
                    Err(error) => format!(
                        "GET answered HTTP {} (still exists): {error}",
                        answer.status
                    ),
                };
                (false, detail)
            }
            Err(error) => (
                false,
                format!("GET failed: {}", self.token.redact(&error.to_string())),
            ),
        };
        self.record("delete", deleted, format!("{delete_detail}; {get_detail}"));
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
    state: Arc<Mutex<CaptureState>>,
}

impl Http for CaptureHttp<'_> {
    fn send(&self, request: &Request) -> cidf::Result<Response> {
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
            self.seen.lock().unwrap().clone()
        }
    }

    impl Http for FakeHttp {
        fn send(&self, request: &Request) -> cidf::Result<Response> {
            self.seen.lock().unwrap().push(request.clone());
            self.calls.fetch_add(1, Ordering::SeqCst);
            let (status, value) = (self.responder.lock().unwrap())(request);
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

    fn happy_responder(
        script_name: &'static str,
        annotation_result: Value,
        deployments_result: Value,
    ) -> impl FnMut(&Request) -> (u16, Value) + Send + 'static {
        let script_base = format!("{BASE}/accounts/{ACCOUNT}/workers/scripts/{script_name}");
        let script_subdomain = format!("{script_base}/subdomain");
        let script_versions = format!("{script_base}/versions?bindings_inherit=strict");
        let session_url = format!("{script_base}/assets-upload-session");
        let versions_prefix = format!("{script_base}/versions/");
        let deployments_url = format!("{script_base}/deployments");
        let delete_url = format!("{script_base}?force=true");
        let asset_upload_url =
            format!("{BASE}/accounts/{ACCOUNT}/workers/assets/upload?base64=true");
        let mut version_count = 0usize;
        let mut deployed = 0usize;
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
                return (200, json!({"success": true, "result": {"enabled": false}}));
            }
            if request.method == Method::Get && url == script_subdomain {
                return (
                    200,
                    json!({"success": true, "result": {"enabled": false, "previews_enabled": false}}),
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
                return (
                    200,
                    json!({"success": true, "result": {"id": format!("d{deployed}"), "strategy": "percentage"}}),
                );
            }
            if request.method == Method::Get && url.starts_with(&versions_prefix) {
                return (200, json!({"success": true, "result": annotation_result}));
            }
            if request.method == Method::Get && url == deployments_url {
                return (200, deployments_result.clone());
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

    fn standard_deployments_result() -> Value {
        json!({
            "success": true,
            "result": {"deployments": [{
                "id": "d2",
                "created_on": "2026-12-17T00:00:00Z",
                "strategy": "percentage",
                "versions": [
                    {"version_id": "v1", "percentage": 100},
                    {"version_id": "v2", "percentage": 0}
                ]
            }]}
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
    fn happy_sequence_requests_in_order_names_only_probe_worker_and_records_all_facts() {
        let http = FakeHttp::new(happy_responder(
            NAME,
            standard_annotation_result(),
            standard_deployments_result(),
        ));
        let token = Secret::new(TOKEN);
        let interrupted = AtomicBool::new(false);
        let report = probe(http.as_ref(), &token, ACCOUNT, NAME, &interrupted);
        assert_eq!(report.exit_code(), 0);
        assert!(report.deleted);
        assert!(!report.delete_failed);

        let requests = http.requests();
        let script_base = format!("{BASE}/accounts/{ACCOUNT}/workers/scripts/{NAME}");
        let session_url = format!("{script_base}/assets-upload-session");
        let asset_upload = format!("{BASE}/accounts/{ACCOUNT}/workers/assets/upload?base64=true");
        let versions_url = format!("{script_base}/versions?bindings_inherit=strict");
        let deployments_url = format!("{script_base}/deployments");
        let expected = vec![
            (Method::Get, script_base.clone()),
            (Method::Put, script_base.clone()),
            (Method::Post, format!("{script_base}/subdomain")),
            (Method::Get, format!("{script_base}/subdomain")),
            (Method::Post, versions_url.clone()),
            (Method::Post, session_url.clone()),
            (Method::Post, asset_upload.clone()),
            (Method::Post, versions_url.clone()),
            (Method::Post, deployments_url.clone()),
            (Method::Post, deployments_url.clone()),
            (Method::Get, format!("{script_base}/versions/v2")),
            (Method::Get, deployments_url.clone()),
            (Method::Delete, format!("{script_base}?force=true")),
            (Method::Get, script_base.clone()),
        ];
        assert_eq!(requests.len(), expected.len());
        for (request, (method, url)) in requests.iter().zip(expected.iter()) {
            assert_eq!(request.method, *method, "{}", request.url);
            assert_eq!(&request.url, url);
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
        assert!(!text.contains(TOKEN), "token appeared in output");
    }

    #[test]
    fn zero_percent_refused_falls_back_to_fraction_and_still_deletes_with_exit_zero() {
        let script_base = format!("{BASE}/accounts/{ACCOUNT}/workers/scripts/{NAME}");
        let deployments_url = format!("{script_base}/deployments");
        let deployments_url_in = deployments_url.clone();
        let mut base = happy_responder(
            NAME,
            standard_annotation_result(),
            standard_deployments_result(),
        );
        let mut version_count = 0usize;
        let mut script_gets = 0usize;
        let http = FakeHttp::new(move |request| {
            let url = request.url.as_str();
            if request.method == Method::Get && url == script_base {
                script_gets += 1;
                if script_gets == 1 {
                    return not_found();
                }
            }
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
                return (
                    200,
                    json!({"success": true, "result": {"id": "dep", "strategy": "percentage"}}),
                );
            }
            if request.method == Method::Post
                && url == format!("{script_base}/versions?bindings_inherit=strict")
            {
                version_count += 1;
                return (
                    200,
                    json!({"success": true, "result": {"id": format!("v{version_count}")}}),
                );
            }
            if request.method == Method::Post && url.ends_with("/assets-upload-session") {
                let hashes = manifest_hashes(request);
                return (
                    200,
                    json!({"success": true, "result": {"jwt": "session-jwt", "buckets": [hashes]}}),
                );
            }
            if request.method == Method::Post && url.contains("/workers/assets/upload") {
                return (
                    200,
                    json!({"success": true, "result": {"jwt": "completion-jwt"}}),
                );
            }
            if request.method == Method::Delete && url == format!("{script_base}?force=true") {
                return (200, json!({"success": true, "result": {"id": NAME}}));
            }
            base(request)
        });
        let token = Secret::new(TOKEN);
        let interrupted = AtomicBool::new(false);
        let report = probe(http.as_ref(), &token, ACCOUNT, NAME, &interrupted);
        assert_eq!(report.exit_code(), 0);
        assert!(report.deleted);
        assert_eq!(report.facts.zero_percent["accepted"], false);
        assert_eq!(report.facts.zero_percent["error"]["code"], 10042);
        let error_text = report.facts.zero_percent["error"]["message"]
            .as_str()
            .unwrap();
        assert!(error_text.contains("[redacted]"), "{error_text}");
        assert!(!error_text.contains(TOKEN), "{error_text}");
        assert_eq!(report.facts.zero_percent["fallback"]["accepted"], true);
        assert_eq!(
            report.facts.zero_percent["fallback"]["requested"][1]["percentage"],
            json!(0.01)
        );

        let requests = http.requests();
        let deploy_posts: Vec<&Request> = requests
            .iter()
            .filter(|request| request.method == Method::Post && request.url == deployments_url)
            .collect();
        assert_eq!(deploy_posts.len(), 3, "deploy_v1, zero stage, fallback");
        let fallback_body: Value =
            serde_json::from_slice(deploy_posts[2].body.as_deref().unwrap()).unwrap();
        assert_eq!(fallback_body["versions"][0]["percentage"], json!(99.99));
        assert_eq!(fallback_body["versions"][1]["percentage"], json!(0.01));
        assert_eq!(requests.last().unwrap().method, Method::Get);
        assert_eq!(
            requests[requests.len() - 2].method,
            Method::Delete,
            "delete is second to last, then verify GET"
        );

        let mut text = serde_json::to_string(&report).unwrap();
        for line in report.human_lines() {
            text.push_str(&line);
        }
        assert!(!text.contains(TOKEN));
    }

    #[test]
    fn upload_failure_still_deletes_and_exits_two() {
        let script_base = format!("{BASE}/accounts/{ACCOUNT}/workers/scripts/{NAME}");
        let mut base = happy_responder(
            NAME,
            standard_annotation_result(),
            standard_deployments_result(),
        );
        let http = FakeHttp::new(move |request| {
            let url = request.url.as_str();
            if request.method == Method::Post && url.ends_with("/assets-upload-session") {
                return (
                    500,
                    json!({"success": false, "errors": [{"code": 10099, "message": "session failed"}]}),
                );
            }
            if request.method == Method::Delete && url == format!("{script_base}?force=true") {
                return (200, json!({"success": true, "result": {"id": NAME}}));
            }
            base(request)
        });
        let token = Secret::new(TOKEN);
        let interrupted = AtomicBool::new(false);
        let report = probe(http.as_ref(), &token, ACCOUNT, NAME, &interrupted);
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
    }

    #[test]
    fn delete_failure_exits_three_and_names_the_worker_loudly() {
        let script_base = format!("{BASE}/accounts/{ACCOUNT}/workers/scripts/{NAME}");
        let mut base = happy_responder(
            NAME,
            standard_annotation_result(),
            standard_deployments_result(),
        );
        let mut script_gets = 0usize;
        let delete_url = format!("{script_base}?force=true");
        let http = FakeHttp::new(move |request| {
            let url = request.url.as_str();
            if request.method == Method::Get && url == script_base {
                script_gets += 1;
                if script_gets > 1 {
                    return (200, json!({"success": true, "result": {"id": NAME}}));
                }
            }
            if request.method == Method::Delete && url == delete_url {
                return (
                    500,
                    json!({"success": false, "errors": [{"code": 10000, "message": "delete failed"}]}),
                );
            }
            base(request)
        });
        let token = Secret::new(TOKEN);
        let interrupted = AtomicBool::new(false);
        let report = probe(http.as_ref(), &token, ACCOUNT, NAME, &interrupted);
        assert_eq!(report.exit_code(), 3);
        assert!(!report.deleted);
        assert!(report.delete_failed);
        let delete_step = report.steps.last().unwrap();
        assert_eq!(delete_step.step, "delete");
        assert!(!delete_step.ok);
        let loud = report.delete_failure_message();
        assert!(loud.contains(NAME), "{loud}");
        assert!(loud.contains("NOT deleted"), "{loud}");
        assert!(loud.contains("delete it by hand"), "{loud}");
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
        use std::sync::atomic::AtomicBool as AtomicBoolAlias;
        let script_base = format!("{BASE}/accounts/{ACCOUNT}/workers/scripts/{NAME}");
        let mut base = happy_responder(
            NAME,
            standard_annotation_result(),
            standard_deployments_result(),
        );
        let interrupt_flag = Arc::new(AtomicBoolAlias::new(false));
        let flag = interrupt_flag.clone();
        let http = FakeHttp::new(move |request| {
            if request.method == Method::Put {
                flag.store(true, Ordering::SeqCst);
                return (200, json!({"success": true, "result": {"id": NAME}}));
            }
            if request.method == Method::Delete
                && request.url == format!("{script_base}?force=true")
            {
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
        assert!(!http
            .requests()
            .iter()
            .any(|request| request.url.ends_with("/deployments")));
    }

    #[test]
    fn fractional_deployment_shape_is_reported_as_fraction() {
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
        let http = FakeHttp::new(happy_responder(
            NAME,
            standard_annotation_result(),
            deployments,
        ));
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
}
