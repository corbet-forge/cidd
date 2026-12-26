//! What the tests of this module share.

use std::fs;
use std::path::{Path, PathBuf};

use super::realize::{Built, Nix};

pub fn tmp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cdpl-fleet-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::canonicalize(dir).unwrap()
}

pub fn built(id: &str, target: &str) -> Built {
    Built {
        id: id.into(),
        label: id.into(),
        target: target.into(),
    }
}

/// Records the calls and answers every read with `answer`.
#[derive(Default)]
pub struct Recorder {
    pub calls: Vec<String>,
    pub answer: String,
}

impl Nix for Recorder {
    fn run(&mut self, args: &[String]) -> bool {
        self.calls.push(args.join(" "));
        true
    }

    fn read(&mut self, args: &[String]) -> Option<String> {
        self.calls.push(args.join(" "));
        Some(self.answer.clone())
    }

    fn dry_run(&mut self, _: &[String]) -> (bool, String) {
        (true, String::new())
    }

    fn add_file(&mut self, _: &Path, name: &str, out_link: &Path) -> bool {
        self.calls.push(format!("add-file {name}"));
        std::os::unix::fs::symlink(format!("/nix/store/0-{name}"), out_link).is_ok()
    }

    fn add_root(&mut self, _: &Path, store_path: &str) -> bool {
        self.calls.push(format!("add-root {store_path}"));
        true
    }
}
