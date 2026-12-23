//! The Rust lease and the shell helper on the same invented lock directory.

use std::fs::{self, File, FileTimes};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Barrier;
use std::time::{Duration, SystemTime};

use nixdeploy::lease::{Lease, LeaseError, Settings};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("lease-{}-{name}", std::process::id()));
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

fn settings(lock: &Path, wait: u64) -> Settings {
    Settings {
        wait_timeout: wait,
        retry: 1,
        ..Settings::new(lock)
    }
}

fn take(settings: &Settings) -> (Result<Lease, LeaseError>, Vec<String>) {
    let mut notes = Vec::new();
    let got = Lease::acquire(settings, &mut |n| notes.push(n.to_string()));
    (got, notes)
}

/// The shell helper taking `lock`, then running `then`.
fn shell(lock: &Path, wait: u64, then: &str) -> Command {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("contrib/publish-helpers/fleet-cache-lock.sh");
    let mut command = Command::new("sh");
    command
        .args([
            "-c",
            &format!(". \"$1\"; acquire_fleet_cache_lock; {then}"),
            "sh",
        ])
        .arg(helper)
        .env("FLEET_CACHE_LOCK", lock)
        .env("FLEET_LOCK_WAIT_TIMEOUT", wait.to_string())
        .env("FLEET_LOCK_RETRY_INTERVAL", "1");
    command
}

fn wait_for(path: &Path) {
    for _ in 0..1000 {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("{} never appeared", path.display());
}

fn age(path: &Path, seconds: u64) {
    let then = SystemTime::now() - Duration::from_secs(seconds);
    File::open(path)
        .and_then(|f| f.set_times(FileTimes::new().set_modified(then)))
        .expect("set time");
}

#[test]
fn the_shell_waits_for_the_rust_owner_and_gets_it_after_release() {
    let dir = Dir::new("rust-first");
    let lock = dir.0.join("locks/fleet-lock");
    let (lease, notes) = take(&settings(&lock, 0));
    let lease = lease.expect("free");
    assert!(notes.is_empty(), "{notes:?}");
    let parent = fs::metadata(dir.0.join("locks"))
        .expect("parent")
        .permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&parent) & 0o777,
        0o770
    );
    let owner = fs::read_to_string(lock.join("owner")).expect("owner");
    assert!(
        owner.starts_with(&format!("{}:", std::process::id())),
        "{owner}"
    );
    let out = shell(&lock, 1, ":").output().expect("sh");
    assert_eq!(out.status.code(), Some(75), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("active fleet cache writer"));
    drop(lease);
    assert!(!lock.exists());
    assert!(shell(&lock, 1, ":").status().expect("sh").success());
    assert!(!lock.exists());
}

#[test]
fn rust_waits_for_the_shell_owner() {
    let dir = Dir::new("shell-first");
    let lock = dir.0.join("fleet-lock");
    let ready = dir.0.join("ready");
    let mut holder: Child = shell(
        &lock,
        1,
        &format!(": > '{}'; read -r _ || true", ready.display()),
    )
    .stdin(Stdio::piped())
    .spawn()
    .expect("sh");
    wait_for(&ready);
    // A live owner counts however old the directory looks.
    age(&lock, 4000);
    let (got, notes) = take(&settings(&lock, 1));
    let error = got.expect_err("held");
    assert_eq!(error.exit_code(), 75);
    assert_eq!(
        error.to_string(),
        "timed out after 1s waiting for active fleet cache writer"
    );
    assert_eq!(notes, ["waiting for active fleet cache writer"]);
    drop(holder.stdin.take());
    assert!(holder.wait().expect("wait").success());
    assert!(take(&settings(&lock, 0)).0.is_ok());
}

