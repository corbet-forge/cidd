//! The pinned wrangler subprocess: a clean environment, no repository code, and the version id read only from
//! wrangler's ND-JSON output file.

use crate::secret::Secret;
use crate::{Error, Result};
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;

/// Everything one `wrangler versions upload` invocation needs.
pub struct WranglerUpload<'a> {
    pub executable: &'a Path,
    pub dir: &'a Path,
    pub credential: &'a Secret,
    pub account: &'a str,
    pub run: &'a str,
    pub commit: &'a str,
    pub dry_run: bool,
}

/// Run `<wrangler> versions upload ...` in the unpacked release directory and return the new version id.
pub fn upload(request: &WranglerUpload<'_>) -> Result<String> {
    let temp = tempfile::Builder::new()
        .prefix("cidd-wrangler-")
        .tempdir()
        .map_err(|e| Error::Wrangler(format!("cannot make a temporary directory: {e}")))?;
    let home = temp.path().join("home");
    fs::create_dir_all(&home)
        .map_err(|e| Error::Wrangler(format!("cannot make a temporary HOME: {e}")))?;
    let output_path = temp.path().join("wrangler-output.ndjson");
    let tag: String = request.commit.chars().take(12).collect();
    let message = version_message(request.commit, request.run);

    let mut command = Command::new(request.executable);
    command.current_dir(request.dir);
    command
        .arg("versions")
        .arg("upload")
        .arg("--config")
        .arg("wrangler.json")
        .arg("--tag")
        .arg(&tag)
        .arg("--message")
        .arg(&message);
    if request.dry_run {
        command.arg("--dry-run");
    }

    command.env_clear();
    command.env("PATH", std::env::var_os("PATH").unwrap_or_default());
    command.env("HOME", &home);
    command.env("CLOUDFLARE_API_TOKEN", request.credential.expose());
    command.env("CLOUDFLARE_ACCOUNT_ID", request.account);
    command.env("WRANGLER_SEND_METRICS", "false");
    command.env("WRANGLER_HIDE_BANNER", "true");
    command.env("CI", "1");
    command.env("WRANGLER_OUTPUT_FILE_PATH", &output_path);

    let output = command.output().map_err(|e| {
        Error::Wrangler(format!("cannot run {}: {e}", request.executable.display()))
    })?;
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = format!(
            "exit {}\nstdout:\n{}\nstderr:\n{}",
            output
                .status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".into()),
            request.credential.redact(trim_output(&stdout)),
            request.credential.redact(trim_output(&stderr)),
        );
        return Err(Error::Wrangler(detail));
    }

    let text = fs::read_to_string(&output_path).map_err(|e| {
        Error::Wrangler(format!(
            "wrangler did not write {}: {e}",
            output_path.display()
        ))
    })?;
    parse_version_id(&text)
}

/// The version message: the full commit, a space, and the run truncated so the whole message is at most 100
/// characters.
pub fn version_message(commit: &str, run: &str) -> String {
    const LIMIT: usize = 100;
    let used = commit.chars().count() + 1;
    let run: String = run.chars().take(LIMIT.saturating_sub(used)).collect();
    format!("{commit} {run}")
}

fn trim_output(text: &str) -> &str {
    let text = text.trim();
    match text.char_indices().nth(4000) {
        Some((i, _)) => &text[..i],
        None => text,
    }
}

/// Read ND-JSON lines and return the `version_id` of the line with `"type":"version-upload"`.
pub fn parse_version_id(text: &str) -> Result<String> {
    let mut found: Option<String> = None;
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line).map_err(|e| {
            Error::Wrangler(format!(
                "wrangler output line {} is not JSON: {e}",
                index + 1
            ))
        })?;
        if value.get("type").and_then(Value::as_str) == Some("version-upload") {
            let id = value
                .get("version_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    Error::Wrangler("version-upload output line has no version_id".into())
                })?;
            found = Some(id.to_owned());
        }
    }
    found.ok_or_else(|| Error::Wrangler("wrangler output has no version-upload line".into()))
}

