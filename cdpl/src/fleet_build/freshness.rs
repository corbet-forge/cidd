//! Whether a run has anything to do. A push run may hand off to a newer head; of the timer's runs only one an hour is the full
//! reconciliation, the others build only when the last successful full build does not cover the build inputs of main.
//! The list of build inputs (the pathspecs whose change can change a delivered closure) is the caller's.
//!
//! Every doubt builds: these are shortcuts, never permission to drop the only build.

use std::path::Path;
use std::process::{Command, Stdio};

/// The full run is the one of the quarter that holds minute 17. The minute comes from the creation time of the pipeline, so a queue
/// delay of up to 13 minutes still lands in the same slot.
pub fn slot_is_full(created_epoch_seconds: u64) -> bool {
    (15..30).contains(&(created_epoch_seconds / 60 % 60))
}

fn is_revision(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// A run inside a git hook inherits GIT_DIR, which wins over `-C` and reads another repository.
fn git(repo: &Path, args: &[&str]) -> Option<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(Stdio::null())
        .output()
        .ok()
}

fn has_commit(repo: &Path, revision: &str) -> bool {
    git(repo, &["cat-file", "-e", &format!("{revision}^{{commit}}")])
        .is_some_and(|o| o.status.success())
}

/// `Some(true)` differ, `Some(false)` equal, `None` git failed.
fn inputs_differ(repo: &Path, from: &str, to: &str, inputs: &[&str]) -> Option<bool> {
    let mut args = vec!["diff", "--quiet", from, to, "--"];
    args.extend_from_slice(inputs);
    match git(repo, &args)?.status.code() {
        Some(0) => Some(false),
        Some(1) => Some(true),
        _ => None,
    }
}

/// The head of `remote`'s main when it changes a build input beyond `revision`. Any doubt is `None`: this run builds what it has.
pub fn newer_build_input(
    repo: &Path,
    revision: &str,
    remote: &str,
    inputs: &[&str],
) -> Option<String> {
    if !is_revision(revision) || !has_commit(repo, revision) {
        return None;
    }
    // One tip tree is enough: a diff of two trees needs no history between them.
    if !git(
        repo,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--depth=1",
            remote,
            "refs/heads/main",
        ],
    )?
    .status
    .success()
    {
        eprintln!("fleet source freshness lookup failed; building current checkout");
        return None;
    }
    let tip = git(repo, &["rev-parse", "FETCH_HEAD"]).filter(|o| o.status.success())?;
    let tip = String::from_utf8(tip.stdout).ok()?.trim().to_owned();
    // Generated files, docs and unrelated edits do not supersede a build.
    (tip != revision && inputs_differ(repo, revision, &tip, inputs) == Some(true)).then_some(tip)
}

/// The marker line: the source revision of the last successful full build and when. Written only after the publication is queued,
/// never by a coalesced, deferred or failed run: a failed build leaves no other trace, and the timer finds it by this marker.
pub fn record_success(marker: &Path, revision: &str, utc: &str) -> Result<(), String> {
    if !is_revision(revision) {
        return Err(format!("nixdeploy-build: not a revision: {revision}"));
    }
    if let Some(dir) = marker.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("nixdeploy-build: {}: {e}", dir.display()))?;
    }
    crate::atomicfile::write_atomic(marker, format!("{revision} {utc}\n").as_bytes(), 0o600)
}

