//! The restart as a state and an action (`receiver.restart`).
//!
//! A live switch cannot replace the running kernel. A receiver with `restart` configured records
//! that as `restartRequired`, and `nixdeploy restart` (started by the machine's own timer, so
//! the hour is declared there) restarts it when nothing speaks against it. `restartSent` is on disk
//! before the machine is told to restart. The new boot is `startVerified` once the publication
//! run in it passed, or `startFailed` when the machine came up with another kernel (its boot way
//! back did that): the target is then pinned like a rejected one and its kernel is not tried
//! again.

use super::*;

const RESTART_STATE_VERSION: u32 = 1;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RestartConfig {
    /// Restarts the machine, e.g. `systemctl reboot`.
    pub command: String,
    /// Exits zero when the running system is able to end a restart that hangs. Without that
    /// nobody restarts a machine that has no one at its keyboard.
    pub armed: String,
    /// The operator's own question before a restart; non-zero means not now.
    #[serde(default)]
    pub gate: Option<String>,
    /// Exits zero once the running boot is confirmed (boot counting). Until then a restart that
    /// was sent is not `startVerified`, because the machine may still fall back.
    #[serde(default)]
    pub confirmed: Option<String>,
    #[serde(default = "default_booted")]
    pub booted_path: PathBuf,
}

fn default_booted() -> PathBuf {
    PathBuf::from("/run/booted-system")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RestartPhase {
    RestartRequired,
    RestartSent,
    StartVerified,
    StartFailed,
}

/// What only a new start replaces: the kernel image and the module tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kernel {
    pub image: String,
    pub modules: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestartState {
    version: u32,
    plane: String,
    pub phase: Option<RestartPhase>,
    /// The closure the phase is about, and its kernel.
    #[serde(default)]
    pub system: String,
    #[serde(default)]
    pub kernel: Option<Kernel>,
    /// When the restart became required.
    #[serde(default)]
    pub since: u64,
    /// `system` is installed for the next boot and not running: a target whose switch inhibitors
    /// differ is never switched to live.
    #[serde(default)]
    pub installed: bool,
    /// What ran when `system` was installed.
    #[serde(default)]
    pub installed_over: String,
    /// The boot `system` was installed in, or the restart was sent in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    /// Why the last attempt did not restart, or why the start failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Kernel images that were restarted into and did not start.
    #[serde(default)]
    pub failed_kernels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "restart", rename_all = "camelCase")]
pub enum RestartOutcome {
    Sent { system: String },
    NotNeeded,
    Waiting { reason: String },
    Failed { detail: String },
}

impl RestartOutcome {
    /// Not restarting for a stated reason is the machine working as declared, not an error.
    pub fn exit_code(&self) -> u8 {
        match self {
            RestartOutcome::Failed { .. } => 1,
            _ => 0,
        }
    }
}

fn state_path(cfg: &ReceiverConfig) -> PathBuf {
    cfg.state_directory
        .join(format!("restart-{}.json", cfg.plane.name))
}

/// The restart state of this plane; an unreadable one is an error, so that a failed start can
/// not be forgotten by a damaged file.
pub fn load(cfg: &ReceiverConfig) -> Result<RestartState, String> {
    let path = state_path(cfg);
    let empty = RestartState {
        version: RESTART_STATE_VERSION,
        plane: cfg.plane.name.clone(),
        phase: None,
        system: String::new(),
        kernel: None,
        since: 0,
        installed: false,
        installed_over: String::new(),
        boot_id: None,
        reason: None,
        failed_kernels: Vec::new(),
    };
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(empty),
        Err(e) => return Err(format!("reading {}: {}", path.display(), e)),
    };
    let state: RestartState =
        serde_json::from_slice(&bytes).map_err(|e| format!("parsing {}: {}", path.display(), e))?;
    if state.version != RESTART_STATE_VERSION || state.plane != cfg.plane.name {
        return Err(format!(
            "{} is not a version {} restart state of plane {:?}",
            path.display(),
            RESTART_STATE_VERSION,
            cfg.plane.name
        ));
    }
    Ok(state)
}

