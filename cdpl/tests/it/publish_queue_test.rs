//! End-to-end tests for `nixdeploy publish-queue` against the real promotion boundary:
//! an ephemeral Ed25519 key (seed assembled from pieces, so no key-shaped literal ever
//! sits on one source line), a synthetic store, and queue descriptors written the way
//! `nixdeploy_write_descriptor` writes them.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use ed25519_dalek::SigningKey;
use sha2::{Digest, Sha256};

use nixdeploy::manifest::Backend;
use nixdeploy::publish_queue::{run_with_output, Config};
use nixdeploy::release::{
    Artifact, ArtifactProvenance, ArtifactRequirements, BuilderProvenance, ReleaseBootSpec,
    ReleaseHostEntry, ReleasePlaneEntry, SourceProvenance,
};

static NEXT_DIR: AtomicU64 = AtomicU64::new(1);

fn tmpdir(tag: &str) -> PathBuf {
    let serial = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "nixdeploy-pq-{}-{}-{}",
        tag,
        std::process::id(),
        serial
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).expect("create test directory");
    path
}

fn store_path(byte: u8, name: &str) -> String {
    let hash: String = std::iter::repeat_n(format!("{:x}", byte % 16), 32).collect();
    format!("/nix/store/{}-{}", hash, name)
}

fn artifact(path: &str, byte: u8) -> Artifact {
    Artifact {
        target: path.to_string(),
        nar_hash: format!("sha256-{}", BASE64.encode([byte; 32])),
        closure_digest: format!("sha256:{}", format!("{:02x}", byte + 64).repeat(32)),
        provenance: ArtifactProvenance {
            source: SourceProvenance {
                repository: "https://github.com/example/infra".to_string(),
                revision: std::iter::repeat_n('a', 40).collect(),
                lock_digest: format!("sha256:{}", format!("{:02x}", byte).repeat(32)),
            },
            builder: BuilderProvenance {
                id: "builder-a/x86_64-linux".to_string(),
                nix_version: "nix (Determinate Nix 3.22.0) 2.35.1".to_string(),
                store_version: "2.35.1".to_string(),
            },
        },
        requirements: ArtifactRequirements {
            system: "x86_64-linux".to_string(),
            minimum_store_version: "2.18.0".to_string(),
        },
    }
}

fn host_entry(path: &str, byte: u8) -> ReleaseHostEntry {
    ReleaseHostEntry {
        planes: [(
            "nixos".to_string(),
            ReleasePlaneEntry {
                backend: Backend::Nixos,
                identity: None,
                artifact: artifact(path, byte),
                boot: Some(ReleaseBootSpec::None),
                allow_units: Vec::new(),
                transition: None,
            },
        )]
        .into_iter()
        .collect(),
    }
}

struct Env {
    dir: PathBuf,
    queue: PathBuf,
    state: PathBuf,
    store: PathBuf,
    key_file: PathBuf,
    targets_a: PathBuf,
    targets_b: PathBuf,
}

