//! The writer lease of the publication jobs: the port of `contrib/publish-helpers/fleet-cache-lock.sh`,
//! with the same files, so that a shell job and this binary exclude each other on one path.
//!
//! The lease is a directory (made with one atomic `mkdir`) holding `owner`, the line
//! `pid:start time:epoch seconds`. While it is held, the directory's time is refreshed. A lease
//! whose owner is gone is kept for a grace period, because a child of the dead owner may still be
//! writing, and is then taken over by renaming it away first. A contender judges and renames while it
//! holds a lock on the parent directory, so that it never moves away the lease another one of this
//! binary has just made. The shell helper takes no such lock and can still do that.

use std::fs::{self, File, FileTimes};
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The times of one lease; the defaults are the shell helper's.
#[derive(Debug, Clone)]
pub struct Settings {
    pub path: PathBuf,
    /// Give up after this many seconds of waiting.
    pub wait_timeout: u64,
    /// How long the lease of a gone owner is left alone, in seconds.
    pub orphan_grace: u64,
    /// Seconds between two tries.
    pub retry: u64,
    pub heartbeat: Duration,
}

impl Settings {
    pub fn new(path: impl Into<PathBuf>) -> Settings {
        Settings {
            path: path.into(),
            wait_timeout: 600,
            orphan_grace: 300,
            retry: 5,
            heartbeat: Duration::from_secs(60),
        }
    }
}

#[derive(Debug)]
pub enum LeaseError {
    /// Waited long enough (exit 75, "try again later").
    Timeout { waited: u64, reason: &'static str },
    /// The lease cannot be made at all (exit 1).
    Unusable(String),
}

impl LeaseError {
    pub fn exit_code(&self) -> u8 {
        match self {
            LeaseError::Timeout { .. } => 75,
            LeaseError::Unusable(_) => 1,
        }
    }
}

impl std::fmt::Display for LeaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LeaseError::Timeout { waited, reason } => {
                write!(f, "timed out after {waited}s waiting for {reason}")
            }
            LeaseError::Unusable(why) => f.write_str(why),
        }
    }
}

/// A held lease; dropping it releases it.
#[derive(Debug)]
pub struct Lease {
    path: PathBuf,
    owner: String,
    heartbeat: Option<(mpsc::Sender<()>, JoinHandle<()>)>,
}

/// State letter and start time of a process, from `/proc/<pid>/stat` (fields 3 and 22).
fn process_stat(pid: &str) -> Option<(String, String)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.get(stat.rfind(')')? + 1..)?.split_whitespace();
    let state = fields.next()?.to_string();
    let start = fields.nth(18)?.to_string();
    Some((state, start))
}

/// `mkdir -p -m 0770`: a new lock directory's parent gets that mode whatever the umask says; an
/// existing one is left as it is.
fn make_parent(parent: &Path) {
    if let Some(above) = parent.parent() {
        let _ = fs::create_dir_all(above);
    }
    if fs::create_dir(parent).is_ok() {
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o770));
    }
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// The owner file, as `$(cat …)` reads it.
fn read_owner(lock: &Path) -> Option<String> {
    let text = fs::read_to_string(lock.join("owner")).ok()?;
    Some(text.trim_end_matches('\n').to_string())
}

fn owner_alive(lock: &Path) -> bool {
    let Some(owner) = read_owner(lock) else {
        return false;
    };
    let mut parts = owner.split(':');
    let (Some(pid), Some(start)) = (parts.next(), parts.next()) else {
        return false;
    };
    digits(pid)
        && digits(start)
        && process_stat(pid).is_some_and(|(state, now)| state != "Z" && now == start)
}

/// Seconds since the lease directory was last refreshed; negative for a time in the future.
fn age(lock: &Path) -> Option<i64> {
    let changed = fs::metadata(lock).ok()?.modified().ok()?;
    let seconds = |t: SystemTime| {
        t.duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64)
    };
    Some(seconds(SystemTime::now()) - seconds(changed))
}

