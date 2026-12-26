//! Phase B, the binary cache: the closures of the run go into the fleet's Celler under the writer lease and are read back the way a
//! consumer reads them, before anything is queued, so the signed pointer never names a path the cache lacks. Which server, cache and
//! token is the caller's. The push token is named by file in a run-private client configuration and never appears on a command line.

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::realize::{Built, Nix};
use crate::atomicfile::write_atomic;
use crate::lease::Lease;

pub struct Celler<'a> {
    /// The base URL the server answers on.
    pub url: &'a str,
    /// The server's name in the client configuration.
    pub server: &'a str,
    pub cache: &'a str,
    pub token_file: &'a Path,
}

/// Runs the Celler client with the given configuration home and arguments.
pub type Push<'a> = dyn FnMut(&Path, &[String]) -> bool + 'a;

/// The client program of the host; `bound` is the seconds after which a push is ended.
pub fn client(program: PathBuf, bound: Option<u64>) -> impl FnMut(&Path, &[String]) -> bool {
    move |config_home: &Path, args: &[String]| {
        let mut command = match bound {
            Some(seconds) => {
                let mut c = Command::new("timeout");
                c.arg(seconds.to_string()).arg(&program);
                c
            }
            None => Command::new(&program),
        };
        command
            .args(args)
            .env("XDG_CONFIG_HOME", config_home)
            .stdin(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

/// A directory only this run can read, removed when dropped.
struct Private(PathBuf);

impl Private {
    fn new(under: &Path) -> Result<Private, String> {
        for attempt in 0..100u32 {
            let dir = under.join(format!("celler-config.{}.{attempt}", std::process::id()));
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Ok(Private(dir)),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(format!("nixdeploy-build: {}: {e}", dir.display())),
            }
        }
        Err("nixdeploy-build: no free client configuration directory".into())
    }
}

impl Drop for Private {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("celler/config.toml"));
        let _ = fs::remove_dir(self.0.join("celler"));
        let _ = fs::remove_dir(&self.0);
    }
}

fn push_paths(
    celler: &Celler<'_>,
    scratch: &Path,
    paths: &[String],
    push: &mut Push<'_>,
) -> Result<(), String> {
    if !celler.token_file.is_absolute() {
        return Err("nixdeploy-build: the Celler token path must be absolute".into());
    }
    fs::File::open(celler.token_file).map_err(|_| {
        format!(
            "nixdeploy-build: no Celler push token: {}",
            celler.token_file.display()
        )
    })?;
    let home = Private::new(scratch)?;
    let fail = |e: std::io::Error| format!("nixdeploy-build: the client configuration: {e}");
    fs::create_dir(home.0.join("celler")).map_err(fail)?;
    fs::write(
        home.0.join("celler/config.toml"),
        format!(
            "[servers.{}]\nendpoint = \"{}\"\ntoken-file = \"{}\"\n",
            celler.server,
            celler.url,
            celler.token_file.display()
        ),
    )
    .map_err(fail)?;
    let mut args: Vec<String> = ["push", "-j", "3", "--ignore-upstream-cache-filter"]
        .map(String::from)
        .into();
    args.push(format!("{}:{}", celler.server, celler.cache));
    args.extend(paths.iter().cloned());
    if push(&home.0, &args) {
        Ok(())
    } else {
        Err("nixdeploy-build: the Celler push failed".into())
    }
}

/// The union of the realized closures, pushed once and verified once.
pub fn publish_realized(
    nix: &mut dyn Nix,
    lease: &Lease,
    celler: &Celler<'_>,
    scratch: &Path,
    targets: &[Built],
    push: &mut Push<'_>,
) -> Result<(), String> {
    lease.still_owned()?;
    if targets.is_empty() {
        return Err("nixdeploy-build: no realization results to cache".into());
    }
    let paths: Vec<String> = targets.iter().map(|t| t.target.clone()).collect();
    push_paths(celler, scratch, &paths, push)?;
    let mut args: Vec<String> = ["path-info", "--store"].map(String::from).into();
    args.push(format!("{}/{}", celler.url, celler.cache));
    args.push("-r".into());
    args.extend(paths);
    match nix.read(&args) {
        Some(_) => Ok(()),
        None => Err("nixdeploy-build: Celler consumer verification failed".into()),
    }
}

