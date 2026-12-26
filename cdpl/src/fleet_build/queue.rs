//! Phase B, the hand-over: what was built becomes the targets file of the run, each artifact with its attestation; package artifacts are
//! pinned; and one immutable request for the publisher is written to its queue. Nothing here signs or publishes.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::plan::Plans;
use super::realize::{Built, Nix};
use crate::atomicfile::write_atomic;
use crate::lease::Lease;

/// Where the artifacts of this run come from and what they need: recorded on every one of them.
#[derive(Debug, Clone)]
pub struct Provenance {
    pub repository: String,
    pub revision: String,
    pub lock_digest: String,
    pub builder_id: String,
    pub nix_version: String,
    pub store_version: String,
    pub system: String,
    pub minimum_store_version: String,
}

fn words(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| (*a).to_string()).collect()
}

fn in_store(path: &str, store: &str) -> bool {
    path.strip_prefix(store)
        .is_some_and(|rest| rest.len() > 1 && rest.starts_with('/'))
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The attestation of one store path: its own NAR hash and a digest over the whole closure, sorted, so the same closure always gives
/// the same digest.
pub fn artifact(
    nix: &mut dyn Nix,
    store: &str,
    from: &Provenance,
    target: &str,
) -> Result<Value, String> {
    if !in_store(target, store) {
        return Err(format!("nixdeploy: refusing non-store artifact: {target}"));
    }
    let listing = nix
        .read(&words(&[
            "path-info",
            "--json-format",
            "1",
            "--json",
            "-r",
            target,
        ]))
        .ok_or_else(|| format!("nixdeploy: cannot read the closure of {target}"))?;
    let closure: Map<String, Value> = serde_json::from_str(&listing)
        .map_err(|e| format!("nixdeploy: the closure listing of {target}: {e}"))?;
    let nar_hash = closure
        .get(target)
        .and_then(|own| own["narHash"].as_str())
        .ok_or_else(|| format!("nixdeploy: no NAR hash for {target}"))?;
    let mut entries = Vec::new();
    for (path, info) in &closure {
        let mut references: Vec<&str> = info["references"]
            .as_array()
            .ok_or_else(|| format!("nixdeploy: no references for {path}"))?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        references.sort_unstable();
        entries.push((
            path,
            json!({"path": path, "narHash": info["narHash"], "references": references}),
        ));
    }
    entries.sort_by(|a, b| a.0.cmp(b.0));
    let canonical = Value::Array(entries.into_iter().map(|(_, e)| e).collect()).to_string();
    Ok(json!({
        "target": target,
        "narHash": nar_hash,
        "closureDigest": format!("sha256:{}", digest(canonical.as_bytes())),
        "provenance": {
            "source": {"repository": from.repository, "revision": from.revision, "lockDigest": from.lock_digest},
            "builder": {"id": from.builder_id, "nixVersion": from.nix_version, "storeVersion": from.store_version},
        },
        "requirements": {"system": from.system, "minimumStoreVersion": from.minimum_store_version},
    }))
}

/// One plane of the targets file. Boot authority is explicit: a NixOS artifact always declares it, only NixOS and system-manager
/// backends can have it, and only a managed one can carry a rescue system.
#[allow(clippy::too_many_arguments)]
pub fn record_target(
    targets: &mut Map<String, Value>,
    host: &str,
    plane: &str,
    backend: &str,
    identity: Option<&str>,
    boot_mode: Option<&str>,
    artifact: Value,
    rescue: Option<Value>,
) -> Result<(), String> {
    let bootable = backend == "nixos" || backend == "system-manager";
    let boot = match boot_mode {
        None if backend == "nixos" => {
            return Err(format!(
                "nixdeploy: nixos artifact {host}/{plane} must declare boot authority"
            ))
        }
        None => None,
        Some("none" | "managed") if !bootable => {
            return Err(format!(
                "nixdeploy: {backend} cannot declare boot authority"
            ))
        }
        Some("none") if rescue.is_some() => {
            return Err(format!(
                "nixdeploy: unmanaged boot artifact {host}/{plane} cannot carry nixrescue"
            ))
        }
        Some("none") => Some(json!({"mode": "none"})),
        Some("managed") => {
            let mut roles = json!({"primary": {"artifact": artifact}});
            if let Some(rescue) = rescue {
                roles["nixrescue"] = json!({ "artifact": rescue });
            }
            Some(json!({"mode": "managed", "roles": roles}))
        }
        Some(other) => {
            return Err(format!(
                "nixdeploy: unknown boot mode for {host}/{plane}: {other}"
            ))
        }
    };
    let mut leaf = json!({"backend": backend, "artifact": artifact});
    if let Some(identity) = identity {
        leaf["identity"] = json!(identity);
    }
    if let Some(boot) = boot {
        leaf["boot"] = boot;
    }
    let entry = targets
        .entry(host.to_string())
        .or_insert_with(|| json!({"planes": {}}));
    entry["planes"][plane] = leaf;
    Ok(())
}

/// A package is no part of a host's deployment set: its latest cache-complete output is pinned under its stable name, so that
/// retention never has to evaluate a moving branch to find it again.
pub fn pin(
    lease: &Lease,
    dir: &Path,
    store: &str,
    name: &str,
    target: &str,
) -> Result<String, String> {
    lease.still_owned()?;
    let safe = !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    if !safe || !in_store(target, store) || !dir.is_absolute() {
        return Err(format!("nixdeploy: invalid cache pin: {name}"));
    }
    let fail = |e: std::io::Error| format!("nixdeploy: {}: {e}", dir.display());
    fs::create_dir_all(dir).map_err(fail)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o750)).map_err(fail)?;
    write_atomic(&dir.join(name), format!("{target}\n").as_bytes(), 0o444)?;
    Ok(format!("NIXDEPLOY_CACHE_PIN name={name} target={target}"))
}

