//! The choice of the tree to render, on an invented history.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use nixdeploy::job_env::Env;
use nixdeploy::render_source::{choose, landed_revision, Choice, Generated};

fn git(repo: &Path, args: &[&str]) -> String {
    let identity = [
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "-c",
        "commit.gpgsign=false",
    ];
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(identity)
        .args(args)
        .output()
        .expect("git");
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Repo(PathBuf);

impl Repo {
    fn new(name: &str) -> Repo {
        let dir = std::env::temp_dir().join(format!("render-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("work")).expect("dir");
        git(&dir.join("work"), &["init", "-q", "-b", "main"]);
        Repo(dir)
    }

    fn work(&self) -> PathBuf {
        self.0.join("work")
    }

    fn commit(&self, file: &str) -> String {
        let path = self.work().join(file);
        fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        fs::write(path, file).expect("write");
        git(&self.work(), &["add", file]);
        git(&self.work(), &["commit", "-qm", file]);
        git(&self.work(), &["rev-parse", "HEAD"])
    }

    fn record(&self, revision: &str) -> PathBuf {
        let record = self.0.join("landed.json");
        fs::write(&record, format!(r#"{{"sourceRevision":"{revision}"}}"#)).expect("record");
        record
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn env() -> Env {
    [
        (
            "PATH".to_string(),
            std::env::var("PATH").unwrap_or_default(),
        ),
        ("HOME".to_string(), "/nonexistent".to_string()),
    ]
    .into()
}

fn said(choice: &Choice) -> &str {
    match choice {
        Choice::Render(_, Some(line)) | Choice::Leave(line) => line,
        Choice::Render(_, None) => "",
    }
}

#[test]
fn main_or_the_landed_tree_or_nothing() {
    let repo = Repo::new("choose");
    let landed = repo.commit("source");
    let work = repo.work();
    let pick = |revision: &str, healed: bool, generated: &Generated| {
        choose(&env(), &work, &repo.record(revision), healed, generated).expect("choose")
    };
    let patterns = Generated::Patterns("out/*\n\nextra.yaml");
    let same = pick(&landed, true, &patterns);
    assert_eq!(same, Choice::Render(work.clone(), None));

    repo.commit("out/a/b.yaml");
    repo.commit("extra.yaml");
    let healed = pick(&landed, true, &patterns);
    assert!(
        said(&healed).contains("only in the generated tree"),
        "{healed:?}"
    );
    assert!(matches!(&healed, Choice::Render(dir, _) if *dir == work));

    // Without a clean heal, or with nothing declared generated, the landed tree itself is used.
    for (ok, generated) in [(false, &patterns), (true, &Generated::Nothing)] {
        let older = pick(&landed, ok, generated);
        assert!(said(&older).contains("not from main's"), "{older:?}");
        assert!(work.join(".landed/source").exists());
        assert!(!work.join(".landed/extra.yaml").exists());
        git(&work, &["worktree", "remove", "--force", ".landed"]);
    }

    // A declaration of the repository is asked instead of patterns.
    let declaration = repo.0.join("tree.sh");
    let text = "generated_path() { case $1 in out/* | extra.yaml) ;; *) return 1 ;; esac; }\n";
    fs::write(&declaration, text).expect("tree");
    let by_file = pick(&landed, true, &Generated::Declaration(&declaration));
    assert!(
        said(&by_file).contains("only in the generated tree"),
        "{by_file:?}"
    );

    repo.commit("hand.nix");
    let behind = pick(&landed, true, &patterns);
    assert!(said(&behind).contains("not from main's"), "{behind:?}");

    let foreign = "0123456789abcdef0123456789abcdef01234567";
    let left = pick(foreign, true, &patterns);
    assert!(
        matches!(&left, Choice::Leave(line) if line.contains("not an ancestor")),
        "{left:?}"
    );
}

#[test]
fn an_unreadable_record_publishes_nothing() {
    let repo = Repo::new("record");
    repo.commit("source");
    let record = repo.0.join("landed.json");
    for text in [
        "",
        "{}",
        "not json",
        r#"{"sourceRevision":"abc"}"#,
        r#"{"sourceRevision":null}"#,
    ] {
        fs::write(&record, text).expect("record");
        assert_eq!(landed_revision(&record), None, "{text}");
        let choice =
            choose(&env(), &repo.work(), &record, true, &Generated::Nothing).expect("choose");
        assert!(said(&choice).contains("unreadable"), "{choice:?}");
    }
    assert_eq!(landed_revision(&repo.0.join("absent")), None);
}