impl Env {
    fn new(tag: &str) -> Self {
        let dir = tmpdir(tag);
        let queue = dir.join("queue");
        let state = dir.join("state");
        let store = dir.join("store");
        fs::create_dir_all(queue.join("gcroots")).expect("queue");
        fs::create_dir_all(&state).expect("state");
        // Targets files live under the (fake) store root; the store paths inside them
        // are the signed payload and must look like Nix store paths.
        let sub_a = store.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-targets");
        let sub_b = store.join("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-targets");
        fs::create_dir_all(&sub_a).expect("store a");
        fs::create_dir_all(&sub_b).expect("store b");

        let candidates_a: BTreeMap<String, ReleaseHostEntry> = [
            (
                "host-a".to_string(),
                host_entry(&store_path(1, "system-a"), 1),
            ),
            (
                "host-b".to_string(),
                host_entry(&store_path(2, "system-b"), 2),
            ),
        ]
        .into_iter()
        .collect();
        let candidates_b: BTreeMap<String, ReleaseHostEntry> = [
            (
                "host-a".to_string(),
                host_entry(&store_path(3, "system-c"), 3),
            ),
            (
                "host-b".to_string(),
                host_entry(&store_path(4, "system-d"), 4),
            ),
        ]
        .into_iter()
        .collect();
        let targets_a = sub_a.join("targets.json");
        let targets_b = sub_b.join("targets.json");
        fs::write(&targets_a, serde_json::to_vec(&candidates_a).unwrap()).expect("targets a");
        fs::write(&targets_b, serde_json::to_vec(&candidates_b).unwrap()).expect("targets b");

        // Ephemeral signing key: seed bytes assembled at run time from pieces.
        let seed: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(7).wrapping_add(13));
        let key = SigningKey::from_bytes(&seed);
        let mut secret = Vec::with_capacity(64);
        secret.extend_from_slice(&seed);
        secret.extend_from_slice(&key.verifying_key().to_bytes());
        let key_file = dir.join("manifest.key");
        fs::write(&key_file, format!("release-1:{}", BASE64.encode(&secret))).expect("key file");
        fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600)).expect("chmod key");

        Self {
            dir,
            queue,
            state,
            store,
            key_file,
            targets_a,
            targets_b,
        }
    }

    fn config(&self) -> Config {
        Config {
            queue: self.queue.clone(),
            state: self.state.clone(),
            signing_key_file: self.key_file.clone(),
            store_root: self.store.clone(),
            pointer: false,
            origin_epoch: None,
            watch_seconds: 0.0,
            watch_interval: 2.0,
        }
    }

    /// Write a descriptor the way `nixdeploy_write_descriptor` does: canonical body
    /// (sorted keys, compact), `requestId` = hash of the body without itself, file
    /// mode `0444`, plus the `<requestId>-targets` GC root symlink.
    fn enqueue(
        &self,
        targets: &Path,
        expected_base: Option<&str>,
        built_at: &str,
        hosts: &[&str],
        planes: &[&str],
    ) -> String {
        let body = serde_json::json!({
            "builtAt": built_at,
            "expectedBase": expected_base,
            "hosts": hosts,
            "planes": planes,
            "schemaVersion": 2,
            "targetsFile": targets.to_string_lossy(),
        });
        // serde_json on a `Value` without preserve_order sorts keys (BTreeMap backing).
        let canonical = serde_json::to_string(&body).expect("canonical");
        let request_id = format!(
            "request-{}",
            hex::encode(Sha256::digest(canonical.as_bytes()))
        );
        let mut full = body;
        full.as_object_mut()
            .expect("object")
            .insert("requestId".to_string(), request_id.clone().into());
        let text = serde_json::to_string_pretty(&full).expect("descriptor");
        let path = self.queue.join(format!("{}.json", request_id));
        fs::write(&path, format!("{}\n", text)).expect("write descriptor");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).expect("chmod 0444");
        #[cfg(unix)]
        {
            let root = self
                .queue
                .join("gcroots")
                .join(format!("{}-targets", request_id));
            let _ = fs::remove_file(&root);
            std::os::unix::fs::symlink(targets, &root).expect("gcroot symlink");
        }
        request_id
    }

    fn result(&self, request_id: &str) -> serde_json::Value {
        let path = self
            .state
            .join("results")
            .join(format!("{}.json", request_id));
        serde_json::from_slice(&fs::read(&path).expect("read result")).expect("parse result")
    }

    fn origin(&self) -> PathBuf {
        self.state.join("origin")
    }
}