fn store(cfg: &ReceiverConfig, state: &RestartState) -> Result<(), String> {
    fs::create_dir_all(&cfg.state_directory)
        .map_err(|e| format!("preparing {}: {}", cfg.state_directory.display(), e))?;
    let mut bytes = serde_json::to_vec_pretty(state)
        .map_err(|e| format!("serializing restart state: {}", e))?;
    bytes.push(b'\n');
    let path = state_path(cfg);
    atomicfile::write_atomic(&path, &bytes, 0o600)
        .map_err(|e| format!("persisting {}: {}", path.display(), e))
}

/// The closure the machine booted, and its kernel.
fn booted(env: &dyn Env, restart: &RestartConfig) -> Result<(String, Kernel), String> {
    let system = env.resolve_link(&restart.booted_path)?;
    let kernel = env.kernel_of(&system)?;
    Ok((system, kernel))
}

fn booted_path(cfg: &ReceiverConfig) -> PathBuf {
    cfg.restart
        .as_ref()
        .map(|restart| restart.booted_path.clone())
        .unwrap_or_else(default_booted)
}

/// Whether `target` is already installed for the next boot over what runs now.
pub(super) fn is_installed(
    cfg: &ReceiverConfig,
    target: &str,
    current: &str,
) -> Result<bool, String> {
    let state = load(cfg)?;
    Ok(state.installed && state.system == target && state.installed_over == current)
}

/// Whether some target waits, installed, for a restart.
/// `running`: a target that runs by now does not count.
pub(super) fn waits_installed(cfg: &ReceiverConfig, running: Option<&str>) -> bool {
    load(cfg)
        .map(|state| state.installed && running != Some(state.system.as_str()))
        .unwrap_or(true)
}

/// `target` has just been installed for the next boot.
pub(super) fn installed(
    cfg: &ReceiverConfig,
    env: &dyn Env,
    target: &str,
    current: &str,
) -> Result<(), String> {
    let mut state = load(cfg)?;
    if !matches!(
        state.phase,
        Some(RestartPhase::RestartRequired | RestartPhase::RestartSent)
    ) {
        state.since = env.now_unix();
    }
    state.phase = Some(RestartPhase::RestartRequired);
    state.system = target.to_string();
    state.kernel = Some(env.kernel_of(target)?);
    state.installed = true;
    state.installed_over = current.to_string();
    state.boot_id = Some(env.boot_id()?);
    state.reason = None;
    store(cfg, &state)
}

/// The boot entry is the running system's again (another target was switched to, or the
/// publication went back): nothing waits installed any more.
pub(super) fn superseded(cfg: &ReceiverConfig) -> Result<(), String> {
    let mut state = load(cfg)?;
    if !state.installed {
        return Ok(());
    }
    state.installed = false;
    state.phase = None;
    state.boot_id = None;
    store(cfg, &state)
}

/// Before a run looks at the publication: did a restart end somewhere else than it was meant to?
/// Then the target is pinned here, or this very run would switch to it again. That is a restart
/// that was sent and came up on another kernel, or any restart after which an installed target is
/// not what booted.
pub(super) fn settle(cfg: &ReceiverConfig, env: &dyn Env) -> Result<(), String> {
    let mut state = load(cfg)?;
    let sent = state.phase == Some(RestartPhase::RestartSent);
    if !(sent || state.installed) || state.boot_id.as_deref() == Some(env.boot_id()?.as_str()) {
        return Ok(());
    }
    let system = env.resolve_link(&booted_path(cfg))?;
    if system == state.system {
        return Ok(());
    }
    let running = env.kernel_of(&system)?;
    let Some(wanted) = state.kernel.clone() else {
        return Err("the restart state names no kernel".to_string());
    };
    // A live switch between the send and the boot changes the system, not what was waited for.
    if !state.installed && running == wanted {
        return Ok(());
    }
    persist_rejected_target(cfg, &state.system, env.now_unix())?;
    let reason = format!(
        "{} did not start: the machine came up with {} and {}",
        state.system, system, running.image
    );
    eprintln!("nixdeploy: restart: {}", reason);
    if running.image != wanted.image {
        state.failed_kernels.push(wanted.image);
    }
    state.installed = false;
    state.phase = Some(RestartPhase::StartFailed);
    state.reason = Some(reason);
    store(cfg, &state)
}

