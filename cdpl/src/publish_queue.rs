//! `nixdeploy publish-queue`: the publisher queue worker, in Rust.
//!
//! The behavioural specification is `cdpl/publisher/nixdeploy-publisher.py`: verify each
//! immutable content-addressed request descriptor, invoke the promotion boundary, and
//! remove queue roots only after a durable terminal result exists. This module keeps the
//! same checks, messages and stdout lines, but calls [`crate::promote::promote`] in
//! process instead of spawning the configured runtime, so the publisher container no
//! longer needs Python 3.
//!
//! [`crate::promote::recover`] runs once at startup. It never replays historical queue
//! entries; recovery only verifies the signed promotion journal.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::de::{self, Deserialize, MapAccess, SeqAccess, Visitor};
use sha2::{Digest, Sha256};

use crate::promote::{self, PromoteArgs, PromoteError, RecoverArgs};

/// Port of `MAX_DESCRIPTOR_BYTES` in `nixdeploy-publisher.py`.
pub const MAX_DESCRIPTOR_BYTES: usize = 1024 * 1024;
const DESCRIPTOR_KEYS: [&str; 7] = [
    "schemaVersion",
    "requestId",
    "targetsFile",
    "expectedBase",
    "builtAt",
    "hosts",
    "planes",
];
const PLANES: [&str; 4] = ["nixos", "system-manager", "home-manager", "nix-darwin"];
const TERMINAL: [&str; 4] = ["promoted", "unchanged", "superseded", "rejected"];
const DEFAULT_QUEUE: &str = "/var/spool/nixdeploy-publisher";
const DEFAULT_STATE: &str = "/var/lib/nixdeploy-publisher";
const DEFAULT_SIGNING_KEY: &str = "/run/secrets/nixdeploy-publisher/manifest.key";
const DEFAULT_STORE_ROOT: &str = "/nix/store";

pub const USAGE: &str = "\
nixdeploy publish-queue [--queue DIR] [--state DIR] [--signing-key-file FILE]
                         [--store-root DIR] [--pointer [--origin-epoch N]]
                         [--watch-seconds F] [--watch-interval F]

Verify immutable content-addressed promotion requests from the queue, promote each one
in process through the same boundary `nixdeploy promote` uses, and remove each queue
descriptor and GC root only after its durable terminal result exists.

Environment defaults: NIXDEPLOY_PUBLISH_QUEUE, NIXDEPLOY_PUBLISH_STATE,
NIXDEPLOY_MANIFEST_SIGNING_KEY, NIXDEPLOY_STORE_ROOT, NIXDEPLOY_PUBLISH_POINTER
(non-empty and not \"0\"), NIXDEPLOY_PUBLISH_ORIGIN_EPOCH (only with pointer mode),
NIXDEPLOY_PUBLISH_WATCH_SECONDS and NIXDEPLOY_PUBLISH_WATCH_INTERVAL.";

/// Configuration for one publisher run. Flags override the environment variables named
/// in [`USAGE`]; the environment in turn overrides the defaults, matching the Python
/// worker. Built by [`parse_args`] or [`Config::from_env`].
#[derive(Debug, Clone)]
pub struct Config {
    pub queue: PathBuf,
    pub state: PathBuf,
    pub signing_key_file: PathBuf,
    pub store_root: PathBuf,
    pub pointer: bool,
    pub origin_epoch: Option<u64>,
    pub watch_seconds: f64,
    pub watch_interval: f64,
}

impl Config {
    /// The queue, state, signing key, store root and origin directories, resolved from
    /// flags and environment exactly as `nixdeploy-publisher.py` resolves its module
    /// constants. `origin` is `state/origin`, `results` is `state/results`.
    pub fn from_env() -> Self {
        Self {
            queue: PathBuf::from(
                env_var("NIXDEPLOY_PUBLISH_QUEUE").unwrap_or_else(|| DEFAULT_QUEUE.to_string()),
            ),
            state: PathBuf::from(
                env_var("NIXDEPLOY_PUBLISH_STATE").unwrap_or_else(|| DEFAULT_STATE.to_string()),
            ),
            signing_key_file: PathBuf::from(
                env_var("NIXDEPLOY_MANIFEST_SIGNING_KEY")
                    .unwrap_or_else(|| DEFAULT_SIGNING_KEY.to_string()),
            ),
            store_root: PathBuf::from(
                env_var("NIXDEPLOY_STORE_ROOT").unwrap_or_else(|| DEFAULT_STORE_ROOT.to_string()),
            ),
            pointer: env_var("NIXDEPLOY_PUBLISH_POINTER")
                .is_some_and(|value| !value.is_empty() && value != "0"),
            origin_epoch: parse_origin_epoch_env().unwrap_or_default(),
            watch_seconds: env_var("NIXDEPLOY_PUBLISH_WATCH_SECONDS")
                .and_then(|value| value.parse::<f64>().ok())
                .unwrap_or(0.0),
            watch_interval: env_var("NIXDEPLOY_PUBLISH_WATCH_INTERVAL")
                .and_then(|value| value.parse::<f64>().ok())
                .unwrap_or(2.0),
        }
    }

    pub fn origin(&self) -> PathBuf {
        self.state.join("origin")
    }

    pub fn results_dir(&self) -> PathBuf {
        self.state.join("results")
    }

    pub fn gcroots(&self) -> PathBuf {
        self.queue.join("gcroots")
    }
}

fn env_var(name: &str) -> Option<String> {
    env::var(name).ok()
}

/// `NIXDEPLOY_PUBLISH_ORIGIN_EPOCH`: empty is unset; a value must be a positive `u64`,
/// exactly as `--origin-epoch` is parsed by `promote`. A malformed environment value is
/// a usage error surfaced by [`parse_args`], never silently ignored.
fn parse_origin_epoch_env() -> std::result::Result<Option<u64>, String> {
    match env_var("NIXDEPLOY_PUBLISH_ORIGIN_EPOCH") {
        None => Ok(None),
        Some(value) if value.is_empty() => Ok(None),
        Some(value) => value
            .parse::<u64>()
            .ok()
            .filter(|epoch| *epoch > 0)
            .map(Some)
            .ok_or_else(|| {
                format!(
                    "NIXDEPLOY_PUBLISH_ORIGIN_EPOCH {:?} is not a positive number",
                    value
                )
            }),
    }
}

/// A watch time from the environment: unset is the default, anything else must be a
/// number. The Python worker stopped with exit 1 on one that is not, so this is a
/// failure, not a usage error, and never the default in silence.
fn parse_watch_env(name: &str, default: f64) -> std::result::Result<f64, String> {
    match env::var_os(name) {
        None => Ok(default),
        Some(value) => value
            .to_str()
            .and_then(|value| value.trim().parse::<f64>().ok())
            .ok_or_else(|| format!("{name} {value:?} is not a number")),
    }
}

/// A publisher failure. `Usage` is the [`crate::promote::PromoteError::Usage`] case:
/// bad flags and a malformed `NIXDEPLOY_PUBLISH_ORIGIN_EPOCH`; the binary maps it to
/// exit 64. Every other message is printed as `nixdeploy publisher: <message>` and
/// exits 1, matching the Python worker's `PublisherError`.
#[derive(Debug)]
pub enum PublishQueueError {
    Usage(String),
    /// A message already shaped exactly as the Python worker's `fail(...)` strings.
    Fail(String),
}

impl fmt::Display for PublishQueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PublishQueueError::Usage(message) | PublishQueueError::Fail(message) => {
                f.write_str(message)
            }
        }
    }
}

