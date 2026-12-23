//! The environment a publication job gives its `git`, `ssh` and `nix` processes: the ports of
//! `forgejo-git-auth.sh`, the input-key setup over SSH and `nix-config.sh`. Which forge, user,
//! repository, key and caches is given by the caller; none is built in.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// The environment of the job's processes.
pub type Env = BTreeMap<String, String>;

/// A name that can stand in the credential helper, an ssh configuration or a git setting.
fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_:".contains(&b))
}

fn mode(path: &Path, mode: u32) -> Result<(), String> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Git reads the token of `<credentials>/forgejo-token` for https requests to `hosts` and to
/// nothing else, through a helper written beside it; the token never enters a configuration value.
/// The helper takes the user name from `FORGEJO_GIT_USERNAME`.
pub fn git_auth(env: &mut Env, credentials: &Path, hosts: &[&str]) -> Result<(), String> {
    if !credentials.is_absolute() {
        return Err("Forgejo credential directory must be absolute".to_string());
    }
    if hosts.is_empty() || !hosts.iter().all(|h| plain_name(h)) {
        return Err(format!("Forgejo host names are not usable: {hosts:?}"));
    }
    if env.get("FORGEJO_GIT_USERNAME").is_none_or(String::is_empty) {
        return Err("FORGEJO_GIT_USERNAME is not set".to_string());
    }
    let token = credentials.join("forgejo-token");
    if fs::metadata(&token).map_or(true, |m| m.len() == 0) {
        return Err(format!(
            "Forgejo credential is unavailable: {}",
            token.display()
        ));
    }
    let count = env.get("GIT_CONFIG_COUNT").map_or("", String::as_str);
    let mut count: u32 = if count.is_empty() {
        0
    } else {
        count
            .parse()
            .map_err(|_| format!("GIT_CONFIG_COUNT is not a number: '{count}'"))?
    };
    let helper = credentials.join("forgejo-credential-helper");
    let script = format!(
        r#"#!/bin/sh
[ "${{1:-}}" = get ] || exit 0
protocol= host=
while IFS='=' read -r key value; do
  case "$key" in
    protocol) protocol=$value ;;
    host) host=$value ;;
  esac
done
[ "$protocol" = https ] || exit 0
case "$host" in {}) ;; *) exit 0 ;; esac
printf 'username=%s\npassword=' "$FORGEJO_GIT_USERNAME"
cat "$FORGEJO_TOKEN_FILE"
printf '\n'
"#,
        hosts.join("|")
    );
    mode(&token, 0o600)?;
    fs::write(&helper, script).map_err(|e| format!("{}: {e}", helper.display()))?;
    mode(&helper, 0o700)?;
    env.insert("FORGEJO_TOKEN_FILE".into(), token.display().to_string());
    env.insert(
        "FORGEJO_CREDENTIAL_HELPER".into(),
        helper.display().to_string(),
    );
    // Added behind what is configured already; the empty value first clears inherited helpers.
    for host in hosts {
        for value in ["", "!sh \"$FORGEJO_CREDENTIAL_HELPER\""] {
            env.insert(
                format!("GIT_CONFIG_KEY_{count}"),
                format!("credential.https://{host}.helper"),
            );
            env.insert(format!("GIT_CONFIG_VALUE_{count}"), value.into());
            count += 1;
        }
    }
    env.insert("GIT_CONFIG_COUNT".into(), count.to_string());
    env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
    Ok(())
}

/// Nothing is pushed anywhere but to `url`: the clone's push addresses must be exactly that one.
pub fn assert_push_remote(env: &Env, clone: &Path, url: &str) -> Result<(), String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(clone)
        .args(["remote", "get-url", "--push", "--all", "origin"])
        .env_clear()
        .envs(env)
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if out.status.success() && String::from_utf8_lossy(&out.stdout).trim_end_matches('\n') == url {
        Ok(())
    } else {
        Err("refusing publication outside the canonical Infra remote".to_string())
    }
}

/// A read-only key for one private input, reached as `ssh` host `alias`.
pub struct InputKey<'a> {
    pub alias: &'a str,
    pub host: &'a str,
    pub key: &'a Path,
}