/// Carries out the publication lines of the plan: planes go into the targets file, packages are pinned. A record that fails is
/// reported and the rest goes on; the run ends red.
#[allow(clippy::too_many_arguments)]
pub fn apply(
    nix: &mut dyn Nix,
    lease: &Lease,
    store: &str,
    from: &Provenance,
    plans: &Plans,
    realized: &[Built],
    pin_dir: &Path,
    note: &mut dyn FnMut(&str),
) -> Result<(Map<String, Value>, bool), String> {
    lease.still_owned()?;
    let mut targets = Map::new();
    let mut complete = true;
    for line in plans.publication_lines().lines() {
        if let Err(e) = apply_line(
            nix,
            lease,
            store,
            from,
            line,
            realized,
            pin_dir,
            &mut targets,
            note,
        ) {
            note(&e);
            complete = false;
        }
    }
    Ok((targets, complete))
}

#[allow(clippy::too_many_arguments)]
fn apply_line(
    nix: &mut dyn Nix,
    lease: &Lease,
    store: &str,
    from: &Provenance,
    line: &str,
    realized: &[Built],
    pin_dir: &Path,
    targets: &mut Map<String, Value>,
    note: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let fields: Vec<&str> = line.split('|').collect();
    let [kind, name, plane, backend, identity, boot, target_id, rescue_id] = fields[..] else {
        return Err(format!(
            "nixdeploy-build: unreadable publication line: {line}"
        ));
    };
    let path = |id: &str| {
        realized
            .iter()
            .find(|b| b.id == id)
            .map(|b| b.target.as_str())
            .ok_or_else(|| format!("nixdeploy-build: no realized target for {id}"))
    };
    let some = |value: &str| (value != "-").then(|| value.to_string());
    let target = path(target_id)?;
    match kind {
        "plane" => {
            let rescue = match some(rescue_id) {
                Some(id) => Some(artifact(nix, store, from, path(&id)?)?),
                None => None,
            };
            let own = artifact(nix, store, from, target)?;
            record_target(
                targets,
                name,
                plane,
                backend,
                some(identity).as_deref(),
                some(boot).as_deref(),
                own,
                rescue,
            )
        }
        "package" => {
            note(&pin(lease, pin_dir, store, name, target)?);
            Ok(())
        }
        _ => Err(format!(
            "nixdeploy-build: unknown publication plan kind: {kind}"
        )),
    }
}