/// The locked flake inputs, so that an insulated builder finds them in the own cache. It never blocks a publication: the caller turns
/// an error into a note.
pub fn seed_inputs(
    nix: &mut dyn Nix,
    celler: &Celler<'_>,
    scratch: &Path,
    flake: &str,
    push: &mut Push<'_>,
) -> Result<(), String> {
    let archive = nix
        .read(&["flake", "archive", "--json", flake].map(String::from))
        .ok_or("nixdeploy-build: the flake inputs could not be archived")?;
    let tree: serde_json::Value = serde_json::from_str(&archive)
        .map_err(|e| format!("nixdeploy-build: the archive listing: {e}"))?;
    let mut paths = Vec::new();
    collect_paths(&tree, &mut paths);
    paths.sort();
    paths.dedup();
    if paths.is_empty() {
        return Err("nixdeploy-build: the archive listing names no path".into());
    }
    push_paths(celler, scratch, &paths, push)
}

fn collect_paths(node: &serde_json::Value, into: &mut Vec<String>) {
    if let Some(path) = node["path"].as_str() {
        into.push(path.to_string());
    }
    match node {
        serde_json::Value::Object(map) => map.values().for_each(|v| collect_paths(v, into)),
        serde_json::Value::Array(all) => all.iter().for_each(|v| collect_paths(v, into)),
        _ => {}
    }
}