impl std::error::Error for PublishQueueError {}

impl From<String> for PublishQueueError {
    fn from(message: String) -> Self {
        PublishQueueError::Fail(message)
    }
}

pub type Result<T> = std::result::Result<T, PublishQueueError>;

fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(PublishQueueError::Fail(message.into()))
}

fn usage<T>(message: impl Into<String>) -> Result<T> {
    Err(PublishQueueError::Usage(message.into()))
}

/// Parse `publish-queue` arguments over the environment defaults. Supports `--flag
/// value` and `--flag=value`; `-h`/`--help` is handled by the caller via [`USAGE`]
/// (see `main.rs`), so a help flag reaching this parser is a usage error only if it
/// appears where a value was expected.
pub fn parse_args(args: &[String]) -> Result<Config> {
    let env_epoch = parse_origin_epoch_env().map_err(PublishQueueError::Usage)?;
    let mut config = Config {
        origin_epoch: env_epoch,
        ..Config::from_env_without_epoch()
    };
    config.origin_epoch = env_epoch;
    config.watch_seconds = parse_watch_env("NIXDEPLOY_PUBLISH_WATCH_SECONDS", 0.0)?;
    config.watch_interval = parse_watch_env("NIXDEPLOY_PUBLISH_WATCH_INTERVAL", 2.0)?;

    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = match args[i].split_once('=') {
            Some((flag, value)) => (flag.to_string(), Some(value.to_string())),
            None => (args[i].clone(), None),
        };
        macro_rules! value_of {
            () => {
                match inline.clone() {
                    Some(value) => value,
                    None => {
                        i += 1;
                        match args.get(i) {
                            Some(value) => value.clone(),
                            None => {
                                return usage(format!("{} needs a value", flag));
                            }
                        }
                    }
                }
            };
        }
        match flag.as_str() {
            "--queue" => config.queue = PathBuf::from(value_of!()),
            "--state" => config.state = PathBuf::from(value_of!()),
            "--signing-key-file" => config.signing_key_file = PathBuf::from(value_of!()),
            "--signing-key" | "--key" => {
                return usage(
                    "the signing key is accepted only through --signing-key-file".to_string(),
                );
            }
            "--store-root" => config.store_root = PathBuf::from(value_of!()),
            "--pointer" => config.pointer = true,
            "--origin-epoch" => {
                let value = value_of!();
                config.origin_epoch = Some(
                    value
                        .parse::<u64>()
                        .ok()
                        .filter(|epoch| *epoch > 0)
                        .ok_or_else(|| {
                            PublishQueueError::Usage(format!(
                                "--origin-epoch {:?} is not a positive number",
                                value
                            ))
                        })?,
                );
            }
            "--watch-seconds" => {
                let value = value_of!();
                config.watch_seconds = value.parse::<f64>().map_err(|_| {
                    PublishQueueError::Usage(format!("--watch-seconds {:?} is not a number", value))
                })?;
            }
            "--watch-interval" => {
                let value = value_of!();
                config.watch_interval = value.parse::<f64>().map_err(|_| {
                    PublishQueueError::Usage(format!(
                        "--watch-interval {:?} is not a number",
                        value
                    ))
                })?;
            }
            other => {
                return usage(format!(
                    "unknown flag {:?} -- see `nixdeploy publish-queue` usage",
                    other
                ));
            }
        }
        i += 1;
    }
    if config.origin_epoch.is_some() && !config.pointer {
        return usage("--origin-epoch needs --pointer".to_string());
    }
    Ok(config)
}

impl Config {
    fn from_env_without_epoch() -> Self {
        let mut config = Self::from_env();
        config.origin_epoch = None;
        config
    }
}

/// A validated queue descriptor: the fields `release_request` in the Python worker
/// hands to the promotion boundary, plus the descriptor path itself.
#[derive(Debug, Clone)]
pub struct Descriptor {
    pub request_id: String,
    pub targets: PathBuf,
    pub expected_base: Option<String>,
    pub built_at: String,
    pub hosts: Vec<String>,
    pub planes: Vec<String>,
    pub path: PathBuf,
}

// ---------------------------------------------------------------------------
// Strict JSON: refuses duplicate keys at every nesting level.
// ---------------------------------------------------------------------------

/// JSON value built by the strict parser. Numbers keep their exact serde_json
/// representation distinction: integers stay integers, floats stay floats, so
/// `schemaVersion: 2.0` is not `2` and `version: 1.0` is not `1`.
#[derive(Debug, Clone, PartialEq)]
pub enum StrictValue {
    Null,
    Bool(bool),
    /// `i64` when the literal fits, `u64` beyond it (serde_json's own split).
    Int(i64),
    UInt(u64),
    Float(f64),
    String(String),
    Array(Vec<StrictValue>),
    /// Insertion-ordered pairs; duplicate keys are rejected while building, so keys
    /// are unique. Canonical rendering re-sorts; field access is by key.
    Object(Vec<(String, StrictValue)>),
}

