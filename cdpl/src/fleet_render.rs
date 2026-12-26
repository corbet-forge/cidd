//! `nixdeploy fleet-render`: render a cluster's configuration from the newest main, keep the
//! generated tree of that repository true, and publish the render for the cluster. The port of
//! `fleet-render.sh`; the steps are the other modules of this crate and the repository's own
//! programs (`nix run .#nixidy`, `nix run .#render-heal`, its publish script).
//!
//! It runs one at a time behind a lease, clones main only once it owns it, and publishes nothing
//! when a step fails. Keys are never read here: their paths are handed to the publish script.

use std::os::unix::process::ExitStatusExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::ci_gate::{CiGate, Refusal};
use crate::job::{cron_slot_is_full, require_memory, Scratch};
use crate::job_env::{assert_push_remote, git_auth, input_ssh, nix_config, Env, InputKey};
use crate::lease::{Lease, Settings};
use crate::render_source::{choose, Choice, Generated};

pub const USAGE: &str = "usage: nixdeploy fleet-render

Settings (environment):
  required  FLEET_RENDER_REPO            the repository that is cloned (main) and pushed to
            FLEET_RENDER_ENV             the environment `nix run .#nixidy -- switch` renders
            FLEET_RENDER_MARKER          file in the clone that switches publishing on
            FLEET_RENDER_PUBLISH_SCRIPT  script in the clone that publishes a rendered tree
            FLEET_FORGE_HOSTS            hosts the forge token is offered to (https)
            FORGEJO_GIT_USERNAME         the user of that token
            FLEET_INPUT_SSH_ALIAS, FLEET_INPUT_SSH_HOST, FLEET_INPUT_SSH_KEY
                                         the private input's ssh alias, host and key file. The
                                         key is a path below the credential directory (not
                                         absolute, no `..`); the job removes it when it ends
  optional  CI_CREDENTIALS_DIR           default ./.ci-credentials (forgejo-token,
                                         workloads-signing-key, workloads-deploy-key)
            FLEET_GENERATED_TREE         file in the clone defining `generated_path PATH`;
                                         without it RENDER_GENERATED_PATTERNS
            FLEET_RENDER_LOCK            default /var/lib/nixdeploy/locks/fleet-render-lock
            FLEET_LANDED_RECORD          default /var/lib/nixdeploy/landed-revision.json
            the settings of `ci-gate`, of the memory check (CI_MIN_AVAILABLE_MB,
            CI_MAX_IO_PSI_AVG10) and of the nix settings (NIX_REMOTE, FLEET_NIX_*)
Exit: 0 done or nothing to do; 75 try again later; 129/130/143 interrupted; 2 wrong settings;
else the status of the step that failed.";

const REQUIRED: [&str; 9] = [
    "FLEET_RENDER_REPO",
    "FLEET_RENDER_ENV",
    "FLEET_RENDER_MARKER",
    "FLEET_RENDER_PUBLISH_SCRIPT",
    "FLEET_FORGE_HOSTS",
    "FORGEJO_GIT_USERNAME",
    "FLEET_INPUT_SSH_ALIAS",
    "FLEET_INPUT_SSH_HOST",
    "FLEET_INPUT_SSH_KEY",
];

/// The signal that asked the job to stop, 0 before one did.
static SIGNAL: LazyLock<Arc<AtomicUsize>> = LazyLock::new(Arc::default);

/// From here on HUP, INT and TERM are remembered and acted on when the running step has ended: it
/// may still be writing.
fn catch_signals() {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    for signal in [SIGHUP, SIGINT, SIGTERM] {
        // A job that cannot hear the request to stop would be cut off in the middle of a step.
        signal_hook::flag::register_usize(signal, Arc::clone(&SIGNAL), signal as usize)
            .expect("catching HUP, INT and TERM");
    }
}

fn interrupted() -> Option<u8> {
    match SIGNAL.load(Ordering::SeqCst) {
        0 => None,
        signal => Some(128 + signal as u8),
    }
}

/// What has to be taken away again, whatever ends the run. The fields go in this order after the
/// keys: the scratch directory, then the lease.
struct Held {
    ssh_state: Option<PathBuf>,
    key: Option<PathBuf>,
    scratch: Option<Scratch>,
    _lease: Lease,
}

impl Drop for Held {
    fn drop(&mut self) {
        if interrupted().is_some() {
            if let Some(scratch) = &mut self.scratch {
                scratch.interrupted = true;
            }
            return;
        }
        if let Some(state) = &self.ssh_state {
            let _ = std::fs::remove_file(state.join("config"));
            let _ = std::fs::remove_file(state.join("known_hosts"));
            let _ = std::fs::remove_dir(state);
        }
        if let Some(key) = &self.key {
            let shredded = Command::new("shred")
                .arg("-u")
                .arg(key)
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !shredded {
                let _ = std::fs::remove_file(key);
            }
        }
    }
}