/// Write an executable fake wrangler script for tests and return `(script path, log path)`.
#[cfg(test)]
pub(crate) fn fake_wrangler(
    dir: &Path,
    version_id: &str,
) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let log = dir.join("wrangler.log");
    let script = dir.join("fake-wrangler");
    let script_text = format!(
        "#!/bin/sh\n{{ echo \"ARGS:$@\"; env | sort; }} > \"{}\"\nprintf '%s\\n' '{{\"type\":\"version-upload\",\"version_id\":\"{}\"}}' >> \"$WRANGLER_OUTPUT_FILE_PATH\"\n",
        log.display(),
        version_id
    );
    fs::write(&script, script_text).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    (script, log)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn runs_with_a_clean_environment_and_reads_the_version_id() {
        let temp = tempfile::tempdir().unwrap();
        let version_id = "11111111-2222-3333-4444-555555555555";
        let (script, log) = fake_wrangler(temp.path(), version_id);
        let credentials = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        fs::write(work.path().join("wrangler.json"), "{}").unwrap();
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let credential = Secret::new("cf-secret-token");

        // A parent environment variable must not reach wrangler.
        // SAFETY: this test is the only one touching CLOUDFLARE_EMAIL; wrangler tests inspect their own env.
        unsafe { std::env::set_var("CLOUDFLARE_EMAIL", "parent@example.com") };

        let got = upload(&WranglerUpload {
            executable: &script,
            dir: work.path(),
            credential: &credential,
            account: "0123456789abcdef0123456789abcdef",
            run: "run-42",
            commit,
            dry_run: false,
        })
        .unwrap();
        assert_eq!(got, version_id);
        let _ = credentials;

        let text = fs::read_to_string(&log).unwrap();
        let mut lines = text.lines();
        let args = lines.next().unwrap();
        assert_eq!(
            args,
            format!(
                "ARGS:versions upload --config wrangler.json --tag {} --message {} run-42",
                &commit[..12],
                commit
            )
        );
        let env: HashMap<String, String> = lines
            .filter_map(|l| l.split_once('=').map(|(k, v)| (k.to_owned(), v.to_owned())))
            .collect();
        assert!(!env.contains_key("CLOUDFLARE_EMAIL"), "parent env leaked");
        assert_eq!(
            env.get("CLOUDFLARE_API_TOKEN").map(String::as_str),
            Some("cf-secret-token")
        );
        assert_eq!(
            env.get("CLOUDFLARE_ACCOUNT_ID").map(String::as_str),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(
            env.get("WRANGLER_SEND_METRICS").map(String::as_str),
            Some("false")
        );
        assert_eq!(
            env.get("WRANGLER_HIDE_BANNER").map(String::as_str),
            Some("true")
        );
        assert_eq!(env.get("CI").map(String::as_str), Some("1"));
        assert!(env.contains_key("PATH"));
        assert_ne!(
            env.get("HOME").map(String::as_str),
            std::env::var("HOME").ok().as_deref()
        );
        for (key, value) in &env {
            if key != "CLOUDFLARE_API_TOKEN" {
                assert!(!value.contains("cf-secret-token"), "token leaked in {key}");
            }
        }
        let allowed = [
            "PATH",
            "HOME",
            "CLOUDFLARE_API_TOKEN",
            "CLOUDFLARE_ACCOUNT_ID",
            "WRANGLER_SEND_METRICS",
            "WRANGLER_HIDE_BANNER",
            "CI",
            "WRANGLER_OUTPUT_FILE_PATH",
        ];
        for key in env.keys() {
            // A POSIX shell adds PWD/SHLVL/_ itself; they did not come from cidd's environment.
            if matches!(key.as_str(), "PWD" | "SHLVL" | "_") {
                continue;
            }
            assert!(allowed.contains(&key.as_str()), "unexpected env {key}");
        }
    }

    #[test]
    fn missing_version_upload_line_is_an_error() {
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("wrangler.log");
        let script = temp.path().join("fake-wrangler");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\n{{ echo ARGS:$@; env | sort; }} > \"{}\"\nprintf '%s\\n' '{{\"type\":\"other\"}}' >> \"$WRANGLER_OUTPUT_FILE_PATH\"\n",
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let work = tempfile::tempdir().unwrap();
        let err = upload(&WranglerUpload {
            executable: &script,
            dir: work.path(),
            credential: &Secret::new("t"),
            account: "0123456789abcdef0123456789abcdef",
            run: "r",
            commit: "0123456789abcdef0123456789abcdef01234567",
            dry_run: false,
        })
        .unwrap_err()
        .to_string();
        assert!(err.contains("version-upload"), "{err}");
    }

    #[test]
    fn dry_run_adds_the_flag() {
        let temp = tempfile::tempdir().unwrap();
        let (script, log) = fake_wrangler(temp.path(), "ver-dry");
        let work = tempfile::tempdir().unwrap();
        let got = upload(&WranglerUpload {
            executable: &script,
            dir: work.path(),
            credential: &Secret::new("t"),
            account: "0123456789abcdef0123456789abcdef",
            run: "r-dry",
            commit: "0123456789abcdef0123456789abcdef01234567",
            dry_run: true,
        })
        .unwrap();
        assert_eq!(got, "ver-dry");
        let text = fs::read_to_string(&log).unwrap();
        assert!(text.lines().next().unwrap().ends_with("--dry-run"));
    }

    #[test]
    fn version_message_keeps_the_full_commit_and_is_at_most_100_characters() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let message = version_message(commit, &"x".repeat(80));
        assert_eq!(message.chars().count(), 100);
        assert!(message.starts_with(&format!("{commit} ")));
        assert_eq!(&message[41..], &"x".repeat(59));
        assert_eq!(
            version_message(commit, "run-42"),
            format!("{commit} run-42")
        );
    }
}