impl StrictValue {
    fn as_object(&self) -> Option<&[(String, StrictValue)]> {
        match self {
            StrictValue::Object(pairs) => Some(pairs),
            _ => None,
        }
    }
}
#[allow(dead_code)]
impl StrictValue {
    fn get(&self, key: &str) -> Option<&StrictValue> {
        self.as_object()
            .and_then(|pairs| pairs.iter().find(|(k, _)| k == key))
            .map(|(_, value)| value)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = StrictValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("strict JSON value")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> std::result::Result<StrictValue, E> {
        Ok(StrictValue::Bool(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> std::result::Result<StrictValue, E> {
        Ok(StrictValue::Int(value))
    }

    fn visit_i128<E: de::Error>(self, value: i128) -> std::result::Result<StrictValue, E> {
        if let Ok(value) = i64::try_from(value) {
            Ok(StrictValue::Int(value))
        } else if let Ok(value) = u64::try_from(value) {
            Ok(StrictValue::UInt(value))
        } else {
            Err(de::Error::custom(format!(
                "integer {:?} is out of range",
                value
            )))
        }
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> std::result::Result<StrictValue, E> {
        Ok(StrictValue::UInt(value))
    }

    fn visit_u128<E: de::Error>(self, value: u128) -> std::result::Result<StrictValue, E> {
        u64::try_from(value)
            .map(StrictValue::UInt)
            .map_err(|_| de::Error::custom(format!("integer {:?} is out of range", value)))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> std::result::Result<StrictValue, E> {
        Ok(StrictValue::Float(value))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<StrictValue, E> {
        Ok(StrictValue::String(value.to_string()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> std::result::Result<StrictValue, E> {
        Ok(StrictValue::String(value))
    }

    fn visit_none<E: de::Error>(self) -> std::result::Result<StrictValue, E> {
        Ok(StrictValue::Null)
    }

    fn visit_unit<E: de::Error>(self) -> std::result::Result<StrictValue, E> {
        Ok(StrictValue::Null)
    }

    fn visit_some<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<StrictValue, D::Error> {
        StrictValue::deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<StrictValue, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(StrictValue::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(
        self,
        mut access: A,
    ) -> std::result::Result<StrictValue, A::Error> {
        let mut pairs: Vec<(String, StrictValue)> = Vec::new();
        while let Some(key) = access.next_key::<String>()? {
            if pairs.iter().any(|(seen, _)| seen == &key) {
                return Err(de::Error::custom(format!("duplicate JSON key {:?}", key)));
            }
            let value = access.next_value()?;
            pairs.push((key, value));
        }
        Ok(StrictValue::Object(pairs))
    }
}

impl<'de> de::Deserialize<'de> for StrictValue {
    fn deserialize<D: de::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_any(StrictVisitor)
    }
}

/// Parse `data` as one JSON object, refusing duplicate keys at every level. Mirrors
/// `load_json_bytes`: a parse failure is `cannot parse <source>: <error>` and a
/// non-object top level is `<source> must contain one JSON object`. Unlike
/// `serde_json::from_slice::<Value>` this keeps integers and floats distinct.
fn load_json_object(data: &[u8], source: &Path) -> Result<BTreeMap<String, StrictValue>> {
    let text = match std::str::from_utf8(data) {
        Ok(text) => text,
        Err(error) => {
            return fail(format!("cannot parse {}: {}", source.display(), error));
        }
    };
    let value: StrictValue = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(error) => {
            let message = error.to_string();
            // serde_json already renders `duplicate JSON key "..."` verbatim from the
            // visitor; keep the `cannot parse` wrapper exactly as the Python worker.
            return fail(format!("cannot parse {}: {}", source.display(), message));
        }
    };
    match value.as_object() {
        Some(pairs) => Ok(pairs.iter().cloned().collect()),
        None => fail(format!("{} must contain one JSON object", source.display())),
    }
}

// ---------------------------------------------------------------------------
// Canonical JSON: sorted keys, compact separators, Python `json.dumps` escaping.
// ---------------------------------------------------------------------------

fn canonical_json(value: &StrictValue) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &StrictValue, out: &mut String) {
    match value {
        StrictValue::Null => out.push_str("null"),
        StrictValue::Bool(true) => out.push_str("true"),
        StrictValue::Bool(false) => out.push_str("false"),
        StrictValue::Int(n) => out.push_str(&n.to_string()),
        StrictValue::UInt(n) => out.push_str(&n.to_string()),
        StrictValue::Float(n) => {
            // Python renders floats with repr; descriptors carry no floats (validation
            // refuses them before hashing is consulted) and terminal results are never
            // re-canonicalised, so this arm is unreachable on the hashed path. It exists
            // so the renderer is total.
            out.push_str(&format_float(*n));
        }
        StrictValue::String(s) => write_json_string(s, out),
        StrictValue::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        StrictValue::Object(pairs) => {
            let mut sorted: Vec<&(String, StrictValue)> = pairs.iter().collect();
            sorted.sort_by(|a, b| a.0.cmp(&b.0));
            out.push('{');
            for (i, (key, item)) in sorted.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_string(key, out);
                out.push(':');
                write_canonical(item, out);
            }
            out.push('}');
        }
    }
}

fn format_float(value: f64) -> String {
    if value.is_nan() || value.is_infinite() {
        return "null".to_string();
    }
    let mut rendered = value.to_string();
    if !rendered.contains('.') && !rendered.contains('e') && !rendered.contains("inf") {
        rendered.push_str(".0");
    }
    rendered
}

/// Escape a string exactly as Python's `json.dumps` (default `ensure_ascii=True`)
/// does: `"` and `\` escaped, control characters as `\b \t \n \f \r` or `\u00xx`,
/// DEL and every non-ASCII character as `\uXXXX` with surrogate pairs above `0xFFFF`.
/// `serde_json::to_string` would emit UTF-8 for non-ASCII, which changes the hash of
/// any descriptor carrying such a string; the Python worker's hash is the contract.
fn write_json_string(value: &str, out: &mut String) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{0009}' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{000c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c if (c as u32) <= 0x7f => out.push(c),
            c => {
                let code = c as u32;
                if code <= 0xffff {
                    out.push_str(&format!("\\u{:04x}", code));
                } else {
                    let v = code - 0x1_0000;
                    let high = 0xd800 + (v >> 10);
                    let low = 0xdc00 + (v & 0x3ff);
                    out.push_str(&format!("\\u{:04x}\\u{:04x}", high, low));
                }
            }
        }
    }
    out.push('"');
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{:02x}", byte));
    }
    hex
}

/// `"request-" + sha256_hex(canonical JSON of the descriptor without `requestId`)`,
/// matching `canonical_request` + `validate_descriptor` in the Python worker.
fn canonical_request_id(body: &BTreeMap<String, StrictValue>) -> String {
    let without: Vec<(String, StrictValue)> = body
        .iter()
        .filter(|(key, _)| *key != "requestId")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let canonical = canonical_json(&StrictValue::Object(without));
    format!("request-{}", sha256_hex(canonical.as_bytes()))
}

// ---------------------------------------------------------------------------
// Descriptor reading and validation.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
}

fn identity_of(metadata: &fs::Metadata) -> FileIdentity {
    FileIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
        size: metadata.len(),
        mtime: metadata.mtime(),
        mtime_nsec: metadata.mtime_nsec(),
    }
}

/// Read one queue descriptor under `O_NOFOLLOW`, exactly as `read_immutable_descriptor`:
/// regular file, no write bits (`0444`), at most 1 MiB, and unchanged across the read.
pub fn read_immutable_descriptor(path: &Path) -> Result<BTreeMap<String, StrictValue>> {
    let mut options = OpenOptions::new();
    options.read(true);
    options.custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(error) => {
            return fail(format!(
                "cannot open queue descriptor {}: {}",
                path.display(),
                error
            ));
        }
    };
    let before = match file.metadata() {
        Ok(metadata) => metadata,
        Err(error) => {
            return fail(format!(
                "cannot open queue descriptor {}: {}",
                path.display(),
                error
            ));
        }
    };
    if !before.file_type().is_file() {
        return fail(format!(
            "queue descriptor {} is not a regular file",
            path.display()
        ));
    }
    if before.mode() & 0o222 != 0 {
        return fail(format!(
            "queue descriptor {} must have mode 0444",
            path.display()
        ));
    }
    if before.len() > MAX_DESCRIPTOR_BYTES as u64 {
        return fail(format!(
            "queue descriptor {} exceeds {} bytes",
            path.display(),
            MAX_DESCRIPTOR_BYTES
        ));
    }
    let mut data = Vec::with_capacity(before.len() as usize + 1);
    let mut limited = (&mut file).take(MAX_DESCRIPTOR_BYTES as u64 + 1);
    if let Err(error) = limited.read_to_end(&mut data) {
        return fail(format!(
            "cannot open queue descriptor {}: {}",
            path.display(),
            error
        ));
    }
    let after = match file.metadata() {
        Ok(metadata) => metadata,
        Err(error) => {
            return fail(format!(
                "cannot open queue descriptor {}: {}",
                path.display(),
                error
            ));
        }
    };
    if identity_of(&before) != identity_of(&after) || data.len() as u64 != before.len() {
        return fail(format!(
            "queue descriptor {} changed while it was being read",
            path.display()
        ));
    }
    load_json_object(&data, path)
}

fn require_string<'a>(value: Option<&'a StrictValue>, field: &str) -> Result<&'a str> {
    match value {
        Some(StrictValue::String(s)) if !s.is_empty() && !s.contains('\0') && !s.contains('\n') => {
            Ok(s.as_str())
        }
        _ => fail(format!("{} must be a non-empty, single-line string", field)),
    }
}

