//! `nixdeploy ci-gate`: nothing is published for a commit CI has not passed (the port of the publication
//! helper `ci-gate.sh`).
//!
//! The answers come from the forge's commit statuses and, for a verdict that posts no status (a
//! dispatched run), from its Actions runs. Settings are the environment variables of the shell helper,
//! with one difference: `FLEET_CI_GATE_API`, the repository's API address
//! (`https://git.example.org/api/v1/repos/org/repo`), has no built-in value. A value that is not a
//! number where one is needed is an error.

use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const USAGE: &str = "usage: nixdeploy ci-gate <commit|also|all|render-state|render-skips-ci|newer-green> <commit id>

  commit           wait until the status context of the run has passed (0), failed or timed out (1)
  also             the same for every context of FLEET_CI_GATE_ALSO (';' or newline separated)
  all              the same for every workflow of FLEET_CI_GATE_WORKFLOWS
  render-state     print success, failure, pending, absent or unreadable for the render workflow
  render-skips-ci  exit 0 when the render passed or posts nothing, else 1
  newer-green      print the newest commit of main after <commit id> on which every workflow passed
Settings: FLEET_CI_GATE_API (required), FLEET_CI_GATE_EVENT or CI_PIPELINE_EVENT, FLEET_CI_GATE_CONTEXT,
FLEET_CI_GATE_URL, CI_PIPELINE_NUMBER, FLEET_CI_GATE_TIMEOUT, FLEET_CI_GATE_INTERVAL,
FLEET_CI_GATE_NONE_GRACE, FLEET_CI_GATE_CONTEXT_MAP, FLEET_CI_GATE_WORKFLOWS,
FLEET_CI_GATE_RENDER_WORKFLOW, FLEET_RENDER_FRESH_WAIT, FORGEJO_TOKEN_FILE, CI_CREDENTIALS_DIR.";

/// Why the gate did not pass.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    /// CI failed or did not answer in time; the reason is printed already (exit 1).
    Closed,
    /// The gate was asked wrongly (exit 2).
    Wrong(String),
}

impl Refusal {
    pub fn exit_code(&self) -> u8 {
        match self {
            Refusal::Closed => 1,
            Refusal::Wrong(_) => 2,
        }
    }
}

type Gate<T> = Result<T, Refusal>;

/// The gate over one environment. `set` holds what differs from the process environment.
pub struct CiGate {
    env: HashMap<String, String>,
    agent: ureq::Agent,
}

