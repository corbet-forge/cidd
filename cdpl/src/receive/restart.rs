//! The restart as a state and an action (`receiver.restart`).
//!
//! A live switch cannot replace the running kernel. A receiver with `restart` configured records
//! that as `restartRequired`, and `nixdeploy restart` (started by the machine's own timer, so
//! the hour is declared there) restarts it when nothing speaks against it. `restartSent` is on disk
//! before the machine is told to restart. The new boot is `startVerified` once the publication
//! run in it passed and it is confirmed, or `startFailed` when the machine came up with another
//! system (its boot way back did that): the target is then pinned like a rejected one, and its
//! kernel, when that differs, is not tried again. A restart nobody here sent is judged the same.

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
    /// The publication no longer names the installed `system`: it is not restarted into.
    #[serde(default)]
    pub withdrawn: bool,
    /// The boot in which `system` was recorded or the restart into it was sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    /// Why the last attempt did not restart, or why the start failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Kernel images that were restarted into and did not start.
    #[serde(default)]
    pub failed_kernels: Vec<String>,
    /// The system that did not start and that the loader still starts next: until the system
    /// somebody chose instead is made the next boot (`keep_running_system`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader_holds: Option<String>,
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
        withdrawn: false,
        boot_id: None,
        reason: None,
        failed_kernels: Vec::new(),
        loader_holds: None,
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
    // The directory too: `restartSent` has to be there after the machine went down.
    atomicfile::write_atomic(&path, &bytes, 0o600)
        .and_then(|()| {
            fs::File::open(&cfg.state_directory)
                .and_then(|dir| dir.sync_all())
                .map_err(|e| e.to_string())
        })
        .map_err(|e| format!("persisting {}: {}", path.display(), e))
}

/// The closure the machine booted, and its kernel.
fn booted(cfg: &ReceiverConfig, env: &dyn Env) -> Result<(String, Kernel), String> {
    let system = env.resolve_link(&booted_path(cfg))?;
    let kernel = env.kernel_of(&system)?;
    Ok((system, kernel))
}

fn booted_path(cfg: &ReceiverConfig) -> PathBuf {
    cfg.restart
        .as_ref()
        .map(|restart| restart.booted_path.clone())
        .unwrap_or_else(default_booted)
}

/// Whether `target` is already installed for the next boot over what runs now. Without a phase that
/// is not certain any more (`putting_back`).
pub(super) fn is_installed(
    cfg: &ReceiverConfig,
    target: &str,
    current: &str,
) -> Result<bool, String> {
    let state = load(cfg)?;
    Ok(state.installed
        && state.phase.is_some()
        && state.system == target
        && state.installed_over == current)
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
    owe(&mut state, env);
    state.phase = Some(RestartPhase::RestartRequired);
    state.system = target.to_string();
    state.kernel = Some(env.kernel_of(target)?);
    state.installed = true;
    state.withdrawn = false;
    state.installed_over = current.to_string();
    state.loader_holds = None;
    state.boot_id = Some(env.boot_id()?);
    state.reason = None;
    store(cfg, &state)
}

/// A restart is owed since now, unless one already is.
fn owe(state: &mut RestartState, env: &dyn Env) {
    if state.since == 0 {
        state.since = env.now_unix();
    }
}

/// An activation or an install is about to write the loader: whatever this state says it holds
/// may be gone afterwards, also when that fails. `observe` records anew what is true then. The
/// age of an owed restart stays.
pub(super) fn forget(cfg: &ReceiverConfig) -> Result<(), String> {
    let mut state = load(cfg)?;
    if matches!(state.phase, None | Some(RestartPhase::StartFailed)) && !state.installed {
        return Ok(());
    }
    state.phase = None;
    state.installed = false;
    state.withdrawn = false;
    state.system = String::new();
    state.kernel = None;
    state.boot_id = None;
    state.reason = None;
    store(cfg, &state)
}

/// The running system is about to be made the next boot again. Until that has worked the loader may
/// hold either system: the installed one is not to blame for a start that ends elsewhere.
pub(super) fn putting_back(cfg: &ReceiverConfig) -> Result<(), String> {
    let mut state = load(cfg)?;
    state.phase = None;
    store(cfg, &state)
}

/// The publication names `target`: an installed system it no longer names is not restarted into.
pub(super) fn published(cfg: &ReceiverConfig, target: &str) -> Result<(), String> {
    let mut state = load(cfg)?;
    // Without a phase (`putting_back`) it has to be installed again first.
    if !state.installed || state.phase.is_none() || state.withdrawn == (state.system != target) {
        return Ok(());
    }
    state.withdrawn = state.system != target;
    store(cfg, &state)
}