fn status_code(status: ExitStatus) -> u8 {
    match status.code() {
        Some(code) => code as u8,
        None => 128 + status.signal().unwrap_or(0) as u8,
    }
}

/// No further step starts once the job was asked to stop.
fn go_on() -> Result<(), u8> {
    interrupted().map_or(Ok(()), Err)
}

/// Run one step with the job's environment.
fn run(env: &Env, dir: Option<&Path>, program: &str, args: &[&str]) -> Result<u8, u8> {
    go_on()?;
    let mut command = Command::new(program);
    command.args(args).env_clear().envs(env);
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    let status = command.status();
    go_on()?;
    match status {
        Ok(status) => Ok(status_code(status)),
        Err(e) => {
            eprintln!("fleet-render: cannot run {program}: {e}");
            Err(127)
        }
    }
}

/// A step that has to succeed.
fn must(env: &Env, dir: Option<&Path>, program: &str, args: &[&str]) -> Result<(), u8> {
    match run(env, dir, program, args)? {
        0 => Ok(()),
        code => Err(code),
    }
}

fn say(message: impl std::fmt::Display) -> u8 {
    eprintln!("{message}");
    1
}

fn render(mut env: Env, cwd: &Path) -> Result<(), u8> {
    let get = |env: &Env, name: &str| env.get(name).filter(|v| !v.is_empty()).cloned();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let created = get(&env, "CI_PIPELINE_CREATED");
    if get(&env, "CI_PIPELINE_EVENT").as_deref() == Some("cron")
        && !cron_slot_is_full(created.as_deref(), now)
    {
        println!("FLEET_RENDER_SKIPPED event=cron: a freshness slot of the 15-minute cron, the render backstop runs once an hour");
        return Ok(());
    }
    for name in REQUIRED {
        if get(&env, name).is_none() {
            eprintln!("fleet-render: {name} is not set");
            return Err(2);
        }
    }
    let value = |env: &Env, name: &str| get(env, name).unwrap_or_default();
    // The key file is shredded at the end: only one the job was handed, below the credentials.
    let key_name = PathBuf::from(value(&env, "FLEET_INPUT_SSH_KEY"));
    if !key_name
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        eprintln!(
            "fleet-render: FLEET_INPUT_SSH_KEY must be a path below the credential directory"
        );
        return Err(2);
    }

    // Nothing is published for a commit CI has not passed.
    let gate = CiGate::new(env.clone().into_iter().collect());
    let commit = value(&env, "CI_COMMIT_SHA");
    gate.commit(&commit, None, None)
        .and_then(|()| gate.also(&commit))
        .map_err(|refusal| {
            if let Refusal::Wrong(why) = &refusal {
                eprintln!("{why}");
            }
            refusal.exit_code()
        })?;

    // One render at a time; a contender waits and then clones the newest main.
    let lock = get(&env, "FLEET_RENDER_LOCK")
        .unwrap_or_else(|| "/var/lib/nixdeploy/locks/fleet-render-lock".to_string());
    let settings = Settings {
        wait_timeout: 1800,
        orphan_grace: 180,
        ..Settings::new(lock)
    };
    let lease = Lease::acquire(&settings, &mut |note| println!("{note}")).map_err(|e| {
        eprintln!("{e}");
        e.exit_code()
    })?;
    catch_signals();
    let mut held = Held {
        ssh_state: None,
        key: None,
        scratch: None,
        _lease: lease,
    };

    require_memory(
        Path::new("/proc"),
        get(&env, "CI_MIN_AVAILABLE_MB").as_deref(),
        get(&env, "CI_MAX_IO_PSI_AVG10").as_deref(),
    )
    .map_err(|refused| {
        eprintln!("{}", refused.message);
        refused.code
    })?;
    nix_config(&mut env).map_err(say)?;

    let credentials =
        get(&env, "CI_CREDENTIALS_DIR").map_or_else(|| cwd.join(".ci-credentials"), PathBuf::from);
    env.insert(
        "CI_CREDENTIALS_DIR".into(),
        credentials.display().to_string(),
    );
    let hosts = value(&env, "FLEET_FORGE_HOSTS");
    git_auth(
        &mut env,
        &credentials,
        &hosts.split_whitespace().collect::<Vec<_>>(),
    )
    .map_err(say)?;
    let key = credentials.join(&key_name);
    let ssh_state = credentials.join("ssh");
    held.key = Some(key.clone());
    held.ssh_state = Some(ssh_state.clone());
    env.insert("NIX_SSH_DIR".into(), ssh_state.display().to_string());
    let (alias, host) = (
        value(&env, "FLEET_INPUT_SSH_ALIAS"),
        value(&env, "FLEET_INPUT_SSH_HOST"),
    );
    let input = InputKey {
        alias: &alias,
        host: &host,
        key: &key,
    };
    input_ssh(&mut env, &ssh_state, &input).map_err(say)?;

    let tmp = get(&env, "TMPDIR").unwrap_or_else(|| "/tmp".to_string());
    let scratch = Scratch::create(Path::new(&tmp), "infra-render")
        .map_err(|e| say(format!("fleet-render: no scratch directory in {tmp}: {e}")))?;
    let work = scratch.path().to_path_buf();
    held.scratch = Some(scratch);
    let tree = work.display().to_string();

    let repo = value(&env, "FLEET_RENDER_REPO");
    println!("== cloning {repo} ==");
    // Deep enough to answer whether the landed revision is an ancestor of main.
    let clone = ["clone", "--depth", "200", "--branch", "main", &repo, &tree];
    must(&env, None, "git", &clone)?;

    let name = value(&env, "FLEET_RENDER_ENV");
    println!("== render .#{name} ==");
    let switch = format!(".#{name}");
    let nixidy = ["run", ".#nixidy", "--", "switch", &switch];
    must(&env, Some(&work), "nix", &nixidy)?;

    // The one writer of the generated tree; 3 means it had nothing to push.
    assert_push_remote(&env, &work, &repo).map_err(say)?;
    let heal = ["run", ".#render-heal", "--", "--rendered", "--push"];
    let healed = run(&env, Some(&work), "nix", &heal)?;
    if healed != 0 && healed != 3 {
        return Err(say(format!("fleet-render: the generated tree cannot heal itself (render-heal exit {healed}); nothing is published")));
    }

    let marker = value(&env, "FLEET_RENDER_MARKER");
    if work.join(&marker).exists() {
        publish(&env, &work, &credentials, healed == 0)?;
    } else {
        println!("render to workloads: switched off (no {marker} on main)");
    }
    println!("== fleet-render complete ==");
    Ok(())
}