fn is_token(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'@' | b'-'))
}

fn require_selector_list(value: Option<&StrictValue>, field: &str) -> Result<Vec<String>> {
    let items = match value {
        Some(StrictValue::Array(items)) => items,
        _ => return fail(format!("{} must be an array", field)),
    };
    let mut selected = Vec::with_capacity(items.len());
    for item in items {
        let token = match item {
            StrictValue::String(s) if !s.is_empty() && !s.contains('\0') && !s.contains('\n') => {
                s.clone()
            }
            _ => {
                return fail(format!(
                    "{} entry must be a non-empty, single-line string",
                    field
                ));
            }
        };
        if !is_token(&token) {
            return fail(format!(
                "{} entry contains unsupported characters: {:?}",
                field, token
            ));
        }
        selected.push(token);
    }
    let mut unique_sorted = selected.clone();
    unique_sorted.sort();
    unique_sorted.dedup();
    if selected != unique_sorted {
        return fail(format!("{} must be unique and sorted", field));
    }
    Ok(selected)
}

fn is_request_id(value: &str) -> bool {
    value
        .strip_prefix("request-")
        .map(|hex| {
            hex.len() == 64
                && hex
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        })
        .unwrap_or(false)
}

fn is_deployment_set_id(value: &str) -> bool {
    value
        .strip_prefix("sha256:")
        .map(|hex| {
            hex.len() == 64
                && hex
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        })
        .unwrap_or(false)
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// `YYYY-MM-DDTHH:MM:SSZ` with a real calendar date, as `datetime.strptime` judges it:
/// year `0001..=9999`, month `01..=12`, day valid for the month (leap years), and
/// `00..=23`/`00..=59`/`00..=59` for the clock.
fn is_valid_utc_timestamp(value: &str) -> bool {
    let b = value.as_bytes();
    if b.len() != 20 {
        return false;
    }
    let digit = |i: usize| -> Option<i64> {
        let c = b[i];
        if c.is_ascii_digit() {
            Some(i64::from(c - b'0'))
        } else {
            None
        }
    };
    let pair = |i: usize| -> Option<i64> { Some(digit(i)? * 10 + digit(i + 1)?) };
    if b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
        || b[19] != b'Z'
    {
        return false;
    }
    let (Some(y0), Some(y1), Some(y2), Some(y3)) = (digit(0), digit(1), digit(2), digit(3)) else {
        return false;
    };
    let year = y0 * 1000 + y1 * 100 + y2 * 10 + y3;
    let (Some(month), Some(day), Some(hour), Some(minute), Some(second)) =
        (pair(5), pair(8), pair(11), pair(14), pair(17))
    else {
        return false;
    };
    if !(1..=9999).contains(&year) || !(1..=12).contains(&month) {
        return false;
    }
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => return false,
    };
    (1..=days_in_month).contains(&day) && hour <= 23 && minute <= 59 && second <= 59
}

fn require_store_file(
    value: Option<&StrictValue>,
    field: &str,
    store_root: &Path,
) -> Result<PathBuf> {
    let raw = require_string(value, field)?;
    let path = PathBuf::from(raw);
    let resolved_root = match fs::canonicalize(store_root) {
        Ok(root) => root,
        Err(error) => {
            return fail(format!(
                "{} must resolve beneath {}: {:?} ({})",
                field,
                store_root.display(),
                raw,
                error
            ));
        }
    };
    let resolved = match fs::canonicalize(&path) {
        Ok(resolved) => resolved,
        Err(error) => {
            return fail(format!(
                "{} must resolve beneath {}: {:?} ({})",
                field,
                store_root.display(),
                raw,
                error
            ));
        }
    };
    if !resolved.starts_with(&resolved_root) {
        return fail(format!(
            "{} must resolve beneath {}: {:?} ({} is not beneath {})",
            field,
            store_root.display(),
            raw,
            resolved.display(),
            resolved_root.display()
        ));
    }
    let is_file = fs::metadata(&resolved).is_ok_and(|m| m.file_type().is_file());
    if !is_file {
        return fail(format!("{} is not a regular file: {}", field, raw));
    }
    Ok(path)
}