/// Boot counting brings this machine back from a start that fails: `confirmed` is how it says so.
fn way_back(cfg: &ReceiverConfig) -> bool {
    cfg.restart
        .as_ref()
        .is_some_and(|restart| restart.confirmed.is_some())
}

/// Why `target` must not become the next boot here: its kernel did not start on this machine
/// before, and nothing would bring the machine back from it. Asked anew for every target, so one with another
/// kernel ends it. The reason stays in this state for whoever looks at the machine.
pub(super) fn refuses_kernel(
    cfg: &ReceiverConfig,
    env: &dyn Env,
    target: &str,
) -> Result<Option<String>, String> {
    let mut state = load(cfg)?;
    if way_back(cfg) || state.failed_kernels.is_empty() {
        return Ok(None);
    }
    let wanted = env.kernel_of(target)?;
    if !state.failed_kernels.contains(&wanted.image) {
        return Ok(None);
    }
    // It did start after all, whoever started it: `observe` takes it off the list.
    if booted(cfg, env)?.1.image == wanted.image {
        return Ok(None);
    }
    let reason = format!(
        "{} is not installed: its kernel {} did not start here before, and this machine has no \
         boot counting to come back from it. A target with another kernel is taken; to try this \
         one again, remove the kernel from failedKernels in {}",
        target,
        wanted.image,
        state_path(cfg).display()
    );
    if state.reason.as_deref() != Some(reason.as_str()) {
        // A restart that is owed for another system stays on record.
        if !owed(&state) && !state.installed {
            state.phase = Some(RestartPhase::StartFailed);
            state.system = target.to_string();
            state.kernel = Some(wanted);
        }
        state.reason = Some(reason.clone());
        store(cfg, &state)?;
    }
    Ok(Some(reason))
}

/// A restart is recorded and not judged yet.
fn owed(state: &RestartState) -> bool {
    matches!(
        state.phase,
        Some(RestartPhase::RestartRequired | RestartPhase::RestartSent)
    )
}

/// Whether the running system is the recorded next boot, and no run has passed on it yet.
pub(super) fn arrived(cfg: &ReceiverConfig, env: &dyn Env, current: &str) -> bool {
    let (Ok(state), Ok(boot_id)) = (load(cfg), env.boot_id()) else {
        return false;
    };
    owed(&state) && state.system == current && state.boot_id != Some(boot_id)
}