/// The deployment-set ID of the published manifest, read only as the optimistic-concurrency hint: authenticity is judged where the
/// manifest is signed, and a stale hint can only give `superseded`, never move the pointer. `status` and `body` of fetching it.
pub fn published_base(status: u16, body: &str) -> Result<Option<String>, String> {
    use base64::Engine as _;
    match status {
        404 => Ok(None),
        200 => {
            let bad = || "nixdeploy: the published manifest names no deployment set".to_string();
            let envelope: Value = serde_json::from_str(body).map_err(|_| bad())?;
            let payload = envelope["payload"].as_str().ok_or_else(bad)?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(payload)
                .map_err(|_| bad())?;
            let inner: Value = serde_json::from_slice(&bytes).map_err(|_| bad())?;
            let id = inner["deploymentSetId"]
                .as_str()
                .filter(|id| is_set_id(id))
                .ok_or_else(bad)?;
            Ok(Some(id.to_string()))
        }
        other => Err(format!("nixdeploy: stable channel returned HTTP {other}")),
    }
}

fn is_set_id(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

pub struct Queue<'a> {
    pub dir: &'a Path,
    pub store: &'a str,
    /// The run's own root directory: the targets file is rooted there until the queue's root exists.
    pub run_roots: &'a Path,
    /// Where the targets file is written before it goes into the store.
    pub scratch: &'a Path,
    /// Whether the run was limited by any selector or exclusion.
    pub partial: bool,
}