/// The system's certificate store, as curl uses it: a forge may carry a certificate of a CA of its own.
pub(crate) fn agent(timeout: Duration) -> ureq::Agent {
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    let builder = ureq::AgentBuilder::new().redirects(0).timeout(timeout);
    // ring is what ureq 2 itself uses; the replacement would add aws-lc, C code, to the static build.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    match rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
    {
        Ok(tls) => builder
            .tls_config(Arc::new(
                tls.with_root_certificates(roots).with_no_client_auth(),
            ))
            .build(),
        Err(_) => builder.build(),
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn is_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The status of the newest (highest id) entry that `keep` accepts.
fn newest_status<'a>(
    statuses: impl Iterator<Item = &'a Value>,
    keep: impl Fn(&Value) -> bool,
) -> String {
    statuses
        .filter(|s| keep(s))
        .max_by_key(|s| s["id"].as_i64().unwrap_or(0))
        .map_or_else(
            || "none".to_string(),
            |s| s["status"].as_str().unwrap_or("null").to_string(),
        )
}

impl CiGate {
    pub fn from_process() -> CiGate {
        CiGate::new(std::env::vars().collect())
    }

    pub fn new(env: HashMap<String, String>) -> CiGate {
        CiGate {
            env,
            agent: agent(Duration::from_secs(20)),
        }
    }

    /// A variable; empty counts as unset (`${NAME:-default}`).
    fn var(&self, name: &str) -> Option<&str> {
        self.env
            .get(name)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }

    fn or(&self, name: &str, default: &str) -> String {
        self.var(name).unwrap_or(default).to_string()
    }

    fn number(&self, name: &str, default: u64) -> Gate<u64> {
        match self.var(name) {
            None => Ok(default),
            Some(v) => v
                .trim()
                .parse()
                .map_err(|_| Refusal::Wrong(format!("ci gate: {name} is not a number: '{v}'"))),
        }
    }

    fn interval(&self) -> Gate<Duration> {
        match self.var("FLEET_CI_GATE_INTERVAL") {
            None => Ok(Duration::from_secs(15)),
            Some(v) => v
                .trim()
                .parse::<f64>()
                .ok()
                .and_then(|s| Duration::try_from_secs_f64(s).ok())
                .ok_or_else(|| {
                    Refusal::Wrong(format!(
                        "ci gate: FLEET_CI_GATE_INTERVAL is not a number: '{v}'"
                    ))
                }),
        }
    }

    fn api(&self) -> Gate<&str> {
        self.var("FLEET_CI_GATE_API")
            .ok_or_else(|| Refusal::Wrong("ci gate: FLEET_CI_GATE_API is not set".to_string()))
    }

    fn event(&self) -> &str {
        self.var("FLEET_CI_GATE_EVENT")
            .or_else(|| self.var("CI_PIPELINE_EVENT"))
            .unwrap_or("")
    }

    /// The token, read on every call: a long wait may outlive one.
    fn token(&self) -> Option<String> {
        let file = self.var("FORGEJO_TOKEN_FILE").map_or_else(
            || {
                let dir = self.var("CI_CREDENTIALS_DIR").unwrap_or(".ci-credentials");
                format!("{dir}/forgejo-token")
            },
            str::to_string,
        );
        std::fs::read_to_string(file)
            .ok()
            .map(|t| t.trim_end_matches('\n').to_string())
    }

    /// One `GET` below the API address; `None` when there is no answer to use.
    fn get(&self, api: &str, path: &str) -> Option<Value> {
        let mut request = self.agent.get(&format!("{api}/{path}"));
        if let Some(token) = self.token() {
            request = request.set("Authorization", &format!("token {token}"));
        }
        let response = request.call().ok()?;
        if response.status() >= 300 {
            return None;
        }
        serde_json::from_reader(response.into_reader()).ok()
    }

    fn run_green(&self, api: &str, sha: &str, workflow: &str) -> bool {
        let plain = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
        if workflow.is_empty() || !workflow.bytes().all(plain) {
            return false;
        }
        self.get(api, &format!("actions/runs?head_sha={sha}&limit=50"))
            .and_then(|runs| {
                runs["workflow_runs"].as_array().map(|all| {
                    all.iter()
                        .any(|r| r["workflow_id"] == workflow && r["status"] == "success")
                })
            })
            .unwrap_or(false)
    }

    /// The state of one status context on one commit; `unreadable` when the forge does not answer.
    fn state(&self, api: &str, sha: &str, context: &str, url: &str) -> String {
        let mut all = Vec::new();
        for page in 1..=20 {
            let path = format!("statuses/{sha}?limit=50&page={page}");
            let Some(Value::Array(statuses)) = self.get(api, &path) else {
                return "unreadable".to_string();
            };
            let full = statuses.len() >= 50;
            all.extend(statuses);
            if !full {
                break;
            }
        }
        let state = newest_status(all.iter(), |s| {
            s["context"] == context
                && (url.is_empty() || s["target_url"].as_str().unwrap_or("").contains(url))
        });
        // A dispatched run posts no status: a green run of the workflow on the commit counts.
        let decided = ["success", "failure", "error"].contains(&state.as_str());
        let workflow = context.split(" / ").next().unwrap_or(context);
        if !decided && self.run_green(api, sha, &format!("{workflow}.yml")) {
            return "success".to_string();
        }
        state
    }

    /// The parent of a commit that CI skips by its message.
    fn skip_parent(&self, api: &str, sha: &str) -> Option<String> {
        let commit = self.get(api, &format!("git/commits/{sha}"))?;
        let message = commit["commit"]["message"].as_str()?.to_lowercase();
        if !message.contains("[ci skip]") && !message.contains("[skip ci]") {
            return None;
        }
        let parent = commit["parents"][0]["sha"].as_str()?;
        is_sha(parent).then(|| parent.to_string())
    }

    /// The part of the run's address that its own statuses carry.
    fn run_url(&self) -> String {
        match self.env.get("FLEET_CI_GATE_URL") {
            Some(url) => url.clone(),
            None => self
                .var("CI_PIPELINE_NUMBER")
                .map_or_else(String::new, |n| format!("/pipeline/{n}/")),
        }
    }

    /// Wait for the status context of the run (or `context`) on `sha`.
    pub fn commit(&self, sha: &str, context: Option<&str>, none_grace: Option<u64>) -> Gate<()> {
        let event = self.event().to_string();
        if !["push", "manual", "cron"].contains(&event.as_str()) {
            let name = if event.is_empty() { "none" } else { &event };
            println!("CI_GATE_SKIPPED event={name}");
            return Ok(());
        }
        if sha.is_empty() || !sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(Refusal::Wrong(format!("ci gate: not a commit id: '{sha}'")));
        }
        if sha.len() != 40 {
            return Err(Refusal::Wrong(format!(
                "ci gate: not a full commit id: {sha}"
            )));
        }
        let cron = event == "cron";
        let run_of = if cron { "push" } else { &event };
        let context = context.map_or_else(
            || self.or("FLEET_CI_GATE_CONTEXT", &format!("ci/crow/{run_of}/ci")),
            str::to_string,
        );
        let url = if cron {
            self.env
                .get("FLEET_CI_GATE_URL")
                .cloned()
                .unwrap_or_default()
        } else {
            self.run_url()
        };
        let api = self.api()?.to_string();
        let timeout = self.number("FLEET_CI_GATE_TIMEOUT", 2700)?;
        let interval = self.interval()?;
        let none_grace = match none_grace {
            Some(default) => Some(self.number("FLEET_CI_GATE_NONE_GRACE", default)?),
            None => match self.var("FLEET_CI_GATE_NONE_GRACE") {
                Some(_) => Some(self.number("FLEET_CI_GATE_NONE_GRACE", 0)?),
                None => None,
            },
        };
        let started = now();
        let mut last = String::new();
        let mut checked = sha.to_string();
        let mut hops = 0;
        loop {
            let state = self.state(&api, &checked, &context, &url);
            if state == "none" && cron && hops < 20 {
                if let Some(parent) = self.skip_parent(&api, &checked) {
                    println!("ci gate: CI skips {checked}; checking its parent {parent}");
                    checked = parent;
                    hops += 1;
                    continue;
                }
            }
            let waited = now().saturating_sub(started);
            match state.as_str() {
                "success" => {
                    println!("CI_GATE_PASSED context={context} sha={sha} checked={checked} waited={waited}s");
                    return Ok(());
                }
                "pending" | "none" | "unreadable" => {
                    if state == "none" && none_grace.is_some_and(|grace| waited >= grace) {
                        println!("CI_GATE_ABSENT context={context} sha={sha} checked={checked}: the workflow has no status for this commit; not required");
                        return Ok(());
                    }
                }
                _ => {
                    eprintln!("CI_GATE_FAILED context={context} sha={sha} checked={checked} state={state}: nothing is published");
                    return Err(Refusal::Closed);
                }
            }
            if state != last {
                let at = if url.is_empty() {
                    String::new()
                } else {
                    format!(" ({url})")
                };
                println!("ci gate: {context}{at} of {checked} is {state}; waiting");
                last.clone_from(&state);
            }
            if waited >= timeout {
                eprintln!("CI_GATE_TIMEOUT context={context} sha={sha} checked={checked} state={state} after {waited}s: nothing is published");
                return Err(Refusal::Closed);
            }
            std::thread::sleep(interval);
        }
    }

    /// The status context a workflow posts: from the map, else the old `ci/crow` name.
    pub fn workflow_context(&self, workflow: &str, event: &str) -> String {
        let event = if event == "cron" { "push" } else { event };
        self.var("FLEET_CI_GATE_CONTEXT_MAP")
            .and_then(|map| {
                map.split([';', '\n'])
                    .find_map(|e| e.strip_prefix(workflow)?.strip_prefix('='))
            })
            .filter(|c| !c.is_empty())
            .map_or_else(|| format!("ci/crow/{event}/{workflow}"), str::to_string)
    }

    fn render_workflow(&self) -> String {
        self.or("FLEET_CI_GATE_RENDER_WORKFLOW", "render-fresh")
    }

    /// Every context of `FLEET_CI_GATE_ALSO`, one after the other.
    pub fn also(&self, sha: &str) -> Gate<()> {
        let list = self.or("FLEET_CI_GATE_ALSO", "");
        for context in list.split([';', '\n']).filter(|c| !c.is_empty()) {
            self.commit(sha, Some(context), None)?;
        }
        Ok(())
    }

    /// Every workflow of `FLEET_CI_GATE_WORKFLOWS`. The render workflow may post nothing for a
    /// commit; after its grace it is not required (unless it is the first and only gate).
    pub fn all(&self, sha: &str) -> Gate<()> {
        let render = self.render_workflow();
        let workflows = self.or("FLEET_CI_GATE_WORKFLOWS", "ci");
        for (i, workflow) in workflows.split_whitespace().enumerate() {
            let context = self.workflow_context(workflow, self.event());
            let grace = (i > 0 && workflow == render).then_some(180);
            self.commit(sha, Some(&context), grace)?;
        }
        Ok(())
    }

    /// `success`, `failure`, `pending`, `absent` or `unreadable` for the render workflow.
    pub fn render_state(&self, sha: &str) -> Gate<String> {
        let api = self.api()?.to_string();
        let context = self.workflow_context(&self.render_workflow(), self.event());
        let url = match self.env.get("FLEET_CI_GATE_URL") {
            Some(url) => url.clone(),
            None if self.event() != "cron" => self.run_url(),
            None => String::new(),
        };
        let wait = self.number("FLEET_RENDER_FRESH_WAIT", 300)?;
        let interval = self.interval()?;
        let started = now();
        loop {
            let state = self.state(&api, sha, &context, &url);
            match state.as_str() {
                "success" => return Ok(state),
                "pending" | "none" | "unreadable" => {}
                _ => return Ok("failure".to_string()),
            }
            if now().saturating_sub(started) >= wait {
                return Ok(if state == "none" {
                    "absent".to_string()
                } else {
                    state
                });
            }
            std::thread::sleep(interval);
        }
    }

    /// The newest commit of main after `sha` on which every gating workflow passed.
    pub fn newer_green(&self, sha: &str) -> Gate<Option<String>> {
        let api = self.api()?.to_string();
        let workflows = self.or("FLEET_CI_GATE_WORKFLOWS", "ci render-fresh");
        let mut env = self.env.clone();
        if self.var("FLEET_CI_GATE_CONTEXT_MAP").is_none() {
            env.insert(
                "FLEET_CI_GATE_CONTEXT_MAP".to_string(),
                "ci=ci / ci-verdict (push);render-fresh=render-fresh / render-fresh (push)"
                    .to_string(),
            );
        }
        let with_map = CiGate {
            env,
            agent: self.agent.clone(),
        };
        let path = "commits?sha=main&limit=60&stat=false&verification=false&files=false";
        let Some(Value::Array(commits)) = self.get(&api, path) else {
            return Err(Refusal::Closed);
        };
        for commit in commits.iter().filter_map(|c| c["sha"].as_str()) {
            if commit == sha {
                break;
            }
            let Some(Value::Array(statuses)) =
                self.get(&api, &format!("statuses/{commit}?limit=50"))
            else {
                continue;
            };
            let green = workflows.split_whitespace().all(|workflow| {
                let context = with_map.workflow_context(workflow, "push");
                newest_status(statuses.iter(), |s| s["context"] == context.as_str()) == "success"
                    || self.run_green(&api, commit, &format!("{workflow}.yml"))
            });
            if green {
                return Ok(Some(commit.to_string()));
            }
        }
        Ok(None)
    }

    /// The command line: `args` after `ci-gate`. Returns the exit code.
    pub fn main(&self, args: &[String]) -> u8 {
        let [what, sha] = args else {
            eprintln!("{USAGE}");
            return 64;
        };
        let done = match what.as_str() {
            "commit" => self.commit(sha, None, None),
            "also" => self.also(sha),
            "all" => self.all(sha),
            "render-state" => self.render_state(sha).map(|state| println!("{state}")),
            "render-skips-ci" => self.render_state(sha).and_then(|state| {
                if state == "success" || state == "absent" {
                    Ok(())
                } else {
                    Err(Refusal::Closed)
                }
            }),
            "newer-green" => self.newer_green(sha).and_then(|found| match found {
                Some(commit) => {
                    println!("{commit}");
                    Ok(())
                }
                None => Err(Refusal::Closed),
            }),
            _ => {
                eprintln!("{USAGE}");
                return 64;
            }
        };
        match done {
            Ok(()) => 0,
            Err(refusal) => {
                if let Refusal::Wrong(why) = &refusal {
                    eprintln!("{why}");
                }
                refusal.exit_code()
            }
        }
    }
}