/// Before a run looks at the publication: did a restart end somewhere else than it was meant to?
/// Then the target is pinned here, or this very run would switch to it again. Any restart counts,
/// sent from here or not (a power cut, a panic, the boot menu): what was recorded as the next
/// boot is what has to run afterwards.
pub(super) fn settle(cfg: &ReceiverConfig, env: &dyn Env) -> Result<(), String> {
    let mut state = load(cfg)?;
    if !owed(&state) || state.boot_id.as_deref() == Some(env.boot_id()?.as_str()) {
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
    persist_rejected_target(cfg, &state.system, env.now_unix())?;
    let reason = format!(
        "{} did not start: the machine came up with {} and {}",
        state.system, system, running.image
    );
    eprintln!("nixdeploy: restart: {}", reason);
    if running.image != wanted.image {
        state.failed_kernels.push(wanted.image);
    }
    if !way_back(cfg) && cfg.activation.install_for_boot.is_some() {
        state.loader_holds = Some(state.system.clone());
    }
    state.installed = false;
    state.since = 0;
    state.phase = Some(RestartPhase::StartFailed);
    state.reason = Some(reason);
    store(cfg, &state)
}

/// The running system, when the loader still starts another one that failed. Whoever switched to a
/// system since then, or started the failed one after all, has written the loader or needs nothing.
pub(super) fn to_be_kept(cfg: &ReceiverConfig, env: &dyn Env) -> Result<Option<String>, String> {
    let state = load(cfg)?;
    let Some(failed) = state.loader_holds.as_deref() else {
        return Ok(None);
    };
    let current = activate::current_path(&cfg.activation).map_err(|e| e.to_string())?;
    if current == failed || current != env.resolve_link(&booted_path(cfg))? {
        kept(cfg)?;
        return Ok(None);
    }
    Ok(Some(current))
}

/// The loader no longer starts the system that failed.
pub(super) fn kept(cfg: &ReceiverConfig) -> Result<(), String> {
    let mut state = load(cfg)?;
    state.loader_holds = None;
    store(cfg, &state)
}

/// After a run: what the machine still owes a restart for, and whether the new start has arrived.
pub(super) fn observe(cfg: &ReceiverConfig, env: &dyn Env, run_passed: bool) -> Result<(), String> {
    let mut state = load(cfg)?;
    let nothing_recorded = state.phase.is_none() && !state.installed && state.since == 0;
    // Without `restart` this is a record for whoever restarts the machine, kept where a next boot
    // is something this receiver can write.
    let only_a_record = cfg.restart.is_none();
    if only_a_record
        && nothing_recorded
        && state.failed_kernels.is_empty()
        && cfg.activation.install_for_boot.is_none()
    {
        return Ok(());
    }
    let current = activate::current_path(&cfg.activation).map_err(|e| e.to_string())?;

    if state.installed {
        if current != state.system {
            return Ok(());
        }
        // It runs: what is left is the ordinary account of a new system.
        state.installed = false;
        store(cfg, &state)?;
    }
    let wanted = match env.kernel_of(&current) {
        // A system without a kernel of its own, as in a container, owes no restart.
        Err(_) if only_a_record && nothing_recorded => return Ok(()),
        other => other?,
    };

    let (booted_system, booted) = booted(cfg, env)?;
    let boot_id = env.boot_id()?;

    // The start of the recorded system, whoever caused it. `settle` has dealt with one that ended
    // elsewhere. Until it is confirmed the machine may still fall back, and the record has to be
    // there for the boot after that.
    let rebooted = state.boot_id.as_deref() != Some(boot_id.as_str());
    let arrived = rebooted && state.system == booted_system;
    let sent = state.phase == Some(RestartPhase::RestartSent);
    let confirm = cfg.restart.as_ref().and_then(|r| r.confirmed.as_deref());
    let confirmed = || confirm.is_none_or(|command| activate::run_guard(command).is_ok());
    if sent || (arrived && state.phase == Some(RestartPhase::RestartRequired)) {
        if !(arrived && run_passed && confirmed()) {
            return Ok(());
        }
        state.phase = Some(RestartPhase::StartVerified);
        state.since = 0;
        state.reason = None;
        store(cfg, &state)?;
    }

    // A start that failed stays reported for as long as that kernel is what the machine wants and
    // has not run here since, in a boot that is confirmed.
    if state.failed_kernels.contains(&wanted.image) {
        // Where nothing restarts by itself the image alone tells that it runs.
        let runs = wanted == booted || (only_a_record && wanted.image == booted.image);
        if !(runs && run_passed && confirmed()) {
            state.phase = Some(RestartPhase::StartFailed);
            state.system = current;
            state.since = 0;
            return store(cfg, &state);
        }
        state.failed_kernels.retain(|image| *image != wanted.image);
        store(cfg, &state)?;
    }

    if wanted == booted {
        // The newer target needs no restart any more. After a run that failed the debt is not
        // settled: its age stays for the next try.
        let done = match state.phase {
            Some(RestartPhase::RestartRequired) => true,
            Some(RestartPhase::StartFailed) => run_passed,
            _ => run_passed && state.since != 0,
        };
        if done {
            state.phase = None;
            state.reason = None;
            if run_passed {
                state.since = 0;
            }
            store(cfg, &state)?;
        }
        return Ok(());
    }
    if state.phase == Some(RestartPhase::RestartRequired) && state.system == current {
        return Ok(());
    }
    owe(&mut state, env);
    state.phase = Some(RestartPhase::RestartRequired);
    state.system = current;
    state.kernel = Some(wanted);
    state.boot_id = Some(boot_id);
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
    if installed && state.withdrawn {
        let reason = format!(
            "{} is installed, but the publication no longer names it",
            state.system
        );
        state.reason = Some(reason.clone());
        store(cfg, &state)?;
        return Ok(RestartOutcome::Waiting { reason });
    }
    let next = if installed {
        state.system.clone()
    } else {
        current.clone()
    };
    let wanted = env.kernel_of(&next)?;
    if !installed && wanted == booted(cfg, env)?.1 {
        return Ok(RestartOutcome::NotNeeded);
    }
    let boot_id = env.boot_id()?;
    // What is recorded about a restart that waits is complete, so that a boot after it can be
    // judged, whoever causes it.
    if state.phase != Some(RestartPhase::StartFailed) {
        owe(&mut state, env);
        if state.phase != Some(RestartPhase::RestartRequired) || state.system != next {
            state.boot_id = Some(boot_id.clone());
        }
        state.phase = Some(RestartPhase::RestartRequired);
        state.system = next.clone();
        state.kernel = Some(wanted.clone());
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