/// Write `<state>/config` with the alias (once) and point git's `ssh` at it. A server that stalls
/// fails in about a minute.
pub fn input_ssh(env: &mut Env, state: &Path, input: &InputKey) -> Result<(), String> {
    if fs::File::open(input.key).is_err() {
        return Err(format!("input key is unavailable: {}", input.key.display()));
    }
    if !state.is_absolute() {
        return Err(format!(
            "input SSH requires an absolute state directory: {}",
            state.display()
        ));
    }
    if !plain_name(input.alias) || !plain_name(input.host) {
        return Err(format!(
            "input SSH names are not usable: {:?} {:?}",
            input.alias, input.host
        ));
    }
    fs::create_dir_all(state).map_err(|e| format!("{}: {e}", state.display()))?;
    mode(state, 0o700)?;
    let config = state.join("config");
    let unwritable = |e: std::io::Error| format!("{}: {e}", config.display());
    let mut file = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&config)
        .map_err(unwritable)?;
    mode(&config, 0o600)?;
    let header = format!("Host {}", input.alias);
    let present = fs::read_to_string(&config)
        .map_err(unwritable)?
        .lines()
        .any(|l| l == header);
    if !present {
        write!(
            file,
            "\n{header}\n  HostName {}\n  User git\n  IdentityFile {}\n  IdentitiesOnly yes\n  StrictHostKeyChecking accept-new\n  UserKnownHostsFile {}/known_hosts\n",
            input.host,
            input.key.display(),
            state.display()
        )
        .map_err(unwritable)?;
    }
    env.insert(
        "GIT_SSH_COMMAND".into(),
        format!(
            "ssh -o ConnectTimeout=20 -o ServerAliveInterval=15 -o ServerAliveCountMax=4 -F {}",
            config.display()
        ),
    );
    Ok(())
}

/// The substituters that answer, in the given order. A cache over http(s) is asked for
/// `nix-cache-info` for at most three seconds; anything else is local and kept.
fn reachable(configured: &str) -> Vec<&str> {
    let agent = crate::ci_gate::agent(Duration::from_secs(3));
    configured
        .split_whitespace()
        .filter(|sub| {
            if !sub.starts_with("http://") && !sub.starts_with("https://") {
                return true;
            }
            let url = format!("{}/nix-cache-info", sub.strip_suffix('/').unwrap_or(sub));
            let answers = agent.get(&url).call().is_ok();
            if !answers {
                eprintln!("nix-config: substituter {sub} does not answer; dropped for this run");
            }
            answers
        })
        .collect()
}

/// Set `NIX_CONFIG` for the job. A client of the store daemon (`NIX_REMOTE=daemon`) only hands the
/// daemon's own substituters back without the dead ones. A job that works on the store itself takes
/// `FLEET_NIX_SUBSTITUTERS` and `FLEET_NIX_TRUSTED_KEYS`, with `NIX_EXTRA_SUBSTITUTER` in front.
pub fn nix_config(env: &mut Env) -> Result<(), String> {
    let get = |env: &Env, name: &str| env.get(name).filter(|v| !v.is_empty()).cloned();
    let (cache, keep, free) = if env.get("NIX_REMOTE").map(String::as_str) == Some("daemon") {
        let configured = Command::new("nix")
            .args(["config", "show", "substituters"])
            .env_clear()
            .envs(&*env)
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map_or_else(String::new, |out| {
                String::from_utf8_lossy(&out.stdout).into_owned()
            });
        let alive = reachable(&configured).join(" ");
        let cache = if alive.is_empty() {
            String::new()
        } else {
            format!("substituters = {alive}")
        };
        (cache, "", "")
    } else {
        let need = |name: &str| get(env, name).ok_or_else(|| format!("{name} is not set"));
        let listed = need("FLEET_NIX_SUBSTITUTERS")?;
        let keys = need("FLEET_NIX_TRUSTED_KEYS")?;
        let first = get(env, "NIX_EXTRA_SUBSTITUTER").map_or_else(String::new, |s| s + " ");
        (
            format!("substituters = {first}{listed}\ntrusted-public-keys = {keys}"),
            "keep-outputs = true",
            "min-free = 10737418240\nmax-free = 53687091200",
        )
    };
    env.insert(
        "NIX_CONFIG".into(),
        format!("experimental-features = nix-command flakes\n{cache}\nmax-jobs = 16\ncores = 2\neval-cores = 4\n{keep}\n{free}"),
    );
    Ok(())
}
