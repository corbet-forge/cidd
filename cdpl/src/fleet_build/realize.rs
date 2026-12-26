//! Phase A: every selected installable, and every retained root, goes to the Nix daemon in one transaction and leaves the run's own
//! out-links as GC roots. The caller owns the realizer lease.

use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use super::nocompile;
use super::plan::Plans;
use crate::lease::Lease;

/// The `nix` calls of this phase; the arguments are those after `nix`.
pub trait Nix {
    /// `nix <args>` with its own output going to the log.
    fn run(&mut self, args: &[String]) -> bool;
    /// The standard output of a successful call, without the final newline.
    fn read(&mut self, args: &[String]) -> Option<String>;
    /// `nix build --dry-run --no-link`: success, and everything it wrote.
    fn dry_run(&mut self, installables: &[String]) -> (bool, String);
    /// Put one regular file into the store under `name` with the flat hash of `store add-file`, its out-link made before the
    /// connection ends: no garbage collection can run between the two.
    fn add_file(&mut self, file: &Path, name: &str, out_link: &Path) -> bool;
    /// `nix-store --add-root <root> -r <path>`.
    fn add_root(&mut self, root: &Path, store_path: &str) -> bool;
}

/// The programs of the host.
pub struct Host;

impl Nix for Host {
    fn run(&mut self, args: &[String]) -> bool {
        Command::new("nix")
            .args(args)
            .stdin(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn read(&mut self, args: &[String]) -> Option<String> {
        let out = Command::new("nix")
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_string())
    }

    fn dry_run(&mut self, installables: &[String]) -> (bool, String) {
        let out = Command::new("nix")
            .args(["build", "--dry-run", "--no-link"])
            .args(installables)
            .stdin(Stdio::null())
            .output();
        match out {
            Ok(out) => (
                out.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                ),
            ),
            Err(e) => (false, format!("nix: {e}")),
        }
    }

    // A direct path value: `--argstr` applies lambdas only in the legacy derivation path, which rejects a plain store path.
    fn add_file(&mut self, file: &Path, name: &str, out_link: &Path) -> bool {
        let expr = format!(
            "builtins.path {{ path = builtins.getEnv \"NIXDEPLOY_TARGETS_FILE\"; name = \"{name}\"; recursive = false; }}"
        );
        Command::new("nix")
            .args(["build", "--impure", "--expr", &expr, "--out-link"])
            .arg(out_link)
            .env("NIXDEPLOY_TARGETS_FILE", file)
            .stdin(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn add_root(&mut self, root: &Path, store_path: &str) -> bool {
        Command::new("nix-store")
            .arg("--add-root")
            .arg(root)
            .args(["-r", store_path])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

fn words(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| (*a).to_string()).collect()
}

fn safe_root_base(base: &Path) -> Result<(), String> {
    if !base.is_absolute() {
        return Err("nixdeploy-build: realization root directory must be absolute".into());
    }
    let climbs = base.components().any(|c| c == Component::ParentDir);
    if climbs
        || ["/", "/nix", "/nix/store"]
            .iter()
            .any(|p| base == Path::new(p))
    {
        return Err("nixdeploy-build: unsafe realization root directory".into());
    }
    Ok(())
}

/// One new directory for this run's out-links under `base`. The base must be the same path for the host daemon and for this process.
pub fn create_roots(base: &Path) -> Result<PathBuf, String> {
    safe_root_base(base)?;
    let fail = |e: std::io::Error| format!("nixdeploy-build: {}: {e}", base.display());
    if !base.is_dir() {
        if let Some(above) = base.parent() {
            fs::create_dir_all(above).map_err(fail)?;
        }
        if fs::create_dir(base).is_ok() {
            fs::set_permissions(base, fs::Permissions::from_mode(0o750)).map_err(fail)?;
        }
    }
    let seed = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_nanos());
    for attempt in 0..100u32 {
        let dir = base.join(format!("run.{}.{seed:x}.{attempt}", std::process::id()));
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(fail(e)),
        }
    }
    Err(format!(
        "nixdeploy-build: no free run directory under {}",
        base.display()
    ))
}

/// Removes this run's out-links and then the directory. Nothing is removed recursively and no link is followed into the store;
/// unexpected contents keep the directory.
pub fn release_roots(run: &Path) -> Result<(), String> {
    let named = run.is_absolute()
        && run
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("run."));
    if !named {
        return Err("nixdeploy-build: invalid owned realization directory".into());
    }
    let fail = |e: std::io::Error| format!("nixdeploy-build: {}: {e}", run.display());
    for entry in fs::read_dir(run).map_err(fail)? {
        let entry = entry.map_err(fail)?;
        let name = entry.file_name();
        let ours = name
            .to_str()
            .is_some_and(|n| n == "result" || n.starts_with("result-"));
        if ours && entry.file_type().map_err(fail)?.is_symlink() {
            fs::remove_file(entry.path()).map_err(fail)?;
        }
    }
    fs::remove_dir(run).map_err(fail)
}

