//! The job's git, ssh and nix environment, with invented hosts and a made-up token.

use std::fs;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use nixdeploy::job_env::{assert_push_remote, git_auth, input_ssh, nix_config, Env, InputKey};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("job-env-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        Dir(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn base() -> Env {
    [
        ("PATH", std::env::var("PATH").unwrap_or_default()),
        ("GIT_CONFIG_GLOBAL", "/dev/null".to_string()),
        ("GIT_CONFIG_NOSYSTEM", "1".to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

fn git(env: &Env, args: &[&str], input: &str) -> String {
    let mut child = Command::new("git")
        .args(args)
        .env_clear()
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("git");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(input.as_bytes())
        .expect("write");
    String::from_utf8_lossy(&child.wait_with_output().expect("wait").stdout).into_owned()
}

#[test]
fn git_gets_the_token_for_the_given_https_hosts_only() {
    let dir = Dir::new("auth");
    let mut env = base();
    env.insert("GIT_CONFIG_COUNT".into(), "1".into());
    env.insert("GIT_CONFIG_KEY_0".into(), "test.prior".into());
    env.insert("GIT_CONFIG_VALUE_0".into(), "retained".into());
    env.insert("FORGEJO_GIT_USERNAME".into(), "someone".into());
    let hosts = ["git.example.invalid", "forge.example.invalid"];
    assert!(git_auth(&mut env, &dir.0, &hosts)
        .expect_err("no token")
        .starts_with("Forgejo credential is unavailable"));
    fs::write(dir.0.join("forgejo-token"), "made-up-token\n").expect("token");
    git_auth(&mut env, &dir.0, &hosts).expect("auth");
    assert_eq!(git(&env, &["config", "test.prior"], ""), "retained\n");
    for host in hosts {
        let got = git(
            &env,
            &["credential", "fill"],
            &format!("protocol=https\nhost={host}\n\n"),
        );
        assert!(
            got.contains("username=someone\n") && got.contains("password=made-up-token\n"),
            "{got}"
        );
    }
    for query in [
        "protocol=https\nhost=other.invalid\n\n",
        "protocol=http\nhost=git.example.invalid\n\n",
        "protocol=https\nhost=git.example.invalid:443\n\n",
        "protocol=https\nhost=git.example.invalid.other\n\n",
    ] {
        let got = git(&env, &["credential", "fill"], query);
        assert!(!got.contains("made-up-token"), "{query}{got}");
    }
    assert!(env.values().all(|v| !v.contains("made-up-token")));
    let mode = fs::metadata(dir.0.join("forgejo-token"))
        .expect("meta")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    for bad in [&["a b"][..], &["x) ;; *"][..], &[][..]] {
        assert!(git_auth(&mut env, &dir.0, bad).is_err(), "{bad:?}");
    }
    assert!(git_auth(&mut env, std::path::Path::new("relative"), &hosts).is_err());
}

#[test]
fn only_the_canonical_push_address_is_accepted() {
    let dir = Dir::new("remote");
    let env = base();
    let url = "https://git.example.invalid/o/r.git";
    let repo = dir.0.to_str().expect("utf8");
    git(&env, &["init", "-q", repo], "");
    git(&env, &["-C", repo, "remote", "add", "origin", url], "");
    assert_push_remote(&env, &dir.0, url).expect("canonical");
    for add in [url, "https://other.invalid/o/r.git"] {
        git(
            &env,
            &["-C", repo, "config", "--add", "remote.origin.pushurl", add],
            "",
        );
    }
    assert!(assert_push_remote(&env, &dir.0, url).is_err());
}

#[test]
fn the_input_alias_is_written_once() {
    let dir = Dir::new("ssh");
    let key = dir.0.join("input-key");
    let state = dir.0.join("ssh");
    let input = InputKey {
        alias: "forge-input",
        host: "forge.example.invalid",
        key: &key,
    };
    let mut env = base();
    assert!(input_ssh(&mut env, &state, &input).is_err());
    fs::write(&key, "not a key\n").expect("key");
    input_ssh(&mut env, &state, &input).expect("first");
    input_ssh(&mut env, &state, &input).expect("second");
    let config = fs::read_to_string(state.join("config")).expect("config");
    assert_eq!(config.matches("Host forge-input\n").count(), 1);
    assert!(config.contains(&format!("  IdentityFile {}\n", key.display())));
    assert!(env["GIT_SSH_COMMAND"].ends_with(&format!("-F {}/config", state.display())));
    assert_eq!(
        fs::metadata(&state).expect("meta").permissions().mode() & 0o777,
        0o700
    );
}

#[test]
fn a_daemon_client_loses_the_dead_cache_and_adds_none() {
    let dir = Dir::new("nix");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let alive = format!("http://{}/cache", listener.local_addr().expect("addr"));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let _ = stream.read(&mut [0; 2048]);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });
    let nix = dir.0.join("nix");
    fs::write(
        &nix,
        format!("#!/bin/sh\necho '{alive} http://127.0.0.1:1 file:///cache'\n"),
    )
    .expect("stub");
    fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).expect("mode");
    let mut env = base();
    env.insert(
        "PATH".into(),
        format!("{}:{}", dir.0.display(), env["PATH"]),
    );
    env.insert("NIX_REMOTE".into(), "daemon".into());
    // The stub is found through the job's own PATH.
    nix_config(&mut env).expect("daemon");
    assert_eq!(
        env["NIX_CONFIG"],
        format!("experimental-features = nix-command flakes\nsubstituters = {alive} file:///cache\nmax-jobs = 16\ncores = 2\neval-cores = 4\n\n")
    );
    env.remove("NIX_REMOTE");
    assert_eq!(
        nix_config(&mut env).expect_err("unset"),
        "FLEET_NIX_SUBSTITUTERS is not set"
    );
    env.insert(
        "FLEET_NIX_SUBSTITUTERS".into(),
        "https://one.invalid https://two.invalid".into(),
    );
    env.insert("FLEET_NIX_TRUSTED_KEYS".into(), "one:AAAA".into());
    env.insert(
        "NIX_EXTRA_SUBSTITUTER".into(),
        "https://first.invalid".into(),
    );
    nix_config(&mut env).expect("own store");
    assert_eq!(
        env["NIX_CONFIG"],
        "experimental-features = nix-command flakes\nsubstituters = https://first.invalid https://one.invalid https://two.invalid\ntrusted-public-keys = one:AAAA\nmax-jobs = 16\ncores = 2\neval-cores = 4\nkeep-outputs = true\nmin-free = 10737418240\nmax-free = 53687091200"
    );
}
