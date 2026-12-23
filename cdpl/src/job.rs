//! What a scheduled publication job does before and after its work: the ports of
//! `fleet-cron-slot.sh`, `ci-resource-guard.sh` (with its messages and exit codes) and
//! `ci-job-scratch.sh`.

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The floor of free memory a job asks for when none is set, in MiB.
pub const DEFAULT_MIN_AVAILABLE_MB: u64 = 8192;

/// The schedule fires every quarter of an hour; the run of the quarter holding minute 17 is the
/// full one. `created` is the run's creation time in epoch seconds (`CI_PIPELINE_CREATED`), so a
/// queued run stays in its slot; anything else means `now`.
pub fn cron_slot_is_full(created: Option<&str>, now: u64) -> bool {
    let created = created
        .filter(|c| digits(c))
        .and_then(|c| c.parse().ok())
        .unwrap_or(now);
    (15..30).contains(&(created / 60 % 60))
}

/// Why a job is not admitted: exit 2 for a wrong setting, 75 for "try again later".
#[derive(Debug, PartialEq, Eq)]
pub struct Refused {
    pub code: u8,
    pub message: String,
}

fn wrong(message: &str) -> Refused {
    Refused {
        code: 2,
        message: message.to_string(),
    }
}

fn later(message: String) -> Refused {
    Refused { code: 75, message }
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// `MemAvailable` in MiB.
fn available_mb(proc_root: &Path) -> Option<u64> {
    let meminfo = fs::read_to_string(proc_root.join("meminfo")).ok()?;
    let line = meminfo.lines().find(|l| l.starts_with("MemAvailable:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib / 1024)
}

/// What the ZFS ARC would give back under pressure (down to its minimum), in MiB; 0 without ZFS.
fn reclaimable_arc_mb(proc_root: &Path) -> u64 {
    let Ok(stats) = fs::read_to_string(proc_root.join("spl/kstat/zfs/arcstats")) else {
        return 0;
    };
    let value = |name: &str| {
        stats
            .lines()
            .filter_map(|l| {
                let mut fields = l.split_whitespace();
                (fields.next()? == name).then(|| fields.nth(1)?.parse::<u64>().ok())?
            })
            .next_back()
            .unwrap_or(0)
    };
    let (size, min) = (value("size"), value("c_min"));
    if size > min && min > 0 {
        (size - min) / 1_048_576
    } else {
        0
    }
}

/// A plain decimal number, `^[0-9]+([.][0-9]+)?$`.
fn decimal(text: &str) -> Option<f64> {
    let (whole, part) = match text.split_once('.') {
        Some((whole, part)) => (whole, Some(part)),
        None => (text, None),
    };
    (digits(whole) && part.is_none_or(digits)).then(|| text.parse().ok())?
}

/// The `avg10` of the `full` line of a pressure file, as written and as a number.
fn full_avg10(pressure: &str) -> Option<(&str, f64)> {
    pressure
        .lines()
        .filter(|l| l.starts_with("full "))
        .flat_map(|l| l.split_whitespace().skip(1))
        .filter_map(|field| field.strip_prefix("avg10="))
        .find_map(|v| decimal(v).filter(|n| *n <= 100.0).map(|n| (v, n)))
}

/// The optional ceiling on full I/O pressure (`CI_MAX_IO_PSI_AVG10`). Unset or empty admits; a
/// configured ceiling with no readable pressure defers.
fn require_io(proc_root: &Path, ceiling: Option<&str>) -> Result<(), Refused> {
    let Some(text) = ceiling.filter(|c| !c.is_empty()) else {
        return Ok(());
    };
    let Some(limit) = decimal(text).filter(|n| *n > 0.0 && *n <= 100.0) else {
        return Err(wrong(
            "CI_MAX_IO_PSI_AVG10 must be greater than zero and at most 100",
        ));
    };
    let pressure = fs::read_to_string(proc_root.join("pressure/io")).unwrap_or_default();
    let Some((seen, now)) = full_avg10(&pressure) else {
        return Err(later(
            "CI admission deferred: cannot establish configured full I/O pressure".to_string(),
        ));
    };
    if now >= limit {
        return Err(later(format!(
            "CI admission deferred: full I/O avg10={seen}%, limit={text}%; retry when pressure subsides"
        )));
    }
    Ok(())
}

/// The host's free memory (`MemAvailable` plus reclaimable ARC) must be above the floor
/// (`CI_MIN_AVAILABLE_MB`); then the I/O ceiling. Memory pressure does not defer a job.
pub fn require_memory(
    proc_root: &Path,
    floor: Option<&str>,
    io_ceiling: Option<&str>,
) -> Result<(), Refused> {
    let default = DEFAULT_MIN_AVAILABLE_MB.to_string();
    let text = floor.filter(|f| !f.is_empty()).unwrap_or(&default);
    if !digits(text) || text == "0" {
        return Err(wrong("CI_MIN_AVAILABLE_MB must be a positive integer"));
    }
    let floor: u64 = text.parse().unwrap_or(u64::MAX);
    let Some(available) = available_mb(proc_root) else {
        return Err(later(
            "CI admission cannot read host memory headroom".to_string(),
        ));
    };
    let available = available + reclaimable_arc_mb(proc_root);
    if available <= floor {
        return Err(later(format!(
            "CI admission deferred: {available} MiB available (MemAvailable plus reclaimable ZFS ARC), {text} MiB required; retry when pressure subsides"
        )));
    }
    require_io(proc_root, io_ceiling)
}

/// The working directory of one job, removed when it is dropped, unless the job was interrupted:
/// a Nix child may outlive it and still be writing there.
#[derive(Debug)]
pub struct Scratch {
    path: PathBuf,
    pub interrupted: bool,
}

impl Scratch {
    /// `mktemp -d <tmp>/<name>.XXXXXX`, readable by the owner only.
    pub fn create(tmp: &Path, name: &str) -> std::io::Result<Scratch> {
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        for attempt in 0..100u32 {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos());
            let suffix = nanos.wrapping_add(attempt).wrapping_mul(2_654_435_761);
            let path = tmp.join(format!("{name}.{:x}-{suffix:08x}", std::process::id()));
            match builder.create(&path) {
                Ok(()) => {
                    return Ok(Scratch {
                        path,
                        interrupted: false,
                    })
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Err(ErrorKind::AlreadyExists.into())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.interrupted {
            eprintln!("retaining interrupted job scratch: {}", self.path.display());
        } else if let Err(e) = fs::remove_dir_all(&self.path) {
            eprintln!("cannot remove job scratch {}: {e}", self.path.display());
        }
    }
}