/// Failed work stays for review. A signalled run can also have live Nix children, so its own exit cannot prove the roots are free.
pub fn finish_roots(
    run: &Path,
    failed: bool,
    interrupted: bool,
    note: &mut dyn FnMut(&str),
) -> Result<(), String> {
    if failed || interrupted {
        note(&format!(
            "NIXDEPLOY_ROOTS_RETAINED directory={}",
            run.display()
        ));
        return Ok(());
    }
    release_roots(run)
}

/// One realized entry of the realization plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Built {
    pub id: String,
    pub label: String,
    pub target: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Realized {
    /// Only these enter the cache and publication path.
    pub targets: Vec<Built>,
    /// Retained roots, name and store path; they stay in the host store.
    pub retained: Vec<(String, String)>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Failed {
    pub reason: String,
    /// The labels of what did not build, for the per-host release: the caller excludes exactly these and publishes the rest.
    pub labels: Vec<String>,
}

fn failed(reason: impl Into<String>) -> Failed {
    Failed {
        reason: reason.into(),
        labels: Vec::new(),
    }
}

pub struct Places<'a> {
    /// The store every out-link must point into.
    pub store: &'a str,
    /// The out-link prefix inside this run's root directory.
    pub out_link: &'a Path,
    /// The directory of the stable retention roots.
    pub retention_roots: &'a Path,
}

pub fn realize_with_retention(
    nix: &mut dyn Nix,
    lease: &Lease,
    plans: &Plans,
    places: &Places<'_>,
    note: &mut dyn FnMut(&str),
) -> Result<Realized, Failed> {
    lease.still_owned().map_err(failed)?;
    let mut combined: Vec<(String, String, String)> = plans.realization.clone();
    for (name, installable) in &plans.retention {
        let id = format!("retention-{name}");
        if combined.iter().any(|(known, _, _)| *known == id) {
            return Err(failed(format!(
                "nixdeploy-build: duplicate realization ID: {id}"
            )));
        }
        combined.push((id, format!("retention/{name}"), installable.clone()));
    }
    let installables: Vec<String> = combined.iter().map(|(_, _, i)| i.clone()).collect();

    // Before anything is built.
    let (dry, output) = nix.dry_run(&installables);
    if !dry {
        note(&output);
        return Err(failed(
            "no-kernel-compile-guard[fleet-build]: dry run failed",
        ));
    }
    if nocompile::report(&output, "fleet-build", note) {
        return Err(failed("nixdeploy-build: a kernel would be compiled"));
    }

    let mut targets = realize(nix, &combined, places, note)?;
    let retained: Vec<(String, String)> = targets
        .split_off(plans.realization.len())
        .into_iter()
        .zip(&plans.retention)
        .map(|(built, (name, _))| (name.clone(), built.target))
        .collect();
    // Previous roots are kept until the whole batch succeeded.
    refresh_retention(nix, lease, places, &retained, note).map_err(failed)?;
    Ok(Realized { targets, retained })
}

fn link_of(prefix: &Path, index: usize) -> PathBuf {
    if index == 0 {
        return prefix.to_path_buf();
    }
    let mut link = prefix.as_os_str().to_owned();
    link.push(format!("-{index}"));
    PathBuf::from(link)
}