/// Publish the render of the tree that runs ahead of no host.
fn publish(env: &Env, work: &Path, credentials: &Path, healed: bool) -> Result<(), u8> {
    let get = |name: &str| env.get(name).filter(|v| !v.is_empty());
    let record = get("FLEET_LANDED_RECORD").map_or_else(
        || PathBuf::from("/var/lib/nixdeploy/landed-revision.json"),
        PathBuf::from,
    );
    let declaration = get("FLEET_GENERATED_TREE").map(|file| work.join(file));
    let generated = match (&declaration, get("RENDER_GENERATED_PATTERNS")) {
        (Some(file), _) => Generated::Declaration(file),
        (None, Some(patterns)) => Generated::Patterns(patterns),
        (None, None) => Generated::Nothing,
    };
    let source = match choose(env, work, &record, healed, &generated).map_err(say)? {
        Choice::Leave(line) => {
            println!("{line}");
            return Ok(());
        }
        Choice::Render(source, line) => {
            if let Some(line) = line {
                println!("{line}");
            }
            source
        }
    };
    println!("== publish the render to workloads (one commit, signed with the CI key) ==");
    let tree = work.display().to_string();
    // gnupg from the clone's pinned nixpkgs: the host profile has none.
    go_on()?;
    let out = Command::new("nix")
        .args(["build", "--no-link", "--print-out-paths", "--inputs-from"])
        .args([tree.as_str(), "nixpkgs#gnupg^out"])
        .env_clear()
        .envs(env)
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| say(format!("fleet-render: cannot run nix: {e}")))?;
    go_on()?;
    if !out.status.success() {
        return Err(status_code(out.status));
    }
    let gnupg = String::from_utf8_lossy(&out.stdout)
        .trim_end_matches('\n')
        .to_string();
    let mut env = env.clone();
    let path = env.get("PATH").cloned().unwrap_or_default();
    env.insert("PATH".into(), format!("{gnupg}/bin:{path}"));
    for (name, file) in [
        ("WORKLOADS_SIGNING_KEY_FILE", "workloads-signing-key"),
        ("WORKLOADS_DEPLOY_KEY_FILE", "workloads-deploy-key"),
    ] {
        env.insert(name.into(), credentials.join(file).display().to_string());
    }
    let script = work.join(
        env.get("FLEET_RENDER_PUBLISH_SCRIPT")
            .cloned()
            .unwrap_or_default(),
    );
    let (script, source) = (script.display().to_string(), source.display().to_string());
    must(&env, None, "bash", &[&script, &source])
}

/// The command line: `args` after `fleet-render`. Returns the exit code.
pub fn main(args: &[String]) -> u8 {
    if !args.is_empty() {
        let help = args.iter().any(|a| a == "-h" || a == "--help");
        if help {
            println!("{USAGE}");
            return 0;
        }
        eprintln!("{USAGE}");
        return 64;
    }
    let env: Env = std::env::vars().collect();
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(e) => {
            eprintln!("fleet-render: no working directory: {e}");
            return 1;
        }
    };
    match render(env, &cwd) {
        Ok(()) => interrupted().unwrap_or(0),
        Err(code) => code,
    }
}