#[test]
fn first_request_promotes_and_cleans_up() {
    let env = Env::new("promote");
    let id = env.enqueue(&env.targets_a, None, "2026-08-12T08:00:00Z", &[], &[]);
    let mut out: Vec<u8> = Vec::new();
    run_with_output(&env.config(), &mut out).expect("publish-queue run");
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains(&format!("id={} outcome=promoted", id)),
        "{}",
        text
    );
    assert!(
        text.contains("queued=1 promoted=1 rejected=0 superseded=0 unchanged=0"),
        "{}",
        text
    );
    // The lines `nixdeploy recover` and `promote` printed when the Python worker ran them.
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], r#"{"recoveredDeploymentSetId":null}"#, "{}", text);
    assert!(
        lines[1].starts_with(&format!(r#"{{"version":1,"requestId":"{}""#, id)),
        "{}",
        text
    );
    assert_eq!(env.result(&id)["outcome"]["status"], "promoted");
    assert!(!env.queue.join(format!("{}.json", id)).exists());
    assert!(
        !env.queue
            .join("gcroots")
            .join(format!("{}-targets", id))
            .exists()
            && !env
                .queue
                .join("gcroots")
                .join(format!("{}-targets", id))
                .is_symlink()
    );
    assert!(env.origin().join("channels/stable.json").is_file());
    let _ = fs::remove_dir_all(&env.dir);
}

#[test]
fn reenqueued_request_is_cleanup_only_and_idempotent() {
    let env = Env::new("idempotent");
    let id = env.enqueue(&env.targets_a, None, "2026-08-12T08:00:00Z", &[], &[]);
    let mut out: Vec<u8> = Vec::new();
    run_with_output(&env.config(), &mut out).expect("first run");
    let first_generation = env.result(&id)["outcome"]["generation"].clone();

    // Re-enqueue the identical request: the durable terminal result makes it
    // cleanup-only — no second promotion, no generation bump.
    let id2 = env.enqueue(&env.targets_a, None, "2026-08-12T08:00:00Z", &[], &[]);
    assert_eq!(id, id2);
    let mut out2: Vec<u8> = Vec::new();
    run_with_output(&env.config(), &mut out2).expect("second run");
    let text = String::from_utf8(out2).unwrap();
    assert!(
        text.contains(&format!("id={} outcome=promoted", id)),
        "{}",
        text
    );
    assert_eq!(env.result(&id)["outcome"]["generation"], first_generation);
    assert!(!env.queue.join(format!("{}.json", id)).exists());
    let _ = fs::remove_dir_all(&env.dir);
}

#[test]
fn partial_selector_with_stale_base_is_superseded_and_cleaned() {
    let env = Env::new("superseded");
    let first = env.enqueue(&env.targets_a, None, "2026-08-12T08:00:00Z", &[], &[]);
    let mut out: Vec<u8> = Vec::new();
    run_with_output(&env.config(), &mut out).expect("first run");
    let base_a = env.result(&first)["outcome"]["deploymentSetId"]
        .as_str()
        .expect("deployment set id")
        .to_string();

    // A disjoint full promotion moves stable forward (targets_b).
    let moved = env.enqueue(
        &env.targets_b,
        Some(base_a.as_str()),
        "2026-08-12T09:00:00Z",
        &[],
        &[],
    );
    let mut out_b: Vec<u8> = Vec::new();
    run_with_output(&env.config(), &mut out_b).expect("moving run");
    assert_eq!(env.result(&moved)["outcome"]["status"], "promoted");

    // A partial request built against the OLD base whose selected host-a leaf differs
    // from both the old base and current stable cannot rebase: the promotion boundary
    // answers `superseded` — terminal, queue and gcroot cleaned.
    let third_targets = env.dir.join("targets-c.json");
    // targets_c = targets_a but with a different host-a artifact (byte 5 path), so the
    // selected leaf changed relative to the base it claims.
    let candidates_c: BTreeMap<String, ReleaseHostEntry> = [
        (
            "host-a".to_string(),
            host_entry(&store_path(5, "system-e"), 5),
        ),
        (
            "host-b".to_string(),
            host_entry(&store_path(2, "system-b"), 2),
        ),
    ]
    .into_iter()
    .collect();
    let sub_c = env.store.join("cccccccccccccccccccccccccccccccc-targets");
    fs::create_dir_all(&sub_c).expect("store c");
    let targets_c = sub_c.join("targets.json");
    fs::write(&targets_c, serde_json::to_vec(&candidates_c).unwrap()).expect("targets c");
    let _ = third_targets;
    let second = env.enqueue(
        &targets_c,
        Some(base_a.as_str()),
        "2026-08-12T10:00:00Z",
        &["host-a"],
        &["nixos"],
    );
    let mut out2: Vec<u8> = Vec::new();
    run_with_output(&env.config(), &mut out2).expect("second run");
    let text = String::from_utf8(out2).unwrap();
    assert!(
        text.contains(&format!("id={} outcome=superseded", second)),
        "{}",
        text
    );
    assert_eq!(env.result(&second)["outcome"]["status"], "superseded");
    assert!(!env.queue.join(format!("{}.json", second)).exists());
    assert!(!env
        .queue
        .join("gcroots")
        .join(format!("{}-targets", second))
        .exists());
    let _ = fs::remove_dir_all(&env.dir);
}

#[test]
fn partial_selector_promotes_onto_current_base() {
    let env = Env::new("partial");
    let first = env.enqueue(&env.targets_a, None, "2026-08-12T08:00:00Z", &[], &[]);
    let mut out: Vec<u8> = Vec::new();
    run_with_output(&env.config(), &mut out).expect("first run");
    let base = env.result(&first)["outcome"]["deploymentSetId"]
        .as_str()
        .expect("deployment set id")
        .to_string();

    // Partial selector against the current base: only host-a/nixos moves to the new
    // targets file; host-b keeps its previous leaf.
    let second = env.enqueue(
        &env.targets_b,
        Some(base.as_str()),
        "2026-08-12T09:00:00Z",
        &["host-a"],
        &["nixos"],
    );
    let mut out2: Vec<u8> = Vec::new();
    run_with_output(&env.config(), &mut out2).expect("second run");
    let text = String::from_utf8(out2).unwrap();
    assert!(
        text.contains(&format!("id={} outcome=promoted", second)),
        "{}",
        text
    );
    assert_eq!(env.result(&second)["outcome"]["status"], "promoted");
    let _ = fs::remove_dir_all(&env.dir);
}

#[test]
fn pointer_mode_writes_pointer_channel_with_epoch_and_generation() {
    let env = Env::new("pointer");
    let mut config = env.config();
    config.pointer = true;
    config.origin_epoch = Some(2);
    let id = env.enqueue(&env.targets_a, None, "2026-08-12T08:00:00Z", &[], &[]);
    let mut out: Vec<u8> = Vec::new();
    run_with_output(&config, &mut out).expect("pointer run");
    assert_eq!(env.result(&id)["outcome"]["status"], "promoted");

    let pointer_path = env.origin().join("channels/stable.pointer.json");
    assert!(pointer_path.is_file(), "pointer channel must exist");
    let envelope: serde_json::Value =
        serde_json::from_slice(&fs::read(&pointer_path).expect("read pointer")).expect("parse");
    let payload_b64 = envelope["payload"].as_str().expect("payload");
    let payload = BASE64.decode(payload_b64).expect("decode payload");
    let doc: serde_json::Value = serde_json::from_slice(&payload).expect("pointer payload");
    assert_eq!(doc["originEpoch"], 2);
    assert_eq!(doc["generation"], 1);
    assert_eq!(
        doc["deploymentSetId"],
        env.result(&id)["outcome"]["deploymentSetId"]
    );
    let _ = fs::remove_dir_all(&env.dir);
}

#[test]
fn tampered_descriptor_reusing_request_id_is_rejected_before_promotion() {
    let env = Env::new("tampered");
    let id = env.enqueue(&env.targets_a, None, "2026-08-12T08:00:00Z", &[], &[]);
    // Rewrite the descriptor with a different builtAt but the old requestId (the
    // classic content-addressing attack): validation must refuse before promotion.
    let path = env.queue.join(format!("{}.json", id));
    let mut value: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).expect("read descriptor")).expect("parse");
    value["builtAt"] = "2026-08-12T10:00:00Z".into();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
    fs::write(&path, serde_json::to_string(&value).unwrap()).expect("rewrite");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).expect("chmod 0444");

    let mut out: Vec<u8> = Vec::new();
    let error = run_with_output(&env.config(), &mut out)
        .expect_err("tampered descriptor must fail the drain");
    assert!(
        error
            .to_string()
            .contains("requestId does not match its canonical request bytes"),
        "{}",
        error
    );
    assert!(!env
        .state
        .join("results")
        .join(format!("{}.json", id))
        .exists());
    let _ = fs::remove_dir_all(&env.dir);
}