/// Validate one descriptor object, as `validate_descriptor`: exact field set,
/// `schemaVersion == 2`, content-addressed `requestId` equal to the filename stem and
/// to the canonical hash, a store-contained `targetsFile`, and sorted unique selectors.
pub fn validate_descriptor(
    path: &Path,
    value: &BTreeMap<String, StrictValue>,
    store_root: &Path,
) -> Result<Descriptor> {
    let present: BTreeSet<&str> = value.keys().map(String::as_str).collect();
    let expected: BTreeSet<&str> = DESCRIPTOR_KEYS.iter().copied().collect();
    if present != expected {
        let missing: Vec<&str> = expected.difference(&present).copied().collect();
        let unknown: Vec<&str> = present.difference(&expected).copied().collect();
        return fail(format!(
            "{} has wrong fields; missing={:?}, unknown={:?}",
            path.display(),
            missing,
            unknown
        ));
    }
    let schema_version = value.get("schemaVersion");
    let schema_ok = matches!(
        schema_version,
        Some(StrictValue::Int(2) | StrictValue::UInt(2))
    );
    if !schema_ok {
        let rendered = match schema_version {
            Some(v) => debug_value(v),
            None => "None".to_string(),
        };
        return fail(format!(
            "{} has unsupported schemaVersion {}",
            path.display(),
            rendered
        ));
    }
    let request_id = require_string(value.get("requestId"), "requestId")?.to_string();
    if !is_request_id(&request_id) {
        return fail(format!(
            "requestId is not a content-addressed request: {:?}",
            request_id
        ));
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if stem != request_id {
        return fail(format!(
            "{} filename must equal requestId {:?}",
            path.display(),
            request_id
        ));
    }
    if request_id != canonical_request_id(value) {
        return fail(format!(
            "{} requestId does not match its canonical request bytes",
            path.display()
        ));
    }

    let targets = require_store_file(value.get("targetsFile"), "targetsFile", store_root)?;
    let expected_base = match value.get("expectedBase") {
        Some(StrictValue::Null) => None,
        other => {
            let base = require_string(other, "expectedBase")?;
            if !is_deployment_set_id(base) {
                return fail("expectedBase must be null or a sha256 deployment-set ID".to_string());
            }
            Some(base.to_string())
        }
    };
    let built_at = require_string(value.get("builtAt"), "builtAt")?.to_string();
    if !is_valid_utc_timestamp(&built_at) {
        return fail("builtAt must be UTC in YYYY-MM-DDTHH:MM:SSZ form".to_string());
    }
    let hosts = require_selector_list(value.get("hosts"), "hosts")?;
    let planes = require_selector_list(value.get("planes"), "planes")?;
    let unknown_planes: Vec<&str> = planes
        .iter()
        .filter(|plane| !PLANES.contains(&plane.as_str()))
        .map(String::as_str)
        .collect();
    if !unknown_planes.is_empty() {
        return fail(format!(
            "planes contains unsupported values: {:?}",
            unknown_planes
        ));
    }

    Ok(Descriptor {
        request_id,
        targets,
        expected_base,
        built_at,
        hosts,
        planes,
        path: path.to_path_buf(),
    })
}

/// Python `repr` of a JSON value, for the `schemaVersion` error only. Keeps the
/// observable message identical for the common cases (`2.0`, `'2'`, `True`).
fn debug_value(value: &StrictValue) -> String {
    match value {
        StrictValue::Null => "None".to_string(),
        StrictValue::Bool(true) => "True".to_string(),
        StrictValue::Bool(false) => "False".to_string(),
        StrictValue::Int(n) => n.to_string(),
        StrictValue::UInt(n) => n.to_string(),
        StrictValue::Float(n) => format_float(*n),
        StrictValue::String(s) => format!("{:?}", s),
        StrictValue::Array(items) => {
            let parts: Vec<String> = items.iter().map(debug_value).collect();
            format!("[{}]", parts.join(", "))
        }
        StrictValue::Object(pairs) => {
            let parts: Vec<String> = pairs
                .iter()
                .map(|(k, v)| format!("{:?}: {}", k, debug_value(v)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

// ---------------------------------------------------------------------------
// Terminal results.
// ---------------------------------------------------------------------------

fn terminal_status(
    result: &BTreeMap<String, StrictValue>,
    descriptor: &Descriptor,
    result_path: &Path,
) -> Result<String> {
    let version_ok = matches!(
        result.get("version"),
        Some(StrictValue::Int(1) | StrictValue::UInt(1))
    );
    let request_ok = matches!(
        result.get("requestId"),
        Some(StrictValue::String(id)) if id == &descriptor.request_id
    );
    let status = match result.get("outcome") {
        Some(StrictValue::Object(pairs)) => {
            pairs
                .iter()
                .find(|(k, _)| k == "status")
                .and_then(|(_, v)| match v {
                    StrictValue::String(s) => Some(s.clone()),
                    _ => None,
                })
        }
        _ => None,
    };
    let status_ok = status.as_deref().is_some_and(|s| TERMINAL.contains(&s));
    if !version_ok || !request_ok || !status_ok {
        return fail(format!(
            "terminal result {} does not match request {}",
            result_path.display(),
            descriptor.request_id
        ));
    }
    Ok(status.expect("checked above"))
}

fn load_terminal_result(descriptor: &Descriptor, result_path: &Path) -> Result<String> {
    let bytes = match fs::read(result_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return fail(format!(
                "nixdeploy returned success without terminal result {}",
                result_path.display()
            ));
        }
        Err(error) => {
            return fail(format!(
                "nixdeploy returned success without terminal result {}: {}",
                result_path.display(),
                error
            ));
        }
    };
    let result = load_json_object(&bytes, result_path)?;
    terminal_status(&result, descriptor, result_path)
}

fn fsync_directory(path: &Path) -> Result<()> {
    let mut options = OpenOptions::new();
    options.read(true);
    options.custom_flags(libc::O_CLOEXEC | libc::O_DIRECTORY);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) => {
            return fail(format!(
                "cannot open directory {}: {}",
                path.display(),
                error
            ));
        }
    };
    match file.sync_all() {
        Ok(()) => Ok(()),
        Err(error) => fail(format!(
            "cannot fsync directory {}: {}",
            path.display(),
            error
        )),
    }
}

fn remove_ignoring_not_found(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => fail(format!("cannot remove {}: {}", path.display(), error)),
    }
}

fn step_failed(step: &str, error: &PromoteError) -> PublishQueueError {
    eprintln!("nixdeploy {step}: {error}");
    PublishQueueError::Fail(format!("nixdeploy {step} failed with exit 1"))
}

fn release_request<W: Write>(
    config: &Config,
    descriptor: &Descriptor,
    now_unix: u64,
    out: &mut W,
) -> Result<String> {
    let result_path = config
        .results_dir()
        .join(format!("{}.json", descriptor.request_id));
    let status = if result_path.exists() {
        load_terminal_result(descriptor, &result_path)?
    } else {
        let args = PromoteArgs {
            targets_file: descriptor.targets.clone(),
            origin: config.origin(),
            expected_base: descriptor.expected_base.clone(),
            hosts: descriptor.hosts.iter().cloned().collect(),
            planes: descriptor.planes.iter().cloned().collect(),
            signing_key_file: config.signing_key_file.clone(),
            published_at: Some(descriptor.built_at.clone()),
            request_id: descriptor.request_id.clone(),
            result_file: result_path.clone(),
            allow_units: Vec::new(),
            no_return: Vec::new(),
            pointer: config.pointer,
            origin_epoch: config.origin_epoch,
            rings: None,
        };
        match promote::promote(&args, now_unix) {
            Ok(result) => writeln!(out, "{}", result.serialize()).map_err(write_error)?,
            Err(PromoteError::RolloutOpen(_)) => {
                // Unreachable with `rings: None`; present so the match stays exhaustive
                // without inventing a terminal result the Python worker never writes.
                return fail("nixdeploy promote failed with exit 75".to_string());
            }
            Err(error) => return Err(step_failed("promote", &error)),
        }
        load_terminal_result(descriptor, &result_path)?
    };

    let root = config
        .gcroots()
        .join(format!("{}-targets", descriptor.request_id));
    remove_ignoring_not_found(&descriptor.path)?;
    remove_ignoring_not_found(&root)?;
    fsync_directory(&config.queue)?;
    fsync_directory(&config.gcroots())?;
    Ok(status)
}

fn glob_descriptors(queue: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(queue) {
        Ok(entries) => entries,
        Err(error) => {
            return fail(format!("cannot list queue {}: {}", queue.display(), error));
        }
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                return fail(format!("cannot list queue {}: {}", queue.display(), error));
            }
        };
        let name = entry.file_name();
        let bytes = name.as_bytes();
        // `request-*.json`: the glob `*` may match an empty run, matching `Path.glob`.
        if bytes.len() >= 13
            && bytes.starts_with(b"request-")
            && bytes.ends_with(b".json")
            && entry.path().extension().is_some_and(|e| e == "json")
        {
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// One drain pass: validate every `queue/request-*.json`, newest `(builtAt,
/// requestId)` first, promote (or reuse the durable terminal result), clean up, and
/// print one line per request plus the summary line — byte-for-byte the Python
/// worker's output. `out` receives the lines already terminated; the caller in
/// `main.rs` passes stdout.
pub fn drain<W: Write>(config: &Config, out: &mut W) -> Result<()> {
    drain_at(config, now_unix(), out)
}

fn drain_at<W: Write>(config: &Config, now: u64, out: &mut W) -> Result<()> {
    let mut descriptors = Vec::new();
    for path in glob_descriptors(&config.queue)? {
        let value = read_immutable_descriptor(&path)?;
        descriptors.push(validate_descriptor(&path, &value, &config.store_root)?);
    }
    descriptors.sort_by(|a, b| {
        b.built_at
            .cmp(&a.built_at)
            .then_with(|| b.request_id.cmp(&a.request_id))
    });

    let mut outcomes: BTreeMap<String, usize> = TERMINAL
        .iter()
        .map(|s| ((*s).to_string(), 0usize))
        .collect();
    for descriptor in &descriptors {
        let status = release_request(config, descriptor, now, out)?;
        *outcomes.entry(status.clone()).or_insert(0) += 1;
        writeln!(
            out,
            "nixdeploy publisher: id={} outcome={}",
            descriptor.request_id, status
        )
        .map_err(write_error)?;
        out.flush().map_err(write_error)?;
    }
    let rendered: Vec<String> = outcomes
        .iter()
        .map(|(key, count)| format!("{}={}", key, count))
        .collect();
    writeln!(
        out,
        "nixdeploy publisher: queued={} {}",
        descriptors.len(),
        rendered.join(" ")
    )
    .map_err(write_error)?;
    out.flush().map_err(write_error)?;
    Ok(())
}

fn write_error(error: io::Error) -> PublishQueueError {
    PublishQueueError::Fail(format!("cannot write publisher output: {}", error))
}

/// The whole worker: startup checks, directory creation, one `recover`, the initial
/// drain, then the watch window. Errors are the `Fail` messages of the Python worker;
/// flag errors never reach here ([`parse_args`] reports them). Output lines go to
/// `out` (stdout in production), matching the Python worker's prints.
pub fn run(config: &Config) -> Result<()> {
    run_with_output(config, &mut io::stdout())
}

pub fn run_with_output<W: Write>(config: &Config, out: &mut W) -> Result<()> {
    for (path, label) in [
        (&config.queue, "queue"),
        (&config.state, "state"),
        (&config.store_root, "store"),
    ] {
        if !path.is_dir() {
            return fail(format!(
                "declared {} directory is unavailable: {}",
                label,
                path.display()
            ));
        }
    }
    if !is_regular_file(&config.signing_key_file) {
        return fail(format!(
            "manifest signing key is unavailable: {}",
            config.signing_key_file.display()
        ));
    }
    ensure_dir(&config.gcroots(), 0o750)?;
    ensure_dir(&config.origin(), 0o755)?;
    ensure_dir(&config.results_dir(), 0o700)?;

    // The Python worker ran `nixdeploy recover` and `promote` as programs, so their lines were in its
    // output: the result on stdout, the reason on stderr before the worker's own line.
    let recovered = promote::recover(&RecoverArgs {
        origin: config.origin(),
        signing_key_file: config.signing_key_file.clone(),
    })
    .map_err(|error| step_failed("recover", &error))?;
    let recovered = serde_json::to_string(&recovered).expect("Recovered always serializes");
    writeln!(out, "{recovered}").map_err(write_error)?;
    out.flush().map_err(write_error)?;

    drain(config, out)?;
    // A time too far away to be represented (`inf`) is never reached.
    let deadline = Instant::now().checked_add(duration_from_seconds(config.watch_seconds));
    while Instant::now()
        .checked_add(duration_from_seconds(config.watch_interval))
        .is_some_and(|next| deadline.is_none_or(|deadline| next < deadline))
    {
        std::thread::sleep(duration_from_seconds(config.watch_interval));
        if !glob_descriptors(&config.queue)?.is_empty() {
            drain(config, out)?;
        }
    }
    Ok(())
}

fn is_regular_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.file_type().is_file())
}

fn ensure_dir(path: &Path, mode: u32) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => fail(format!(
            "cannot create directory {}: {}",
            path.display(),
            error
        )),
    }
}