/// The store path behind an out-link.
fn resolve(link: &Path, store: &str) -> Result<Option<String>, String> {
    if !link.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
        return Ok(None);
    }
    let target = fs::canonicalize(link)
        .map_err(|e| format!("nixdeploy-build: {}: {e}", link.display()))?
        .to_string_lossy()
        .into_owned();
    if !target
        .strip_prefix(store)
        .is_some_and(|rest| rest.len() > 1 && rest.starts_with('/'))
    {
        return Err(format!("nixdeploy-build: non-store target: {target}"));
    }
    Ok(Some(target))
}

fn realize(
    nix: &mut dyn Nix,
    plan: &[(String, String, String)],
    places: &Places<'_>,
    note: &mut dyn FnMut(&str),
) -> Result<Vec<Built>, Failed> {
    if plan.is_empty() {
        return Err(failed("nixdeploy-build: realization plan is empty"));
    }
    let prefix = places.out_link;
    if prefix.symlink_metadata().is_ok() {
        return Err(failed(format!(
            "nixdeploy-build: realization out-link already exists: {}",
            prefix.display()
        )));
    }
    note(&format!(
        "== realize {} selected targets in one Nix transaction ==",
        plan.len()
    ));
    let mut args = words(&["build", "--keep-going", "--out-link"]);
    args.push(prefix.to_string_lossy().into_owned());
    args.extend(plan.iter().map(|(_, _, i)| i.clone()));
    if !nix.run(&args) {
        note("nixdeploy-build: batched realization failed; per-target results follow");
        let mut labels = Vec::new();
        for (_, label, installable) in plan {
            match built_output(nix, installable) {
                Some(target) => note(&format!("  {label}: REALIZED {target}")),
                None => {
                    note(&format!("  {label}: BUILD FAILED for {installable}"));
                    labels.push(label.clone());
                }
            }
        }
        return Err(Failed {
            reason: "nixdeploy-build: batched realization failed".into(),
            labels,
        });
    }
    plan.iter()
        .enumerate()
        .map(|(index, (id, label, _))| {
            let target = resolve(&link_of(prefix, index), places.store)
                .map_err(|e| failed(format!("{e} ({label})")))?
                .ok_or_else(|| {
                    failed(format!(
                        "nixdeploy-build: realization produced no default output for {label}"
                    ))
                })?;
            Ok(Built {
                id: id.clone(),
                label: label.clone(),
                target,
            })
        })
        .collect()
}

/// After a failed batch Nix may have compacted the successful out-link indices, so each installable is asked for its own output instead
/// of attributing a positional link to the wrong label. A planned derivation (`<drv>^<outputs>`) needs no evaluation for that.
fn built_output(nix: &mut dyn Nix, installable: &str) -> Option<String> {
    let filled = |out: Option<String>| out.filter(|o| !o.is_empty());
    if installable.starts_with("/nix/store/") && installable.contains(".drv^") {
        return filled(nix.read(&words(&["path-info", installable])));
    }
    let target = filled(nix.read(&words(&["eval", "--raw", installable])))?;
    nix.read(&words(&["path-info", &target])).map(|_| target)
}

