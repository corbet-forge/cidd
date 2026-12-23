//! `nixdeploy ci-gate` with the built binary against a stand-in forge: invented commits and answers.

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const PARENT: &str = "89abcdef0123456789abcdef0123456789abcdef";

/// The answers by path prefix, each used in turn and the last one kept; `None` = an error.
type Answers = Vec<(String, Vec<Option<String>>)>;

struct Forge {
    url: String,
    /// The request lines and the `Authorization` headers.
    seen: Arc<Mutex<Vec<String>>>,
    token: PathBuf,
}

impl Forge {
    fn new(name: &str, answers: Answers) -> Forge {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!(
            "http://{}/api/v1/repos/o/r",
            listener.local_addr().expect("addr")
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            let mut answers = answers;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut first = String::new();
                reader.read_line(&mut first).expect("request");
                let path = first.split(' ').nth(1).unwrap_or("").to_string();
                let mut auth = String::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).expect("header");
                    if line.trim().is_empty() {
                        break;
                    }
                    if line.to_ascii_lowercase().starts_with("authorization:") {
                        auth = line.trim().to_string();
                    }
                }
                log.lock().expect("lock").push(format!("{path} {auth}"));
                let body = answers
                    .iter_mut()
                    .find(|(prefix, _)| path.contains(prefix.as_str()))
                    .and_then(|(_, list)| {
                        if list.len() > 1 {
                            list.remove(0)
                        } else {
                            list[0].clone()
                        }
                    });
                let reply = match body {
                    Some(b) => format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                        b.len()
                    ),
                    None => "HTTP/1.1 500 No\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string(),
                };
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        let token =
            std::env::temp_dir().join(format!("ci-gate-token-{}-{name}", std::process::id()));
        std::fs::write(&token, "not-a-real-token\n").expect("token");
        Forge { url, seen, token }
    }

    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> (i32, String) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nixdeploy"));
        cmd.arg("ci-gate")
            .args(args)
            .env_clear()
            .env("FLEET_CI_GATE_API", &self.url)
            .env("FLEET_CI_GATE_INTERVAL", "0.01")
            .env("FORGEJO_TOKEN_FILE", &self.token)
            .env("CI_PIPELINE_EVENT", "push");
        for (key, value) in env {
            cmd.env(key, value);
        }
        let out = cmd.output().expect("run");
        (
            out.status.code().expect("code"),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    }
}

impl Drop for Forge {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.token);
    }
}