/// A second cache far from the builder is REQUESTED here and never awaited: pushing there over a slow line held the writer lease and
/// every queued publication for up to half an hour, and a path not mirrored yet is fetched from the first cache: slower, never wrong.
/// The targets of the named hosts, in the named realization groups (`<group>-<host>`), replace `<spool>/request`; a job watching
/// that file pushes what is missing. A request that cannot be written is a note, not a failure.
pub fn request_mirror(
    lease: &Lease,
    targets: &[Built],
    spool: &Path,
    revision: &str,
    groups: &[&str],
    hosts: &[&str],
    note: &mut dyn FnMut(&str),
) -> Result<(), String> {
    lease.still_owned()?;
    if !spool.is_absolute() {
        return Err("nixdeploy-build: the mirror spool path must be absolute".into());
    }
    if revision.is_empty()
        || !revision
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("nixdeploy-build: the mirror request needs a revision".into());
    }
    if targets.is_empty() {
        return Err("nixdeploy-build: no realization results to mirror".into());
    }
    let wanted: Vec<&str> = targets
        .iter()
        .filter(|t| {
            groups.iter().any(|g| {
                t.id.strip_prefix(g)
                    .and_then(|rest| rest.strip_prefix('-'))
                    .is_some_and(|host| hosts.contains(&host))
            })
        })
        .map(|t| t.target.as_str())
        .collect();
    if wanted.is_empty() {
        note("NIXDEPLOY_MIRROR_SKIPPED no mirrored host in this publication");
        return Ok(());
    }
    let request = spool.join("request");
    let mut text = format!("revision {revision}\n");
    for path in &wanted {
        text.push_str(path);
        text.push('\n');
    }
    let written = fs::create_dir_all(spool)
        .map_err(|e| e.to_string())
        .and_then(|()| write_atomic(&request, text.as_bytes(), 0o644));
    match written {
        Ok(()) => note(&format!(
            "NIXDEPLOY_MIRROR_QUEUED targets={} revision={revision} request={}",
            wanted.len(),
            request.display()
        )),
        Err(_) => note(&format!(
            "note: NIXDEPLOY_MIRROR_FAILED the mirror request could not be written to {}; the next publication or the mirror job completes the mirror",
            spool.display()
        )),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_build::testing::{built, tmp, Recorder};
    use crate::lease::Settings;

    fn lease(dir: &Path) -> Lease {
        Lease::acquire(&Settings::new(dir.join("lock")), &mut |_| {}).unwrap()
    }

    /// The token is named by file in a private client configuration, never on a command line; then the cache is read back.
    #[test]
    fn one_push_of_the_union_then_the_consumer_reads_it_back() {
        let dir = tmp("celler");
        let token = dir.join("token");
        fs::write(&token, "not-a-real-token\n").unwrap();
        let celler = Celler {
            url: "http://cache.test",
            server: "one",
            cache: "shared",
            token_file: &token,
        };
        let held = lease(&dir);
        let targets = [built("a", "/store/x"), built("b", "/store/y")];
        let mut seen = Vec::new();
        let mut push = |home: &Path, args: &[String]| {
            let config = fs::read_to_string(home.join("celler/config.toml")).unwrap();
            seen.push((args.join(" "), config, home.to_path_buf()));
            true
        };
        let mut nix = Recorder::default();
        publish_realized(&mut nix, &held, &celler, &dir, &targets, &mut push).unwrap();
        let (args, config, home) = &seen[0];
        assert_eq!(
            args,
            "push -j 3 --ignore-upstream-cache-filter one:shared /store/x /store/y"
        );
        assert_eq!(
            config,
            &format!(
                "[servers.one]\nendpoint = \"http://cache.test\"\ntoken-file = \"{}\"\n",
                token.display()
            )
        );
        assert!(!args.contains("not-a-real-token") && !config.contains("not-a-real-token"));
        assert!(!home.exists());
        assert_eq!(
            nix.calls,
            ["path-info --store http://cache.test/shared -r /store/x /store/y"]
        );
    }

    #[test]
    fn a_failed_push_a_missing_token_or_a_lost_lease_publishes_nothing() {
        let dir = tmp("celler-fail");
        let token = dir.join("token");
        fs::write(&token, "t\n").unwrap();
        let mut celler = Celler {
            url: "u",
            server: "one",
            cache: "shared",
            token_file: &token,
        };
        let held = lease(&dir);
        let targets = [built("a", "/store/x")];
        let mut nix = Recorder::default();
        let mut no = |_: &Path, _: &[String]| false;
        assert!(publish_realized(&mut nix, &held, &celler, &dir, &targets, &mut no).is_err());
        let mut never = |_: &Path, _: &[String]| -> bool { panic!("pushed") };
        let absent = dir.join("absent");
        for bad in [Path::new("relative.token"), &absent] {
            celler.token_file = bad;
            assert!(
                publish_realized(&mut nix, &held, &celler, &dir, &targets, &mut never).is_err()
            );
        }
        celler.token_file = &token;
        fs::write(dir.join("lock/owner"), "1:2:3\n").unwrap();
        assert!(publish_realized(&mut nix, &held, &celler, &dir, &targets, &mut never).is_err());
        assert!(nix.calls.is_empty());
    }

    #[test]
    fn the_mirror_is_requested_for_the_named_hosts_only() {
        let dir = tmp("mirror");
        let held = lease(&dir);
        let spool = dir.join("spool");
        let targets = [
            built("nixos-alpha", "/store/a"),
            built("nixos-beta", "/store/b"),
            built("far-gamma", "/store/c"),
        ];
        let mut lines = Vec::new();
        let mut ask = |hosts: &[&str], spool: &Path, revision: &str| {
            request_mirror(
                &held,
                &targets,
                spool,
                revision,
                &["nixos", "far"],
                hosts,
                &mut |l| lines.push(l.to_string()),
            )
        };
        assert!(ask(&["alpha"], Path::new("relative"), "ab12").is_err());
        assert!(ask(&["alpha"], &spool, "not a revision").is_err());
        ask(&["delta"], &spool, "ab12").unwrap();
        assert!(!spool.join("request").exists());
        ask(&["alpha"], &spool, "ab12").unwrap();
        ask(&["alpha", "gamma"], &spool, "cd34").unwrap();
        assert_eq!(
            fs::read_to_string(spool.join("request")).unwrap(),
            "revision cd34\n/store/a\n/store/c\n"
        );
        fs::write(dir.join("blocked"), "").unwrap();
        ask(&["alpha"], &dir.join("blocked/spool"), "ab12").unwrap();
        assert!(lines.last().unwrap().contains("NIXDEPLOY_MIRROR_FAILED"));
    }

    #[test]
    fn every_locked_input_is_archived_once() {
        let dir = tmp("seed");
        let token = dir.join("token");
        fs::write(&token, "t\n").unwrap();
        let celler = Celler {
            url: "u",
            server: "one",
            cache: "shared",
            token_file: &token,
        };
        let mut nix = Recorder {
            answer: r#"{"path":"/store/s","inputs":{"a":{"path":"/store/a","inputs":{"b":{"path":"/store/s"}}}}}"#.into(),
            ..Recorder::default()
        };
        let mut seen = String::new();
        let mut push = |_: &Path, args: &[String]| {
            seen = args.join(" ");
            true
        };
        seed_inputs(&mut nix, &celler, &dir, "flake", &mut push).unwrap();
        assert!(seen.ends_with("one:shared /store/a /store/s"), "{seen}");
    }
}