/// One current out-link per stable name. The daemon records an indirect GC root to exactly this path, so a successful rebuild replaces
/// the one generation and a failed one leaves the previous root intact.
fn refresh_retention(
    nix: &mut dyn Nix,
    lease: &Lease,
    places: &Places<'_>,
    retained: &[(String, String)],
    note: &mut dyn FnMut(&str),
) -> Result<(), String> {
    lease.still_owned()?;
    let dir = places.retention_roots;
    if !dir.is_absolute() {
        return Err("nixdeploy-build: retention root directory must be absolute".into());
    }
    if ["/", "/nix", "/nix/store"]
        .iter()
        .any(|p| dir == Path::new(p))
    {
        return Err(format!(
            "nixdeploy-build: unsafe retention root directory: {}",
            dir.display()
        ));
    }
    if retained.is_empty() {
        return Ok(());
    }
    let fail = |e: std::io::Error| format!("nixdeploy-build: {}: {e}", dir.display());
    fs::create_dir_all(dir).map_err(fail)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o750)).map_err(fail)?;
    for (name, store_path) in retained {
        let link = dir.join(name);
        let mut args = words(&["build", "--out-link"]);
        args.push(link.to_string_lossy().into_owned());
        args.push(store_path.clone());
        if !nix.run(&args) {
            return Err(format!(
                "nixdeploy-build: cannot refresh retention root {name}"
            ));
        }
        let target = resolve(&link, places.store)?.ok_or_else(|| {
            format!("nixdeploy-build: retention build produced no out-link: {name}")
        })?;
        note(&format!("NIXDEPLOY_CRANE_ROOT name={name} target={target}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lease::Settings;
    use std::os::unix::fs::symlink;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cdpl-realize-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(dir).unwrap()
    }

    /// A build links each `flake#<name>` or store path into the fake store, in order, and stops at the failing one.
    struct Fake {
        store: PathBuf,
        fail: Option<String>,
        dry: String,
        builds: Vec<Vec<String>>,
        evals: usize,
    }

    impl Fake {
        fn output(&self, installable: &str) -> PathBuf {
            match installable.strip_prefix("flake#") {
                Some(name) => self.store.join(name),
                None => match installable.split_once(".drv^") {
                    Some((drv, _)) => self.store.join(drv.rsplit('-').next().unwrap()),
                    None => PathBuf::from(installable),
                },
            }
        }
    }

    impl Nix for Fake {
        fn run(&mut self, args: &[String]) -> bool {
            let out = args.iter().position(|a| a == "--out-link").unwrap() + 1;
            let attrs = args[out + 1..].to_vec();
            self.builds.push(attrs.clone());
            for (index, attr) in attrs.iter().enumerate() {
                if self.fail.as_deref() == Some(attr) {
                    return false;
                }
                let link = link_of(Path::new(&args[out]), index);
                let _ = fs::remove_file(&link);
                symlink(self.output(attr), link).unwrap();
            }
            true
        }

        fn read(&mut self, args: &[String]) -> Option<String> {
            let last = args.last().unwrap();
            if args[0] == "eval" {
                self.evals += 1;
            }
            if self.fail.as_deref() == Some(last) {
                return None;
            }
            Some(self.output(last).to_string_lossy().into_owned())
        }

        fn dry_run(&mut self, _: &[String]) -> (bool, String) {
            (true, self.dry.clone())
        }

        fn add_file(&mut self, _: &Path, _: &str, _: &Path) -> bool {
            unreachable!("not part of realization")
        }

        fn add_root(&mut self, _: &Path, _: &str) -> bool {
            unreachable!("not part of realization")
        }
    }

    fn setup(tag: &str) -> (PathBuf, Fake, Lease, Plans) {
        let root = tmp(tag);
        let store = root.join("store");
        for name in ["a", "b", "crane"] {
            fs::create_dir_all(store.join(name)).unwrap();
        }
        let fake = Fake {
            store,
            fail: None,
            dry: String::new(),
            builds: Vec::new(),
            evals: 0,
        };
        let lease = Lease::acquire(&Settings::new(root.join("lock")), &mut |_| {}).unwrap();
        let mut plans = Plans::default();
        plans.realization("a", "host/a", "flake#a").unwrap();
        plans.realization("b", "host/b", "flake#b").unwrap();
        plans.retention("cbar", "flake#crane").unwrap();
        (root, fake, lease, plans)
    }

    fn realize_in(
        root: &Path,
        fake: &mut Fake,
        lease: &Lease,
        plans: &Plans,
        run: &str,
    ) -> Result<Realized, Failed> {
        let store = fake.store.to_string_lossy().into_owned();
        fs::create_dir_all(root.join(run)).unwrap();
        let places = Places {
            store: &store,
            out_link: &root.join(run).join("result"),
            retention_roots: &root.join("retained"),
        };
        realize_with_retention(fake, lease, plans, &places, &mut |_| {})
    }

    /// Host targets and retained artifacts are evaluated in one Nix invocation; only the host targets go on to publication.
    #[test]
    fn one_transaction_and_retained_outputs_stay_out_of_publication() {
        let (root, mut fake, lease, plans) = setup("one");
        let done = realize_in(&root, &mut fake, &lease, &plans, "run").unwrap();
        assert_eq!(fake.builds[0], ["flake#a", "flake#b", "flake#crane"]);
        let ids: Vec<&str> = done.targets.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(done.retained.len(), 1);
        assert_eq!(
            fs::canonicalize(root.join("retained/cbar")).unwrap(),
            fake.store.join("crane")
        );
        // the stable root is made from the realized path: no second evaluation
        assert_eq!(fake.builds[1], [done.retained[0].1.clone()]);
    }

    /// A target that does not build keeps back only itself: its label is reported, and no retention root moves.
    #[test]
    fn a_failed_member_is_named_and_the_old_roots_stay() {
        let (root, mut fake, lease, plans) = setup("failed");
        realize_in(&root, &mut fake, &lease, &plans, "good").unwrap();
        let before = fs::read_link(root.join("retained/cbar")).unwrap();
        for (attr, label) in [("flake#b", "host/b"), ("flake#crane", "retention/cbar")] {
            fake.fail = Some(attr.into());
            let run = format!("run-{}", &attr[6..]);
            let err = realize_in(&root, &mut fake, &lease, &plans, &run).unwrap_err();
            assert_eq!(err.labels, [label]);
            assert_eq!(fs::read_link(root.join("retained/cbar")).unwrap(), before);
        }
    }

    /// The plan is derivations, so the diagnostics of a failed batch cost no evaluation.
    #[test]
    fn a_failed_derivation_plan_is_diagnosed_without_evaluation() {
        let (root, mut fake, lease, _) = setup("drv");
        let drv = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-a.drv^out";
        let mut plans = Plans::default();
        plans.realization("a", "host/a", drv).unwrap();
        fake.fail = Some(drv.into());
        let err = realize_in(&root, &mut fake, &lease, &plans, "run").unwrap_err();
        assert_eq!(err.labels, ["host/a"]);
        assert_eq!(fake.evals, 0);
    }

    #[test]
    fn a_kernel_or_a_lost_lease_stops_before_any_build() {
        let (root, mut fake, lease, plans) = setup("guard");
        fake.dry = "1 derivation will be built:\n  /nix/store/abc-linux-6.17.5.drv\n".into();
        assert!(realize_in(&root, &mut fake, &lease, &plans, "run").is_err());
        fake.dry.clear();
        fs::write(root.join("lock/owner"), "1:2:3\n").unwrap();
        assert!(realize_in(&root, &mut fake, &lease, &plans, "run").is_err());
        assert!(fake.builds.is_empty());
    }

    #[test]
    fn a_retention_name_cannot_collide_with_a_target() {
        let (root, mut fake, lease, mut plans) = setup("collide");
        plans
            .realization("retention-cbar", "collision", "flake#a")
            .unwrap();
        assert!(realize_in(&root, &mut fake, &lease, &plans, "run").is_err());
        assert!(fake.builds.is_empty());
    }

    /// Roots live outside scratch with independent run ownership: releasing one completed run neither follows its links nor touches
    /// another, and unknown contents survive a failed release.
    #[test]
    fn a_run_releases_only_its_own_links() {
        let root = tmp("roots");
        for bad in ["relative/path", "/nix/store", "/", "/a/../b"] {
            assert!(create_roots(Path::new(bad)).is_err(), "{bad}");
        }
        let target = root.join("target");
        fs::create_dir(&target).unwrap();
        let base = root.join("roots");
        let (first, second) = (create_roots(&base).unwrap(), create_roots(&base).unwrap());
        assert_ne!(first, second);
        for run in [&first, &second] {
            symlink(&target, run.join("result")).unwrap();
        }
        symlink(&target, first.join("result-1")).unwrap();
        finish_roots(&second, true, false, &mut |_| {}).unwrap();
        finish_roots(&second, false, true, &mut |_| {}).unwrap();
        assert!(second.join("result").symlink_metadata().is_ok());
        fs::write(first.join("unexpected"), "").unwrap();
        assert!(release_roots(&first).is_err());
        assert!(first.join("unexpected").is_file());
        fs::remove_file(first.join("unexpected")).unwrap();
        release_roots(&first).unwrap();
        finish_roots(&second, false, false, &mut |_| {}).unwrap();
        assert!(!second.exists() && target.is_dir());
    }
}