#[test]
fn newest_request_wins_cas_and_older_is_superseded() {
    let env = Env::new("race");
    // Two full requests against the same (empty) base, different builtAt. Drained
    // newest-first: the newer promotes, the older is superseded.
    let older = env.enqueue(&env.targets_a, None, "2026-08-12T08:00:00Z", &[], &[]);
    let newer = env.enqueue(&env.targets_b, None, "2026-08-12T09:00:00Z", &[], &[]);
    assert_ne!(older, newer);
    let mut out: Vec<u8> = Vec::new();
    run_with_output(&env.config(), &mut out).expect("run");
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains(&format!("id={} outcome=promoted", newer)),
        "{}",
        text
    );
    assert!(
        text.contains(&format!("id={} outcome=superseded", older)),
        "{}",
        text
    );
    assert!(
        text.contains("queued=2 promoted=1 rejected=0 superseded=1 unchanged=0"),
        "{}",
        text
    );
    // Newest printed first.
    let newer_pos = text.find(&newer).expect("newer line");
    let older_pos = text.find(&older).expect("older line");
    assert!(newer_pos < older_pos, "{}", text);
    let _ = fs::remove_dir_all(&env.dir);
}

#[test]
fn watch_mode_drains_a_request_arriving_mid_window() {
    let env = Env::new("watch");
    let mut config = env.config();
    config.watch_seconds = 1.5;
    config.watch_interval = 0.1;

    let queue = env.queue.clone();
    let watch_env = Env {
        dir: env.dir.clone(),
        queue: env.queue.clone(),
        state: env.state.clone(),
        store: env.store.clone(),
        key_file: env.key_file.clone(),
        targets_a: env.targets_a.clone(),
        targets_b: env.targets_b.clone(),
    };
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        let _ = watch_env.enqueue(&watch_env.targets_a, None, "2026-08-12T11:00:00Z", &[], &[]);
        let _ = queue;
    });

    let mut out: Vec<u8> = Vec::new();
    let started = std::time::Instant::now();
    run_with_output(&config, &mut out).expect("watch run");
    handle.join().expect("enqueue thread");
    assert!(started.elapsed() < Duration::from_secs(10), "watch overran");
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("outcome=promoted"), "{}", text);
    assert!(
        glob_count(&env.queue) == 0,
        "queue must be drained: {}",
        text
    );
    let _ = fs::remove_dir_all(&env.dir);
}

fn glob_count(queue: &Path) -> usize {
    fs::read_dir(queue)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| {
                    let name = e.file_name();
                    let s = name.to_string_lossy();
                    s.starts_with("request-") && s.ends_with(".json")
                })
                .count()
        })
        .unwrap_or(0)
}

#[test]
fn a_watch_time_that_is_no_number_stops_the_publisher() {
    for name in [
        "NIXDEPLOY_PUBLISH_WATCH_SECONDS",
        "NIXDEPLOY_PUBLISH_WATCH_INTERVAL",
    ] {
        for value in ["", "soon", "2s"] {
            let out = std::process::Command::new(env!("CARGO_BIN_EXE_nixdeploy"))
                .arg("publish-queue")
                .env("NIXDEPLOY_PUBLISH_QUEUE", "/nonexistent/queue")
                .env(name, value)
                .output()
                .expect("run nixdeploy");
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{name}={value}: {err}");
            assert!(
                err.contains(&format!("{name} {value:?} is not a number")),
                "{err}"
            );
        }
    }
}