/// Writes the request (schema 2) and returns its content-derived ID. `base` is asked last, after everything expensive.
pub fn enqueue(
    nix: &mut dyn Nix,
    lease: &Lease,
    queue: &Queue<'_>,
    targets: &Map<String, Value>,
    built_at: &str,
    base: &mut dyn FnMut() -> Result<Option<String>, String>,
    note: &mut dyn FnMut(&str),
) -> Result<String, String> {
    lease.still_owned()?;
    if !queue.dir.is_absolute() {
        return Err(format!(
            "nixdeploy-build: publish queue must be absolute: {}",
            queue.dir.display()
        ));
    }
    let fail = |e: std::io::Error| format!("nixdeploy-build: the publication request: {e}");
    let file = queue.scratch.join("nixdeploy-targets.json");
    let mut text = serde_json::to_string_pretty(&Value::Object(targets.clone()))
        .map_err(|e| format!("nixdeploy-build: the targets file: {e}"))?;
    text.push('\n');
    fs::write(&file, text).map_err(fail)?;
    let link = queue.run_roots.join("result-targets");
    if link.symlink_metadata().is_ok() || !nix.add_file(&file, "nixdeploy-targets.json", &link) {
        return Err("nixdeploy-build: the targets file could not be put into the store".into());
    }
    let stored: PathBuf = fs::read_link(&link).map_err(fail)?;
    let stored = stored.to_string_lossy().into_owned();
    if !in_store(&stored, queue.store) {
        return Err(format!(
            "nixdeploy-build: the targets file is not in the store: {stored}"
        ));
    }
    // The producer owns entries and the publisher's group removes them: never tighten these shared modes.
    let roots = queue.dir.join("gcroots");
    fs::create_dir_all(&roots).map_err(fail)?;
    for dir in [queue.dir, roots.as_path()] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o770)).map_err(fail)?;
    }
    // The publisher indexes by the receivers' names; a limited run must keep what it did not build.
    let (mut hosts, mut planes) = (Vec::new(), BTreeSet::new());
    if queue.partial {
        for (host, entry) in targets {
            hosts.push(host.clone());
            if let Some(of) = entry["planes"].as_object() {
                planes.extend(of.keys().cloned());
            }
        }
    }
    let expected = base()?;
    let shown = expected.clone().unwrap_or_else(|| "none".into());
    note(&format!("NIXDEPLOY_BASE_CAPTURED base={shown}"));
    if expected.as_deref().is_some_and(|id| !is_set_id(id)) {
        return Err("nixdeploy-build: the expected base is no deployment-set ID".into());
    }
    let mut body = json!({
        "schemaVersion": 2,
        "targetsFile": stored,
        "expectedBase": expected,
        "builtAt": built_at,
        "hosts": hosts,
        "planes": planes,
    });
    // The publisher recomputes this from the compact body with sorted keys.
    let id = format!("request-{}", digest(body.to_string().as_bytes()));
    body["requestId"] = json!(id);
    let mut text = serde_json::to_string_pretty(&body)
        .map_err(|e| format!("nixdeploy-build: the publication request: {e}"))?;
    text.push('\n');
    if !nix.add_root(&roots.join(format!("{id}-targets")), &stored) {
        return Err("nixdeploy-build: the targets file could not be rooted".into());
    }
    let descriptor = queue.dir.join(format!("{id}.json"));
    match fs::read(&descriptor) {
        Ok(there) if there == text.as_bytes() => {}
        Ok(_) => {
            return Err(format!(
                "nixdeploy-build: request ID collision at {}",
                descriptor.display()
            ))
        }
        Err(_) => write_atomic(&descriptor, text.as_bytes(), 0o444)?,
    }
    note(&format!(
        "NIXDEPLOY_PUBLICATION_QUEUED request={id} base={shown}"
    ));
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_build::testing::{built, tmp, Recorder};
    use crate::lease::Settings;
    use crate::publish_queue::{read_immutable_descriptor, validate_descriptor};

    fn from() -> Provenance {
        Provenance {
            repository: "repo".into(),
            revision: "rev".into(),
            lock_digest: "sha256:l".into(),
            builder_id: "builder".into(),
            nix_version: "2".into(),
            store_version: "3".into(),
            system: "sys".into(),
            minimum_store_version: "1".into(),
        }
    }

    const CLOSURE: &str = r#"{"/s/b":{"narHash":"hb","references":["/s/b","/s/a"]},"/s/a":{"narHash":"ha","references":[],"ultimate":true}}"#;

    /// The digest covers the closure in one order, whatever order the store answers in.
    #[test]
    fn an_artifact_is_attested_over_its_sorted_closure() {
        let mut nix = Recorder {
            answer: CLOSURE.into(),
            ..Recorder::default()
        };
        let a = artifact(&mut nix, "/s", &from(), "/s/b").unwrap();
        assert_eq!(a["narHash"], "hb");
        let canonical = r#"[{"narHash":"ha","path":"/s/a","references":[]},{"narHash":"hb","path":"/s/b","references":["/s/a","/s/b"]}]"#;
        assert_eq!(
            a["closureDigest"],
            format!("sha256:{}", digest(canonical.as_bytes()))
        );
        assert!(artifact(&mut nix, "/s", &from(), "/tmp/x").is_err());
    }

    #[test]
    fn boot_authority_is_explicit_and_fail_closed() {
        let art = || json!({"target": "t"});
        let mut t = Map::new();
        for (backend, boot, rescue) in [
            ("nixos", None, false),
            ("home-manager", Some("none"), false),
            ("nixos", Some("none"), true),
            ("nixos", Some("other"), false),
        ] {
            let rescue = rescue.then(art);
            assert!(record_target(&mut t, "h", "p", backend, None, boot, art(), rescue).is_err());
        }
        assert!(t.is_empty());
        record_target(
            &mut t,
            "h",
            "nixos",
            "nixos",
            None,
            Some("managed"),
            art(),
            Some(art()),
        )
        .unwrap();
        record_target(
            &mut t,
            "h",
            "home-manager",
            "home-manager",
            Some("u"),
            None,
            art(),
            None,
        )
        .unwrap();
        assert_eq!(
            t["h"]["planes"]["nixos"]["boot"]["roles"]["nixrescue"]["artifact"],
            art()
        );
        assert_eq!(t["h"]["planes"]["home-manager"]["identity"], "u");
        assert!(t["h"]["planes"]["home-manager"].get("boot").is_none());
    }

    #[test]
    fn a_failing_record_does_not_stop_the_others() {
        let dir = tmp("apply");
        let held = Lease::acquire(&Settings::new(dir.join("lock")), &mut |_| {}).unwrap();
        let mut nix = Recorder {
            answer: CLOSURE.into(),
            ..Recorder::default()
        };
        let mut plans = Plans::default();
        plans.package("gone", "absent").unwrap();
        plans.package("tool", "p").unwrap();
        let mut lines = Vec::new();
        let (targets, complete) = apply(
            &mut nix,
            &held,
            "/s",
            &from(),
            &plans,
            &[built("p", "/s/b")],
            &dir.join("pins"),
            &mut |l| lines.push(l.to_string()),
        )
        .unwrap();
        assert!(!complete && targets.is_empty());
        assert_eq!(fs::read_to_string(dir.join("pins/tool")).unwrap(), "/s/b\n");
        assert!(lines[0].contains("no realized target for absent"));
        assert!(pin(&held, &dir.join("pins"), "/s", "..", "/s/b").is_err());
    }

    #[test]
    fn the_published_base_is_a_hint_or_nothing() {
        use base64::Engine as _;
        let id = format!("sha256:{}", "a".repeat(64));
        let payload = base64::engine::general_purpose::STANDARD
            .encode(json!({"deploymentSetId": id}).to_string());
        let body = json!({ "payload": payload }).to_string();
        assert_eq!(published_base(200, &body).unwrap(), Some(id));
        assert_eq!(published_base(404, "").unwrap(), None);
        assert!(published_base(500, "").is_err());
        assert!(published_base(200, "{}").is_err());
    }

    /// The publisher itself accepts what is queued: the ID and every field are checked by its own reader.
    #[test]
    fn the_queued_request_passes_the_publishers_own_validation() {
        let dir = tmp("queue");
        let store = dir.join("store");
        let run = dir.join("run");
        for d in [&store, &run] {
            fs::create_dir(d).unwrap();
        }
        struct Store(PathBuf, Recorder);
        impl Nix for Store {
            fn run(&mut self, a: &[String]) -> bool {
                self.1.run(a)
            }
            fn read(&mut self, a: &[String]) -> Option<String> {
                self.1.read(a)
            }
            fn dry_run(&mut self, a: &[String]) -> (bool, String) {
                self.1.dry_run(a)
            }
            fn add_file(&mut self, file: &Path, name: &str, link: &Path) -> bool {
                let to = self
                    .0
                    .join(format!("00000000000000000000000000000000-{name}"));
                fs::copy(file, &to).unwrap();
                std::os::unix::fs::symlink(to, link).is_ok()
            }
            fn add_root(&mut self, root: &Path, path: &str) -> bool {
                self.1.add_root(root, path)
            }
        }
        let mut nix = Store(store.clone(), Recorder::default());
        let held = Lease::acquire(&Settings::new(dir.join("lock")), &mut |_| {}).unwrap();
        let mut targets = Map::new();
        record_target(
            &mut targets,
            "rt",
            "nixos",
            "nixos",
            None,
            Some("none"),
            json!({}),
            None,
        )
        .unwrap();
        let store_text = store.to_string_lossy().into_owned();
        let queue = Queue {
            dir: &dir.join("queue"),
            store: &store_text,
            run_roots: &run,
            scratch: &dir,
            partial: true,
        };
        let id = enqueue(
            &mut nix,
            &held,
            &queue,
            &targets,
            "2026-01-02T03:04:05Z",
            &mut || Ok(None),
            &mut |_| {},
        )
        .unwrap();
        let path = queue.dir.join(format!("{id}.json"));
        let value = read_immutable_descriptor(&path).unwrap();
        let parsed = validate_descriptor(&path, &value, &store).unwrap();
        assert_eq!(parsed.hosts, ["rt"]);
        assert_eq!(parsed.planes, ["nixos"]);
        assert_eq!(parsed.expected_base, None);
        assert!(nix.1.calls[0].starts_with("add-root "));
    }
}