#[test]
fn a_gone_owner_keeps_the_grace_period_and_is_then_replaced() {
    let dir = Dir::new("gone");
    let lock = dir.0.join("fleet-lock");
    fs::create_dir(&lock).expect("lock");
    fs::write(lock.join("owner"), "4194999:1:1\n").expect("owner");
    let (got, _) = take(&settings(&lock, 0));
    assert_eq!(
        got.expect_err("grace").to_string(),
        "timed out after 0s waiting for cancelled fleet cache writer grace period"
    );
    // A time in the future is not old.
    File::open(&lock)
        .and_then(|f| {
            f.set_times(FileTimes::new().set_modified(SystemTime::now() + Duration::from_secs(900)))
        })
        .expect("future");
    assert!(take(&settings(&lock, 0)).0.is_err());
    age(&lock, 301);
    let (got, notes) = take(&settings(&lock, 0));
    assert!(got.is_ok());
    assert_eq!(notes, ["stealing stale fleet cache lock"]);
    drop(got);
    assert_eq!(fs::read_dir(&dir.0).expect("dir").count(), 0);
}

#[test]
fn the_heartbeat_refreshes_and_a_foreign_lease_is_not_released() {
    let dir = Dir::new("beat");
    let lock = dir.0.join("fleet-lock");
    let fast = Settings {
        heartbeat: Duration::from_millis(20),
        ..settings(&lock, 0)
    };
    let lease = take(&fast).0.expect("free");
    age(&lock, 4000);
    let fresh = || {
        let changed = fs::metadata(&lock)
            .and_then(|m| m.modified())
            .expect("time");
        changed
            .elapsed()
            .map_or(true, |e| e < Duration::from_secs(60))
    };
    for _ in 0..500 {
        if fresh() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(fresh(), "not refreshed");
    fs::write(lock.join("owner"), "1:1:1\n").expect("other owner");
    drop(lease);
    assert!(lock.join("owner").exists());
}

#[test]
fn a_path_that_cannot_be_a_lease_is_an_error_at_once() {
    let dir = Dir::new("unusable");
    let file = dir.0.join("file");
    fs::write(&file, "x").expect("file");
    for lock in [file.clone(), file.join("below")] {
        let error = take(&settings(&lock, 600)).0.expect_err("unusable");
        assert_eq!(error.exit_code(), 1, "{error}");
    }
}

#[test]
fn contenders_for_a_stale_lease_never_hold_it_together() {
    let dir = Dir::new("takeover");
    let lock = dir.0.join("fleet-lock");
    let holders = AtomicUsize::new(0);
    let most = AtomicUsize::new(0);
    for _ in 0..400 {
        fs::create_dir(&lock).expect("lock");
        fs::write(lock.join("owner"), "4194999:1:1\n").expect("owner");
        age(&lock, 4000);
        let start = Barrier::new(6);
        std::thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| {
                    let spin = Settings {
                        retry: 0,
                        wait_timeout: 1,
                        ..Settings::new(&lock)
                    };
                    start.wait();
                    let lease = take(&spin).0.expect("in turn");
                    most.fetch_max(holders.fetch_add(1, SeqCst) + 1, SeqCst);
                    std::thread::sleep(Duration::from_micros(300));
                    holders.fetch_sub(1, SeqCst);
                    drop(lease);
                });
            }
        });
        assert_eq!(most.load(SeqCst), 1, "two writers held the lease");
    }
}

#[test]
fn the_heartbeat_leaves_a_lease_that_is_no_longer_ours() {
    let dir = Dir::new("foreign-beat");
    let lock = dir.0.join("fleet-lock");
    let fast = Settings {
        heartbeat: Duration::from_millis(20),
        ..settings(&lock, 0)
    };
    let lease = take(&fast).0.expect("free");
    fs::write(lock.join("owner"), "1:1:1\n").expect("other owner");
    std::thread::sleep(Duration::from_millis(60));
    age(&lock, 4000);
    std::thread::sleep(Duration::from_millis(200));
    let changed = fs::metadata(&lock)
        .and_then(|m| m.modified())
        .expect("time");
    assert!(
        changed.elapsed().expect("past") > Duration::from_secs(3000),
        "refreshed a foreign lease"
    );
    drop(lease);
}