fn touch(lock: &Path) {
    let now = FileTimes::new().set_modified(SystemTime::now());
    let _ = File::open(lock).and_then(|dir| dir.set_times(now));
}

impl Lease {
    /// Wait for the lease. `note` receives the lines the shell helper printed while waiting.
    pub fn acquire(settings: &Settings, note: &mut dyn FnMut(&str)) -> Result<Lease, LeaseError> {
        let lock = settings.path.as_path();
        let unusable = |what: String| LeaseError::Unusable(format!("fleet cache lock: {what}"));
        let (_, start) = process_stat("self")
            .ok_or_else(|| unusable("cannot identify the lock owner".to_string()))?;
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let owner = format!("{}:{start}:{epoch}", std::process::id());
        if let Some(parent) = lock.parent() {
            make_parent(parent);
        }
        let mut waited = 0;
        let mut announced = false;
        loop {
            match fs::create_dir(lock) {
                Ok(()) => break,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(unusable(format!("{}: {e}", lock.display()))),
            }
            match fs::metadata(lock) {
                Ok(found) if found.is_dir() => {}
                Ok(_) => return Err(unusable(format!("{} is not a directory", lock.display()))),
                // Released between the two calls.
                Err(_) => continue,
            }
            let reason = if owner_alive(lock) {
                "active fleet cache writer"
            } else {
                let Some(age) = age(lock) else { continue };
                if age > 0 && age as u64 > settings.orphan_grace {
                    let mut stale = lock.as_os_str().to_owned();
                    stale.push(format!(".stale.{}", std::process::id()));
                    let stale = PathBuf::from(stale);
                    // Judged again and moved under one lock, released at the end of this block.
                    let parent = lock.parent().filter(|p| !p.as_os_str().is_empty());
                    let parent = File::open(parent.unwrap_or(Path::new("."))).ok();
                    if let Some(parent) = &parent {
                        let _ = parent.lock();
                    }
                    let still = !owner_alive(lock)
                        && self::age(lock)
                            .is_some_and(|a| a > 0 && a as u64 > settings.orphan_grace);
                    if still && fs::rename(lock, &stale).is_ok() {
                        note("stealing stale fleet cache lock");
                        let _ = fs::remove_file(stale.join("owner"));
                        let _ = fs::remove_dir(&stale);
                    }
                    continue;
                }
                "cancelled fleet cache writer grace period"
            };
            if waited >= settings.wait_timeout {
                return Err(LeaseError::Timeout { waited, reason });
            }
            if !announced {
                note(&format!("waiting for {reason}"));
                announced = true;
            }
            std::thread::sleep(Duration::from_secs(settings.retry));
            waited += settings.retry;
        }
        if let Err(e) = fs::write(lock.join("owner"), format!("{owner}\n")) {
            let _ = fs::remove_dir(lock);
            return Err(unusable(format!("{}: {e}", lock.display())));
        }
        let (stop, stopped) = mpsc::channel();
        let (path, every, ours) = (lock.to_path_buf(), settings.heartbeat, owner.clone());
        let beat = std::thread::spawn(move || {
            while stopped.recv_timeout(every) == Err(RecvTimeoutError::Timeout) {
                if read_owner(&path).as_deref() == Some(ours.as_str()) {
                    touch(&path);
                }
            }
        });
        Ok(Lease {
            path: lock.to_path_buf(),
            owner,
            heartbeat: Some((stop, beat)),
        })
    }
}

impl Lease {
    /// Whether the lease is still the one this run took: a contender that judged it stale may have renamed it away.
    pub fn still_owned(&self) -> Result<(), String> {
        if read_owner(&self.path).as_deref() == Some(self.owner.as_str()) {
            Ok(())
        } else {
            Err("fleet cache lock: ownership lost".into())
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some((stop, beat)) = self.heartbeat.take() {
            drop(stop);
            let _ = beat.join();
        }
        if read_owner(&self.path).as_deref() == Some(self.owner.as_str()) {
            let _ = fs::remove_file(self.path.join("owner"));
            let _ = fs::remove_dir(&self.path);
        }
    }
}
