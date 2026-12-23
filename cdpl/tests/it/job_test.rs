//! The checks before a scheduled job, on invented `/proc` trees.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use nixdeploy::job::{cron_slot_is_full, require_memory, Scratch};

struct Proc(PathBuf);

impl Proc {
    fn new(name: &str) -> Proc {
        let dir = std::env::temp_dir().join(format!("job-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("pressure")).expect("dir");
        fs::create_dir_all(dir.join("spl/kstat/zfs")).expect("dir");
        Proc(dir)
    }

    fn write(&self, file: &str, text: &str) {
        fs::write(self.0.join(file), text).expect("write");
    }

    fn code(&self, floor: Option<&str>, io: Option<&str>) -> u8 {
        require_memory(&self.0, floor, io).map_or_else(|r| r.code, |()| 0)
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn the_full_slot_is_the_second_quarter_of_the_hour() {
    for (minute, full) in [
        (2, false),
        (14, false),
        (15, true),
        (29, true),
        (30, false),
        (47, false),
    ] {
        let at = 1_700_000_400 - 1_700_000_400 % 3600 + minute * 60;
        assert_eq!(
            cron_slot_is_full(Some(&at.to_string()), 0),
            full,
            "{minute}"
        );
        assert_eq!(cron_slot_is_full(None, at), full, "{minute}");
        assert_eq!(cron_slot_is_full(Some("soon"), at), full, "{minute}");
    }
}

#[test]
fn memory_floor_with_the_arc_counted() {
    let proc_root = Proc::new("memory");
    assert_eq!(proc_root.code(None, None), 75);
    proc_root.write(
        "meminfo",
        "MemTotal: 33554432 kB\nMemAvailable: 4194304 kB\n",
    );
    assert_eq!(proc_root.code(None, None), 75);
    assert_eq!(proc_root.code(Some("4095"), None), 0);
    assert_eq!(proc_root.code(Some("4096"), None), 75);
    proc_root.write(
        "spl/kstat/zfs/arcstats",
        "name type data\nc_min 4 4294967296\nsize 4 25769803776\n",
    );
    assert_eq!(proc_root.code(None, None), 0);
    proc_root.write(
        "spl/kstat/zfs/arcstats",
        "c_min 4 4294967296\nsize 4 4294967296\n",
    );
    assert_eq!(proc_root.code(None, None), 75);
    for bad in ["0", "-1", "8G"] {
        assert_eq!(proc_root.code(Some(bad), None), 2, "{bad}");
    }
}

#[test]
fn the_io_ceiling_is_optional_and_strict_once_set() {
    let proc_root = Proc::new("io");
    proc_root.write("meminfo", "MemAvailable: 33554432 kB\n");
    assert_eq!(proc_root.code(None, None), 0);
    assert_eq!(proc_root.code(None, Some("")), 0);
    assert_eq!(proc_root.code(None, Some("10")), 75);
    proc_root.write(
        "pressure/io",
        "some avg10=90.00\nfull avg10=9.99 avg60=0.00 total=0\n",
    );
    assert_eq!(proc_root.code(None, Some("10")), 0);
    for sample in [
        "full avg10=10.00",
        "full avg10=30.00",
        "some avg10=0.00",
        "full avg10=NaN",
    ] {
        proc_root.write("pressure/io", &format!("{sample}\n"));
        assert_eq!(proc_root.code(None, Some("10")), 75, "{sample}");
    }
    for bad in ["0", "-1", "101", "NaN", "1e1", ".5"] {
        assert_eq!(proc_root.code(None, Some(bad)), 2, "{bad}");
    }
}

#[test]
fn scratch_is_removed_unless_the_job_was_interrupted() {
    let dir = Proc::new("scratch");
    dir.write("keep", "x");
    let first = Scratch::create(&dir.0, "render").expect("scratch");
    let second = Scratch::create(&dir.0, "render").expect("scratch");
    assert_ne!(first.path(), second.path());
    let mode = fs::metadata(first.path())
        .expect("meta")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    fs::write(first.path().join("partial"), "x").expect("write");
    let (removed, kept) = (first.path().to_path_buf(), second.path().to_path_buf());
    drop(first);
    let mut second = second;
    second.interrupted = true;
    drop(second);
    assert!(!removed.exists() && kept.exists() && dir.0.join("keep").exists());
}
