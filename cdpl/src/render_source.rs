//! Which tree a job renders a host's workloads from: the port of `contrib/render/render-source.sh`
//! (home) and of the choice the render job made with it. Cluster state never runs ahead of host
//! state: the tree is the one of the revision the host has landed, or main's own when main differs
//! from it only in generated files.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::job_env::Env;

/// Which paths are generated, declared by the repository that is rendered.
pub enum Generated<'a> {
    /// A shell file of the clone that defines `generated_path PATH`.
    Declaration(&'a Path),
    /// Newline separated shell patterns.
    Patterns(&'a str),
    /// Nothing counts as generated.
    Nothing,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Choice {
    /// Render this directory; the line says why when it is not simply main.
    Render(PathBuf, Option<String>),
    /// Publish nothing, for the reason in the line.
    Leave(String),
}

fn is_revision(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `sourceRevision` of a host's converged record.
pub fn landed_revision(record: &Path) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(&fs::read(record).ok()?).ok()?;
    let revision = value.get("sourceRevision")?.as_str()?;
    is_revision(revision).then(|| revision.to_string())
}

fn git(env: &Env, repo: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env_clear()
        .envs(env)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The declaration and the patterns are shell, so a shell reads them: exit 0 when every argument is
/// generated.
const BY_DECLARATION: &str =
    r#". "$1" || exit 1; shift; for p; do generated_path "$p" || exit 1; done"#;
const BY_PATTERNS: &str = r#"list=$1; shift
for p; do
  found=
  while IFS= read -r pat; do
    [ -n "$pat" ] || continue
    case "$p" in $pat) found=1 ;; esac
  done <<<"$list"
  [ -n "$found" ] || exit 1
done"#;

fn all_generated(env: &Env, generated: &Generated, paths: &[&str]) -> bool {
    let (script, first) = match generated {
        Generated::Declaration(file) => (BY_DECLARATION, file.as_os_str()),
        Generated::Patterns(patterns) => (BY_PATTERNS, OsStr::new(patterns)),
        Generated::Nothing => return paths.is_empty(),
    };
    Command::new("bash")
        .args(["-c", script, "bash"])
        .arg(first)
        .args(paths)
        .env_clear()
        .envs(env)
        .status()
        .is_ok_and(|s| s.success())
}

/// `head` descends from `landed` and differs from it only in generated files: it carries the same
/// host inputs.
pub fn head_is_landed_source(
    env: &Env,
    repo: &Path,
    landed: &str,
    head: &str,
    generated: &Generated,
) -> bool {
    if git(env, repo, &["merge-base", "--is-ancestor", landed, head]).is_none() {
        return false;
    }
    git(
        env,
        repo,
        &["diff", "--name-only", "--no-renames", landed, head, "--"],
    )
    .is_some_and(|diff| all_generated(env, generated, &diff.lines().collect::<Vec<_>>()))
}

/// Choose the tree in the clone `work` of main. `healed` says that the generated tree of main was
/// brought up to date without trouble; `generated` is consulted only then. When the landed
/// revision's own tree is needed it is checked out as `<work>/.landed`.
pub fn choose(
    env: &Env,
    work: &Path,
    record: &Path,
    healed: bool,
    generated: &Generated,
) -> Result<Choice, String> {
    let Some(landed) = landed_revision(record) else {
        return Ok(Choice::Leave(
            "render to workloads: the host's landed revision is unreadable; workloads is not touched"
                .to_string(),
        ));
    };
    let head = git(env, work, &["rev-parse", "HEAD"])
        .ok_or_else(|| format!("git rev-parse HEAD failed in {}", work.display()))?
        .trim()
        .to_string();
    if landed == head {
        return Ok(Choice::Render(work.to_path_buf(), None));
    }
    // A shallow clone may not reach that far back.
    let commit = format!("{landed}^{{commit}}");
    if git(env, work, &["cat-file", "-e", &commit]).is_none() {
        let fetch = ["fetch", "--quiet", "--depth=200", "origin", &landed];
        git(env, work, &fetch);
    }
    let old: String = landed.chars().take(12).collect();
    let new: String = head.chars().take(12).collect();
    if healed && head_is_landed_source(env, work, &landed, &head, generated) {
        return Ok(Choice::Render(
            work.to_path_buf(),
            Some(format!("render to workloads: from main's infra@{new}: it differs from the host's landed infra@{old} only in the generated tree")),
        ));
    }
    if git(env, work, &["merge-base", "--is-ancestor", &landed, &head]).is_none() {
        return Ok(Choice::Leave(format!("render to workloads: the host's landed infra@{old} is not an ancestor of main's infra@{new}; workloads is not touched")));
    }
    let tree = work.join(".landed");
    let path = tree.display().to_string();
    let add = ["worktree", "add", "--quiet", "--detach", &path, &landed];
    git(env, work, &add)
        .ok_or_else(|| format!("git worktree add of the landed revision failed in {path}"))?;
    Ok(Choice::Render(
        tree,
        Some(format!(
            "render to workloads: from the host's landed infra@{old}, not from main's infra@{new}"
        )),
    ))
}