/// After a run: what the machine still owes a restart for, and whether a sent one has arrived.
pub(super) fn observe(cfg: &ReceiverConfig, env: &dyn Env, run_passed: bool) -> Result<(), String> {
    let mut state = load(cfg)?;
    if cfg.restart.is_none() && !state.installed {
        return Ok(());
    }
    let current = activate::current_path(&cfg.activation).map_err(|e| e.to_string())?;

    if state.installed {
        if current != state.system {
            return Ok(());
        }
        // It runs: what is left is the ordinary account of a new system.
        state.installed = false;
        if state.phase == Some(RestartPhase::RestartRequired) {
            state.phase = None;
        }
        store(cfg, &state)?;
    }
    let Some(restart) = cfg.restart.as_ref() else {
        return Ok(());
    };
    let wanted = env.kernel_of(&current)?;
    let (_, booted) = booted(env, restart)?;

    if state.phase == Some(RestartPhase::RestartSent) {
        // `settle` has dealt with a start that ended elsewhere.
        let arrived = state.boot_id.as_deref() != Some(env.boot_id()?.as_str())
            && state.kernel.as_ref() == Some(&booted);
        let confirmed = || match restart.confirmed.as_deref() {
            Some(command) => activate::run_guard(command).is_ok(),
            None => true,
        };
        if !(arrived && run_passed && confirmed()) {
            return Ok(());
        }
        state.phase = Some(RestartPhase::StartVerified);
        state.reason = None;
        store(cfg, &state)?;
    }

    // A start that failed stays reported for as long as that kernel is what the machine wants.
    if state.failed_kernels.contains(&wanted.image) {
        state.phase = Some(RestartPhase::StartFailed);
        state.system = current;
        return store(cfg, &state);
    }

    if wanted == booted {
        // Restarted by hand, or the newer target needs none any more.
        if state.phase == Some(RestartPhase::RestartRequired) {
            state.phase = None;
            state.reason = None;
            store(cfg, &state)?;
        }
        return Ok(());
    }
    if state.phase == Some(RestartPhase::RestartRequired) && state.system == current {
        return Ok(());
    }
    if state.phase != Some(RestartPhase::RestartRequired) {
        state.since = env.now_unix();
    }
    state.phase = Some(RestartPhase::RestartRequired);
    state.system = current;
    state.kernel = Some(wanted);
    state.boot_id = None;
    state.reason = None;
    store(cfg, &state)
}