/// Whether the recorded full build covers the build inputs of `head`. No marker, a malformed one, a revision that cannot be fetched
/// or a failing git all mean lagging.
pub fn build_is_current(
    repo: &Path,
    head: &str,
    marker: &Path,
    remote: &str,
    inputs: &[&str],
) -> bool {
    let Ok(text) = std::fs::read_to_string(marker) else {
        return false;
    };
    let Some((last, _)) = text.lines().next().and_then(|l| l.split_once(' ')) else {
        return false;
    };
    if !is_revision(last) || !is_revision(head) {
        return false;
    }
    if last == head {
        return true;
    }
    if !has_commit(repo, last) {
        let fetched = git(
            repo,
            &["fetch", "--quiet", "--no-tags", "--depth=1", remote, last],
        );
        if !fetched.is_some_and(|o| o.status.success()) || !has_commit(repo, last) {
            return false;
        }
    }
    inputs_differ(repo, last, head, inputs) == Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn run(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn commit(repo: &Path, file: &str, text: &str) -> String {
        std::fs::create_dir_all(repo.join(file).parent().unwrap()).unwrap();
        std::fs::write(repo.join(file), text).unwrap();
        run(repo, &["add", "-A"]);
        run(repo, &["commit", "-qm", file]);
        run(repo, &["rev-parse", "HEAD"])
    }

    /// An upstream with a first commit, and a clone of it.
    fn world(name: &str) -> (Dir, PathBuf, PathBuf, String) {
        let dir =
            Dir(std::env::temp_dir().join(format!("cdpl-freshness-{name}-{}", std::process::id())));
        let (up, work) = (dir.0.join("up"), dir.0.join("work"));
        std::fs::create_dir_all(&up).unwrap();
        run(&up, &["init", "-q", "-b", "main"]);
        let base = commit(&up, "lib/a", "1");
        run(
            &dir.0,
            &["clone", "-q", up.to_str().unwrap(), work.to_str().unwrap()],
        );
        (dir, up, work, base)
    }

    const INPUTS: &[&str] = &["lib", "flake.lock"];

    #[test]
    fn the_quarter_with_minute_17_is_the_full_one() {
        for (minute, full) in [
            (2, false),
            (14, false),
            (15, true),
            (17, true),
            (29, true),
            (30, false),
            (47, false),
        ] {
            assert_eq!(slot_is_full(3600 * 500_000 + minute * 60), full, "{minute}");
        }
    }

    #[test]
    fn only_a_build_input_supersedes_a_checkout() {
        let (_dir, up, work, base) = world("newer");
        let remote = up.to_str().unwrap();
        assert_eq!(newer_build_input(&work, &base, remote, INPUTS), None);
        commit(&up, "docs/x", "1");
        assert_eq!(newer_build_input(&work, &base, remote, INPUTS), None);
        let tip = commit(&up, "lib/a", "2");
        assert_eq!(newer_build_input(&work, &base, remote, INPUTS), Some(tip));
        assert_eq!(newer_build_input(&work, "abc", remote, INPUTS), None);
        assert_eq!(
            newer_build_input(&work, &base, "/nonexistent", INPUTS),
            None
        );
    }

    #[test]
    fn a_marker_covers_the_head_only_when_the_inputs_are_the_same() {
        let (dir, up, work, base) = world("marker");
        let (marker, remote) = (dir.0.join("state/last-ok"), up.to_str().unwrap());
        assert!(!build_is_current(&work, &base, &marker, remote, INPUTS));
        record_success(&marker, &base, "2026-01-01T00:00:00Z").unwrap();
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            format!("{base} 2026-01-01T00:00:00Z\n")
        );
        assert!(build_is_current(&work, &base, &marker, remote, INPUTS));
        let docs = commit(&work, "docs/x", "1");
        assert!(build_is_current(&work, &docs, &marker, remote, INPUTS));
        let input = commit(&work, "lib/a", "2");
        assert!(!build_is_current(&work, &input, &marker, remote, INPUTS));
        record_success(&marker, &"0".repeat(40), "t").unwrap();
        assert!(
            !build_is_current(&work, &docs, &marker, remote, INPUTS),
            "a revision nobody has is lagging"
        );
        std::fs::write(&marker, "garbage\n").unwrap();
        assert!(!build_is_current(&work, &docs, &marker, remote, INPUTS));
        assert!(record_success(&marker, "short", "t").is_err());
    }
}