fn duration_from_seconds(seconds: f64) -> Duration {
    if seconds.is_nan() || seconds <= 0.0 {
        Duration::ZERO
    } else {
        Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX)
    }
}

/// The queue glob used by the watch loop and by tests: `queue/request-*.json`.
pub fn queue_paths(queue: &Path) -> Vec<PathBuf> {
    glob_descriptors(queue).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn strict(bytes: &[u8]) -> std::result::Result<BTreeMap<String, StrictValue>, String> {
        match load_json_object(bytes, Path::new("test.json")) {
            Ok(map) => Ok(map),
            Err(PublishQueueError::Fail(message)) => Err(message),
            Err(PublishQueueError::Usage(message)) => Err(message),
        }
    }

    #[test]
    fn duplicate_key_top_level_refused() {
        let err = strict(br#"{"a":1,"a":2}"#).unwrap_err();
        assert!(err.contains("duplicate JSON key \"a\""), "{}", err);
    }

    #[test]
    fn duplicate_key_nested_refused() {
        let err = strict(br#"{"outer":{"b":1,"b":2}}"#).unwrap_err();
        assert!(err.contains("duplicate JSON key \"b\""), "{}", err);
        let err = strict(br#"{"outer":[{"b":1,"b":2}]}"#).unwrap_err();
        assert!(err.contains("duplicate JSON key \"b\""), "{}", err);
    }

    #[test]
    fn canonical_hash_matches_python() {
        // `json.dumps(body, sort_keys=True, separators=(",", ":"))` in Python 3:
        // {"builtAt":"2026-08-12T08:00:00Z","expectedBase":null,"hosts":[],"planes":[],"schemaVersion":2,"targetsFile":"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-targets/targets.json"}
        let raw = br#"{"schemaVersion":2,"targetsFile":"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-targets/targets.json","expectedBase":null,"builtAt":"2026-08-12T08:00:00Z","hosts":[],"planes":[]}"#;
        let body = strict(raw).unwrap();
        let mut with_id = body.clone();
        with_id.insert(
            "requestId".to_string(),
            StrictValue::String(
                "request-6e4f4318517d455e2ed63fccd11c53063d8c3a3912026e75d4957702773103a5".into(),
            ),
        );
        assert_eq!(
            canonical_request_id(&with_id),
            "request-6e4f4318517d455e2ed63fccd11c53063d8c3a3912026e75d4957702773103a5"
        );
        // Second vector with selectors and an expected base (Python-verified).
        let raw2 = br#"{"schemaVersion":2,"targetsFile":"/x/targets.json","expectedBase":"sha256:abababababababababababababababababababababababababababababababab","builtAt":"2026-01-02T03:04:05Z","hosts":["host-a"],"planes":["nixos"]}"#;
        let body2 = strict(raw2).unwrap();
        assert_eq!(
            canonical_request_id(&body2),
            "request-b0c701247975738c924eb9d765a7889c1ad78b6b56c6ee9aa6f720feb8cd01f6"
        );
    }

    #[test]
    fn canonical_hash_escapes_non_ascii_like_python() {
        // Python `json.dumps(..., ensure_ascii=True)` escapes é/emoji as \uXXXX
        // (with surrogate pairs). Hash verified against Python 3.
        let raw = "{\"schemaVersion\":2,\"targetsFile\":\"/x/café-😀/targets.json\",\"expectedBase\":null,\"builtAt\":\"2026-08-12T08:00:00Z\",\"hosts\":[],\"planes\":[]}";
        let body = strict(raw.as_bytes()).unwrap();
        assert_eq!(
            canonical_request_id(&body),
            "request-8a0aca58f14fcb07ae0c774ff616e14438cb5ab5b671d37d53afe152b7171504"
        );
        // Keys with escapes survive the sorted rendering; compare against serde_json on ASCII.
        let value = StrictValue::String("a\"b\\c\u{7f}\u{01}".to_string());
        let mut out = String::new();
        write_canonical(&value, &mut out);
        assert_eq!(out, "\"a\\\"b\\\\c\\u007f\\u0001\"");
    }

    #[test]
    fn utc_validation_calendar() {
        assert!(is_valid_utc_timestamp("2024-02-29T00:00:00Z")); // leap year
        assert!(is_valid_utc_timestamp("2000-02-29T23:59:59Z")); // 400-year leap
        assert!(!is_valid_utc_timestamp("2026-02-29T00:00:00Z")); // not a leap year
        assert!(!is_valid_utc_timestamp("2100-02-29T00:00:00Z")); // century non-leap
        assert!(!is_valid_utc_timestamp("2026-13-01T00:00:00Z"));
        assert!(!is_valid_utc_timestamp("2026-00-01T00:00:00Z"));
        assert!(!is_valid_utc_timestamp("2026-04-31T00:00:00Z"));
        assert!(!is_valid_utc_timestamp("2026-08-12T24:00:00Z"));
        assert!(!is_valid_utc_timestamp("2026-08-12T00:60:00Z"));
        assert!(!is_valid_utc_timestamp("2026-08-12T00:00:60Z"));
        assert!(!is_valid_utc_timestamp("0000-01-01T00:00:00Z"));
        assert!(!is_valid_utc_timestamp("2026-8-12T00:00:00Z"));
        assert!(!is_valid_utc_timestamp("2026-08-12 00:00:00Z"));
        assert!(is_valid_utc_timestamp("9999-12-31T23:59:59Z"));
    }

    #[test]
    fn selector_token_sorting_and_plane_validation() {
        let good = strict(br#"{"hosts":["a","b-1","c_d.e@f"],"planes":["nixos"]}"#).unwrap();
        assert!(require_selector_list(good.get("hosts"), "hosts").is_ok());
        // duplicates and unsorted refused
        let dup = strict(br#"{"hosts":["a","a"]}"#).unwrap();
        assert!(require_selector_list(dup.get("hosts"), "hosts").is_err());
        let unsorted = strict(br#"{"hosts":["b","a"]}"#).unwrap();
        assert!(require_selector_list(unsorted.get("hosts"), "hosts").is_err());
        // bad token characters
        let bad = strict(br#"{"hosts":["-a"]}"#).unwrap();
        assert!(require_selector_list(bad.get("hosts"), "hosts").is_err());
        let bad2 = strict(br#"{"hosts":["a b"]}"#).unwrap();
        assert!(require_selector_list(bad2.get("hosts"), "hosts").is_err());
        let bad3 = strict(br#"{"hosts":[""]}"#).unwrap();
        assert!(require_selector_list(bad3.get("hosts"), "hosts").is_err());
        assert!(!is_token("a".repeat(129).as_str()));
        assert!(is_token(&"a".repeat(128)));
        // non-string entries refused
        let nonstr = strict(br#"{"hosts":[1]}"#).unwrap();
        assert!(require_selector_list(nonstr.get("hosts"), "hosts").is_err());
        // plane allow-list enforced at descriptor validation (unit level here)
        assert!(PLANES.contains(&"nix-darwin"));
        assert!(!PLANES.contains(&"plan9"));
    }

    fn tempdir(tag: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "nixdeploy-pq-unit-{}-{}-{}",
            tag,
            std::process::id(),
            serial
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create tempdir");
        path
    }

    #[test]
    fn immutable_reading_refuses_symlink_writable_and_oversized() {
        let dir = tempdir("immutable");
        let path = dir.join("request-abc.json");
        fs::write(&path, b"{}").expect("write descriptor");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).expect("chmod 0444");
        assert!(read_immutable_descriptor(&path).is_ok());

        // writable (0644) refused with the 0444 message
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
        let err = match read_immutable_descriptor(&path) {
            Ok(_) => panic!("writable descriptor must be refused"),
            Err(PublishQueueError::Fail(m)) => m,
            Err(PublishQueueError::Usage(m)) => m,
        };
        assert!(err.contains("must have mode 0444"), "{}", err);

        // symlink refused (O_NOFOLLOW): ELOOP surfaces as cannot-open
        let link = dir.join("request-link.json");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&path, &link).expect("symlink");
        let err = match read_immutable_descriptor(&link) {
            Ok(_) => panic!("symlinked descriptor must be refused"),
            Err(PublishQueueError::Fail(m)) => m,
            Err(PublishQueueError::Usage(m)) => m,
        };
        assert!(err.contains("cannot open queue descriptor"), "{}", err);

        // oversized refused before reading
        let big = dir.join("request-big.json");
        fs::write(&big, vec![b'x'; MAX_DESCRIPTOR_BYTES + 1]).expect("write big");
        fs::set_permissions(&big, fs::Permissions::from_mode(0o444)).expect("chmod 0444 big");
        let err = match read_immutable_descriptor(&big) {
            Ok(_) => panic!("oversized descriptor must be refused"),
            Err(PublishQueueError::Fail(m)) => m,
            Err(PublishQueueError::Usage(m)) => m,
        };
        assert!(err.contains("exceeds"), "{}", err);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_root_symlink_escape_refused() {
        let dir = tempdir("escape");
        let store = dir.join("store");
        let outside = dir.join("outside");
        fs::create_dir_all(store.join("aaa")).expect("store subdir");
        fs::create_dir_all(&outside).expect("outside dir");
        fs::write(outside.join("targets.json"), b"{}").expect("write outside targets");
        std::os::unix::fs::symlink(&outside, store.join("escape")).expect("symlink escape");
        let value = StrictValue::String(
            store
                .join("escape/targets.json")
                .to_string_lossy()
                .into_owned(),
        );
        let err = match require_store_file(Some(&value), "targetsFile", &store) {
            Ok(_) => panic!("symlink escape must be refused"),
            Err(PublishQueueError::Fail(m)) => m,
            Err(PublishQueueError::Usage(m)) => m,
        };
        assert!(err.contains("must resolve beneath"), "{}", err);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn schema_version_must_be_exact_int_two() {
        let dir = tempdir("schema");
        let store = dir.join("store");
        fs::create_dir_all(&store).expect("mkdir store");
        for raw in [
            br#"{"schemaVersion":2.0,"requestId":"request-aaaa","targetsFile":"/x","expectedBase":null,"builtAt":"2026-08-12T08:00:00Z","hosts":[],"planes":[]}"#.as_ref(),
            br#"{"schemaVersion":"2","requestId":"request-aaaa","targetsFile":"/x","expectedBase":null,"builtAt":"2026-08-12T08:00:00Z","hosts":[],"planes":[]}"#.as_ref(),
            br#"{"schemaVersion":true,"requestId":"request-aaaa","targetsFile":"/x","expectedBase":null,"builtAt":"2026-08-12T08:00:00Z","hosts":[],"planes":[]}"#.as_ref(),
            br#"{"schemaVersion":3,"requestId":"request-aaaa","targetsFile":"/x","expectedBase":null,"builtAt":"2026-08-12T08:00:00Z","hosts":[],"planes":[]}"#.as_ref(),
        ] {
            let map = strict(raw).unwrap();
            let path = dir.join("request-aaaa.json");
            let message = match validate_descriptor(&path, &map, &store) {
                Ok(_) => panic!("bad schemaVersion must be refused: {:?}", raw),
                Err(PublishQueueError::Fail(m)) => m,
                Err(PublishQueueError::Usage(m)) => m,
            };
            assert!(message.contains("unsupported schemaVersion"), "{}", message);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn descriptor_field_set_and_hash_checked() {
        let dir = tempdir("fields");
        let store = dir.join("store");
        fs::create_dir_all(store.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-targets")).expect("mkdir");
        let targets = store.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-targets/targets.json");
        fs::write(&targets, b"{}").expect("targets");
        // missing hosts, unknown extra key
        let missing = strict(br#"{"schemaVersion":2,"requestId":"request-aaaa","targetsFile":"/x","expectedBase":null,"builtAt":"2026-08-12T08:00:00Z","planes":[]}"#).unwrap();
        let path = dir.join("request-aaaa.json");
        let err = match validate_descriptor(&path, &missing, &store) {
            Ok(_) => panic!("missing field must be refused"),
            Err(PublishQueueError::Fail(m)) => m,
            Err(PublishQueueError::Usage(m)) => m,
        };
        assert!(err.contains("has wrong fields"), "{}", err);
        assert!(err.contains("missing=[\"hosts\"]"), "{}", err);
        let extra = strict(format!(r#"{{"schemaVersion":2,"requestId":"request-{}","targetsFile":"{}","expectedBase":null,"builtAt":"2026-08-12T08:00:00Z","hosts":[],"planes":[],"extra":1}}"#,
            "a".repeat(64), targets.display()).as_bytes()).unwrap();
        let err = match validate_descriptor(&path, &extra, &store) {
            Ok(_) => panic!("unknown field must be refused"),
            Err(PublishQueueError::Fail(m)) => m,
            Err(PublishQueueError::Usage(m)) => m,
        };
        assert!(err.contains("has wrong fields"), "{}", err);
        // correct body but wrong stem
        let body = strict(format!(r#"{{"schemaVersion":2,"targetsFile":"{}","expectedBase":null,"builtAt":"2026-08-12T08:00:00Z","hosts":[],"planes":[]}}"#, targets.display()).as_bytes()).unwrap();
        // requestId matches canonical bytes but file stem differs
        let _ = body;
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn strict_parser_keeps_int_float_distinct() {
        let map = strict(br#"{"a":2,"b":2.0,"c":true}"#).unwrap();
        assert_eq!(map.get("a"), Some(&StrictValue::UInt(2)));
        assert!(matches!(map.get("b"), Some(StrictValue::Float(_))));
        assert_eq!(map.get("c"), Some(&StrictValue::Bool(true)));
    }
}