/// Why this machine must not be restarted now, if anything.
fn refusal(
    cfg: &ReceiverConfig,
    env: &dyn Env,
    restart: &RestartConfig,
    state: &RestartState,
    current: &str,
    next: &str,
    wanted: &Kernel,
) -> Result<Option<String>, String> {
    if state.failed_kernels.contains(&wanted.image) {
        return Ok(Some(format!(
            "the kernel {} did not start here before",
            wanted.image
        )));
    }
    let journal = transition::load(cfg)?;
    if journal.as_ref().is_some_and(|tx| tx.phase.is_unfinished()) {
        return Ok(Some("a transition is unfinished".to_string()));
    }
    if load_rejected_target(cfg)?.is_some_and(|rejected| rejected.target == current) {
        return Ok(Some("the running system was rejected".to_string()));
    }
    if load_converged(cfg).map(|record| record.target).as_deref() != Some(current) {
        return Ok(Some(
            "the running system has not passed this receiver's health gate".to_string(),
        ));
    }
    // A boot way back starts the booted system again: never across a change of state format.
    if journal.is_some_and(|tx| tx.target == current && tx.no_return_from.is_some()) {
        return Ok(Some(
            "the running system passed a point of no return".to_string(),
        ));
    }
    let booted = env.resolve_link(&restart.booted_path)?;
    let new = resolve_shipped(cfg, env, next)?;
    let old = resolve_shipped(cfg, env, &booted)?;
    if closure_epoch(&new) != closure_epoch(&old) {
        return Ok(Some(format!(
            "the state epoch changes from {} to {}: the way back would start an older format",
            closure_epoch(&old),
            closure_epoch(&new)
        )));
    }
    if let Err(detail) = activate::run_guard(&restart.armed) {
        return Ok(Some(format!(
            "nothing is armed to end a restart that hangs: {}",
            detail
        )));
    }
    if let Some(gate) = restart.gate.as_deref() {
        if let Err(detail) = activate::run_guard(gate) {
            return Ok(Some(format!("the restart gate says not now: {}", detail)));
        }
    }
    Ok(None)
}

fn attempt(cfg: &ReceiverConfig, env: &dyn Env) -> Result<RestartOutcome, String> {
    let Some(restart) = cfg.restart.as_ref() else {
        return Err("this receiver has no `restart` configured".to_string());
    };
    let _run_lock = transition::RunLock::acquire(cfg)?;
    settle(cfg, env)?;
    let mut state = load(cfg)?;
    let current = activate::current_path(&cfg.activation).map_err(|e| e.to_string())?;
    let installed = state.installed && state.system != current;
    let next = if installed {
        state.system.clone()
    } else {
        current.clone()
    };
    let wanted = env.kernel_of(&next)?;
    if !installed && wanted == booted(env, restart)?.1 {
        return Ok(RestartOutcome::NotNeeded);
    }
    let boot_id = env.boot_id()?;
    if state.phase != Some(RestartPhase::StartFailed) {
        if state.phase != Some(RestartPhase::RestartRequired) {
            state.since = env.now_unix();
        }
        state.phase = Some(RestartPhase::RestartRequired);
    }
    if let Some(reason) = refusal(cfg, env, restart, &state, &current, &next, &wanted)? {
        state.reason = Some(reason.clone());
        store(cfg, &state)?;
        return Ok(RestartOutcome::Waiting { reason });
    }
    state.phase = Some(RestartPhase::RestartSent);
    state.system = next.clone();
    state.kernel = Some(wanted);
    state.boot_id = Some(boot_id);
    state.reason = None;
    // On disk first: the machine may be gone before the command returns.
    store(cfg, &state)?;
    if let Err(detail) = activate::run_guard(&restart.command) {
        state.phase = Some(RestartPhase::RestartRequired);
        state.reason = Some(format!("the restart command failed: {}", detail));
        store(cfg, &state)?;
        return Err(format!("the restart command failed: {}", detail));
    }
    Ok(RestartOutcome::Sent { system: next })
}

pub(super) fn metrics(cfg: &ReceiverConfig) -> Option<crate::metrics::RestartMetrics> {
    let state = load(cfg).ok()?;
    if cfg.restart.is_none() && state.phase.is_none() {
        return None;
    }
    Some(crate::metrics::RestartMetrics {
        required_since: matches!(
            state.phase,
            Some(RestartPhase::RestartRequired | RestartPhase::RestartSent)
        )
        .then_some(state.since),
        failed: state.phase == Some(RestartPhase::StartFailed),
    })
}

/// `nixdeploy restart`.
pub fn run(config_path: &Path) -> RestartOutcome {
    run_with(config_path, &RealEnv::new())
}

pub fn run_with(config_path: &Path, env: &dyn Env) -> RestartOutcome {
    load_config(config_path)
        .and_then(|cfg| attempt(&cfg, env))
        .unwrap_or_else(|detail| RestartOutcome::Failed { detail })
}