fn status(id: u32, context: &str, state: &str) -> String {
    format!(r#"{{"id":{id},"context":"{context}","status":"{state}","target_url":""}}"#)
}

fn list(entries: &[String]) -> Option<String> {
    Some(format!("[{}]", entries.join(",")))
}

fn statuses(sha: &str, answers: Vec<Option<String>>) -> (String, Vec<Option<String>>) {
    (format!("/statuses/{sha}"), answers)
}

const CTX: &str = "verify / verify (push)";
const NO_RUNS: (&str, &str) = ("/actions/runs", r#"{"workflow_runs":[]}"#);

fn no_runs() -> (String, Vec<Option<String>>) {
    (NO_RUNS.0.to_string(), vec![Some(NO_RUNS.1.to_string())])
}

#[test]
fn waits_through_pending_and_unreadable_and_passes_with_the_token() {
    let forge = Forge::new(
        "wait",
        vec![
            statuses(
                SHA,
                vec![
                    list(&[status(1, CTX, "pending")]),
                    None,
                    list(&[status(1, CTX, "pending"), status(2, CTX, "success")]),
                ],
            ),
            no_runs(),
        ],
    );
    let (code, out) = forge.run(&["commit", SHA], &[("FLEET_CI_GATE_CONTEXT", CTX)]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("is pending; waiting"), "{out}");
    assert!(out.contains("is unreadable; waiting"), "{out}");
    assert!(
        out.contains("CI_GATE_PASSED context=verify / verify (push)"),
        "{out}"
    );
    let seen = forge.seen.lock().expect("lock");
    assert!(
        seen[0].contains("limit=50&page=1 Authorization: token not-a-real-token"),
        "{seen:?}"
    );
}

#[test]
fn a_newer_failure_beats_an_older_success_and_silence_times_out() {
    let forge = Forge::new(
        "fail",
        vec![
            statuses(
                SHA,
                vec![list(&[
                    status(2, CTX, "failure"),
                    status(1, CTX, "success"),
                ])],
            ),
            statuses(PARENT, vec![list(&[])]),
            no_runs(),
        ],
    );
    let env = [
        ("FLEET_CI_GATE_CONTEXT", CTX),
        ("FLEET_CI_GATE_TIMEOUT", "0"),
    ];
    let (code, out) = forge.run(&["commit", SHA], &env);
    assert_eq!(code, 1, "{out}");
    assert!(
        out.contains("CI_GATE_FAILED") && out.contains("state=failure"),
        "{out}"
    );
    let (code, out) = forge.run(&["commit", PARENT], &env);
    assert_eq!(code, 1, "{out}");
    assert!(
        out.contains("CI_GATE_TIMEOUT") && out.contains("state=none"),
        "{out}"
    );
}

#[test]
fn a_green_dispatched_run_counts_and_the_second_page_is_read() {
    let page: Vec<String> = (1..=50).map(|i| status(i, "other", "pending")).collect();
    let forge = Forge::new(
        "page",
        vec![
            ("limit=50&page=1".to_string(), vec![list(&page)]),
            (
                "limit=50&page=2".to_string(),
                vec![list(&[status(51, CTX, "pending")])],
            ),
            (
                "/actions/runs".to_string(),
                vec![Some(
                    r#"{"workflow_runs":[{"workflow_id":"verify.yml","status":"success"}]}"#.into(),
                )],
            ),
        ],
    );
    let (code, out) = forge.run(&["commit", SHA], &[("FLEET_CI_GATE_CONTEXT", CTX)]);
    assert_eq!(code, 0, "{out}");
    assert!(forge
        .seen
        .lock()
        .expect("lock")
        .iter()
        .any(|l| l.contains("page=2")));
}

#[test]
fn cron_follows_skipped_commits_to_their_parent() {
    let forge = Forge::new(
        "cron",
        vec![
            statuses(SHA, vec![list(&[])]),
            statuses(
                PARENT,
                vec![list(&[status(1, "ci/crow/push/ci", "success")])],
            ),
            (
                "/git/commits/".to_string(),
                vec![Some(format!(
                    r#"{{"commit":{{"message":"render [Skip CI]"}},"parents":[{{"sha":"{PARENT}"}}]}}"#
                ))],
            ),
            no_runs(),
        ],
    );
    let (code, out) = forge.run(&["commit", SHA], &[("CI_PIPELINE_EVENT", "cron")]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains(&format!("checked={PARENT}")), "{out}");
}

#[test]
fn every_workflow_and_the_render_grace() {
    let forge = Forge::new(
        "all",
        vec![
            statuses(SHA, vec![list(&[status(1, CTX, "success")])]),
            no_runs(),
        ],
    );
    let env = [
        ("FLEET_CI_GATE_WORKFLOWS", "verify render"),
        ("FLEET_CI_GATE_RENDER_WORKFLOW", "render"),
        (
            "FLEET_CI_GATE_CONTEXT_MAP",
            "verify=verify / verify (push);render=render / render (push)",
        ),
        ("FLEET_CI_GATE_NONE_GRACE", "0"),
    ];
    let (code, out) = forge.run(&["all", SHA], &env);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("CI_GATE_ABSENT context=render / render (push)"),
        "{out}"
    );
    let (code, out) = forge.run(&["render-state", SHA], &[("FLEET_RENDER_FRESH_WAIT", "0")]);
    assert_eq!((code, out.as_str()), (0, "absent\n"));
    let (code, _) = forge.run(
        &["render-skips-ci", SHA],
        &[("FLEET_RENDER_FRESH_WAIT", "0")],
    );
    assert_eq!(code, 0);
    // The further contexts, each required.
    let (code, out) = forge.run(&["also", SHA], &[("FLEET_CI_GATE_ALSO", CTX)]);
    assert_eq!(code, 0, "{out}");
    let (code, out) = forge.run(
        &["also", SHA],
        &[
            ("FLEET_CI_GATE_ALSO", "history / history (push)"),
            ("FLEET_CI_GATE_TIMEOUT", "0"),
        ],
    );
    assert_eq!(code, 1, "{out}");
}

#[test]
fn the_newest_green_commit_after_the_given_one() {
    let green = list(&[
        status(1, "ci / ci-verdict (push)", "success"),
        status(2, "render-fresh / render-fresh (push)", "success"),
    ]);
    let forge = Forge::new(
        "newer",
        vec![
            (
                "/commits?sha=main".to_string(),
                vec![Some(format!(r#"[{{"sha":"{PARENT}"}},{{"sha":"{SHA}"}}]"#))],
            ),
            statuses(PARENT, vec![green]),
            no_runs(),
        ],
    );
    let (code, out) = forge.run(&["newer-green", SHA], &[]);
    assert_eq!((code, out), (0, format!("{PARENT}\n")));
    let (code, out) = forge.run(&["newer-green", PARENT], &[]);
    assert_eq!((code, out.as_str()), (1, ""));
}

#[test]
fn what_is_not_gated_and_what_is_wrong() {
    let forge = Forge::new("wrong", vec![no_runs()]);
    let (code, out) = forge.run(&["commit", SHA], &[("CI_PIPELINE_EVENT", "tag")]);
    assert_eq!((code, out.as_str()), (0, "CI_GATE_SKIPPED event=tag\n"));
    for bad in ["abc", "not-a-commit", ""] {
        assert_eq!(forge.run(&["commit", bad], &[]).0, 2, "{bad}");
    }
    assert_eq!(
        forge
            .run(&["commit", SHA], &[("FLEET_CI_GATE_TIMEOUT", "soon")])
            .0,
        2
    );
    let (code, out) = forge.run(&["commit", SHA], &[("FLEET_CI_GATE_API", "")]);
    assert_eq!(code, 2, "{out}");
    assert!(out.contains("FLEET_CI_GATE_API"), "{out}");
    assert_eq!(forge.run(&["nonsense", SHA], &[]).0, 64);
    assert!(forge.seen.lock().expect("lock").is_empty());
}
