//! The permit: where a repository's targets may be delivered, with which bindings, and which hosts checks may
//! call. It is a TOML file, `delivery/<repository name>.toml`, in the product family's private declarations
//! repository, read with git over SSH at that repository's `main` head (see `crate::guard`).
//!
//! Nothing in the delivered repository can add to or change a permit: it is another repository.

use crate::decl::is_name;
use crate::upload::Binding;
use crate::{Error, Result};
use cidf::RepoId;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;

/// One permit file: every target one repository may deliver.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Permit {
    pub schema: u32,
    /// The delivered repository, `owner/name`. A file for another repository is refused.
    pub repository: String,
    /// SSH key fingerprints (`SHA256:...`) whose signature on a commit lets it be delivered.
    pub allowed_signers: Vec<String>,
    /// Commit status contexts that must be `success` on the commit before it is delivered (the release job's
    /// status, as the forge names it).
    pub required_statuses: Vec<String>,
    #[serde(default, rename = "target")]
    pub targets: Vec<PermitTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermitTarget {
    /// The target's name in the repository's `.ci/delivery.toml`.
    pub name: String,
    pub program: String,
    pub account: String,
    pub worker: String,
    /// The register entry that records the owner's word for the first delivery of this target. Without it
    /// the target is refused.
    #[serde(default)]
    pub first_activation: Option<String>,
    /// Where the release of this target is fetched from: the generic package registry (default) or the assets of
    /// a forge release of the delivered repository.
    #[serde(default)]
    pub source: ReleaseOrigin,
    /// Whether the sums need a copy the release does not control (`external`, the default: `--expect-sums` is
    /// mandatory) or the release's own `SHA256SUMS` is the reference (`release`).
    #[serde(default)]
    pub sums: SumsOrigin,
    /// For `source = "release"`: the accounts whose releases may be delivered (the job token's identity and
    /// the writers you trust). Empty: any creator is accepted and only recorded in the journal.
    #[serde(default)]
    pub release_authors: Vec<String>,
    #[serde(default)]
    pub bindings: Bindings,
    pub hosts: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bindings {
    #[serde(default)]
    pub plain_text: bool,
    #[serde(default)]
    pub json: bool,
    #[serde(default)]
    pub assets: bool,
    #[serde(default)]
    pub version_metadata: bool,
    #[serde(default)]
    pub ai: bool,
    #[serde(default)]
    pub d1: Vec<String>,
    #[serde(default)]
    pub kv: Vec<String>,
    #[serde(default)]
    pub r2: Vec<R2Permit>,
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default)]
    pub queues: Vec<String>,
    #[serde(default)]
    pub analytics_engine: Vec<String>,
    #[serde(default)]
    pub durable_objects: Vec<DurableObjectPermit>,
    /// Check shapes and keys without allowlisting any resource: only [`Bindings::allow_all`] sets it.
    #[serde(skip)]
    allow_all: bool,
}

impl Bindings {
    /// A permit that allows every binding and every id or flag. Used only by `cidd check` to
    /// validate the shape of a release's bindings; delivery always uses the permit read from the declarations repository.
    pub fn allow_all() -> Self {
        Self {
            plain_text: true,
            json: true,
            assets: true,
            version_metadata: true,
            ai: true,
            d1: Vec::new(),
            kv: Vec::new(),
            r2: Vec::new(),
            services: Vec::new(),
            queues: Vec::new(),
            analytics_engine: Vec::new(),
            durable_objects: Vec::new(),
            allow_all: true,
        }
    }
}

/// Where the reference for a release's checksums comes from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SumsOrigin {
    /// A copy the release does not control, given as `--expect-sums`; the run is refused without it.
    #[default]
    External,
    /// The release's own `SHA256SUMS` (a host unit has no outside channel).
    Release,
}

/// Where a target's release files come from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReleaseOrigin {
    /// The generic package registry, `owner/program/commit/<file>`.
    #[default]
    Package,
    /// The assets of the forge release `delivery-<program>-<commit>` in the delivered repository.
    Release,
    /// A local directory the build unit wrote and the delivery unit only reads (`--bundle-dir`): the strictest
    /// source, where a host unit pair exists.
    Spool,
}

/// One R2 bucket a release may bind: a plain name allows the bucket in no jurisdiction; a table with a
/// `jurisdiction` allows it only in that jurisdiction (`r2 = ["plain", { bucket = "eu-data", jurisdiction = "eu" }]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum R2Permit {
    Bucket(String),
    InJurisdiction(R2InJurisdiction),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct R2InJurisdiction {
    pub bucket: String,
    pub jurisdiction: String,
}

impl R2Permit {
    fn bucket(&self) -> &str {
        match self {
            R2Permit::Bucket(bucket) => bucket,
            R2Permit::InJurisdiction(entry) => &entry.bucket,
        }
    }

    fn jurisdiction(&self) -> Option<&str> {
        match self {
            R2Permit::Bucket(_) => None,
            R2Permit::InJurisdiction(entry) => Some(&entry.jurisdiction),
        }
    }
}

/// The R2 jurisdictions Cloudflare documents for a bucket binding, besides the default (none): `eu`, `fedramp`,
/// `fedramp-high` and `us`.
pub fn is_r2_jurisdiction(value: &str) -> bool {
    matches!(value, "eu" | "fedramp" | "fedramp-high" | "us")
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DurableObjectPermit {
    pub class_name: String,
    #[serde(default)]
    pub script_name: Option<String>,
}

/// A permit target or its bindings can be passed to [`permitted_bindings`].
pub trait HasBindings {
    fn bindings(&self) -> &Bindings;
}

impl HasBindings for PermitTarget {
    fn bindings(&self) -> &Bindings {
        &self.bindings
    }
}

impl HasBindings for Bindings {
    fn bindings(&self) -> &Bindings {
        self
    }
}

/// The path of a repository's permit in the declarations repository.
pub fn permit_path(repo: &RepoId) -> String {
    format!("delivery/{}.toml", repo.name)
}

impl Permit {
    /// Parse the TOML of a permit file. It must be for `repo`: a permit read for another repository is refused.
    pub fn parse(bytes: &[u8], repo: &RepoId) -> Result<Self> {
        let text =
            std::str::from_utf8(bytes).map_err(|_| Error::Permit("permit is not UTF-8".into()))?;
        let permit: Permit = toml::from_str(text)
            .map_err(|e| Error::Permit(format!("permit does not parse: {e}")))?;
        permit.validate()?;
        if permit.repository != repo.to_string() {
            return Err(Error::Permit(format!(
                "the permit file is for repository {:?}, not {repo}",
                permit.repository
            )));
        }
        Ok(permit)
    }

    /// The permit entry for a target, or `None` when the target has no entry.
    pub fn find(&self, target: &str) -> Option<&PermitTarget> {
        self.targets.iter().find(|entry| entry.name == target)
    }

    fn validate(&self) -> Result<()> {
        if self.schema != 1 {
            return Err(Error::Permit(format!(
                "unsupported permit schema {} (only 1 is supported)",
                self.schema
            )));
        }
        validate_repository(&self.repository)?;
        if self.allowed_signers.is_empty() {
            return Err(Error::Permit(
                "allowed_signers must list at least one SSH key fingerprint".into(),
            ));
        }
        for signer in &self.allowed_signers {
            if !is_fingerprint(signer) {
                return Err(Error::Permit(format!(
                    "allowed_signers entry {signer:?} must be an SSH key fingerprint (SHA256:<43 base64 characters>)"
                )));
            }
        }
        if self.required_statuses.is_empty() {
            return Err(Error::Permit(
                "required_statuses must list at least one commit status context".into(),
            ));
        }
        for context in &self.required_statuses {
            if context.trim().is_empty()
                || context.len() > 200
                || context.chars().any(char::is_control)
            {
                return Err(Error::Permit(format!(
                    "required_statuses entry {context:?} must be a commit status context of 1 to 200 characters"
                )));
            }
        }
        let mut seen = HashSet::new();
        for entry in &self.targets {
            if !is_name(&entry.name) {
                return Err(Error::Permit(format!(
                    "permit target {:?} must match [a-z0-9-]+",
                    entry.name
                )));
            }
            if !is_name(&entry.program) {
                return Err(Error::Permit(format!(
                    "permit target {}: program {:?} must match [a-z0-9-]+",
                    entry.name, entry.program
                )));
            }
            if !is_account(&entry.account) {
                return Err(Error::Permit(format!(
                    "permit target {}: account {:?} must be 32 hex characters",
                    entry.name, entry.account
                )));
            }
            if !is_worker_name(&entry.worker) {
                return Err(Error::Permit(format!(
                    "permit target {}: worker {:?} must match ^[a-z][a-z0-9-]{{0,62}}$",
                    entry.name, entry.worker
                )));
            }
            if let Some(line) = &entry.first_activation {
                if line.trim().is_empty() || line.len() > 300 || line.chars().any(char::is_control)
                {
                    return Err(Error::Permit(format!(
                        "permit target {}: first_activation must be one line (1 to 300 characters) citing the register entry",
                        entry.name
                    )));
                }
            }
            for author in &entry.release_authors {
                if author.trim().is_empty()
                    || author.len() > 100
                    || author.chars().any(|c| c.is_whitespace() || c.is_control())
                {
                    return Err(Error::Permit(format!(
                        "permit target {}: release_authors entry {author:?} must be an account name",
                        entry.name
                    )));
                }
            }
            if entry.hosts.is_empty() {
                return Err(Error::Permit(format!(
                    "permit target {}: at least one host is required",
                    entry.name
                )));
            }
            for host in &entry.hosts {
                if !is_host(host) {
                    return Err(Error::Permit(format!(
                        "permit target {}: host {:?} is not a valid host name",
                        entry.name, host
                    )));
                }
            }
            for (label, list) in [
                ("d1", &entry.bindings.d1),
                ("kv", &entry.bindings.kv),
                ("services", &entry.bindings.services),
                ("queues", &entry.bindings.queues),
                ("analytics_engine", &entry.bindings.analytics_engine),
            ] {
                if list.iter().any(|item| item.trim().is_empty()) {
                    return Err(Error::Permit(format!(
                        "permit target {}: bindings.{label} contains an empty id",
                        entry.name
                    )));
                }
            }
            for item in &entry.bindings.r2 {
                if item.bucket().trim().is_empty() {
                    return Err(Error::Permit(format!(
                        "permit target {}: bindings.r2 contains an empty bucket",
                        entry.name
                    )));
                }
                if let Some(jurisdiction) = item.jurisdiction() {
                    if !is_r2_jurisdiction(jurisdiction) {
                        return Err(Error::Permit(format!(
                            "permit target {}: bindings.r2 jurisdiction {jurisdiction:?} must be one of \"eu\", \"fedramp\", \"fedramp-high\", \"us\"",
                            entry.name
                        )));
                    }
                }
            }
            for object in &entry.bindings.durable_objects {
                if object.class_name.trim().is_empty() {
                    return Err(Error::Permit(format!(
                        "permit target {}: durable_objects class_name must not be empty",
                        entry.name
                    )));
                }
                if let Some(script) = &object.script_name {
                    if !is_worker_name(script) {
                        return Err(Error::Permit(format!(
                            "permit target {}: durable_objects script_name {:?} must match ^[a-z][a-z0-9-]{{0,62}}$",
                            entry.name, script
                        )));
                    }
                }
            }
            if !seen.insert(entry.name.clone()) {
                return Err(Error::Permit(format!(
                    "permit lists target {} more than once",
                    entry.name
                )));
            }
        }
        Ok(())
    }
}

/// A Worker name: it starts with a letter because it is an RFC 8941 dictionary key in the version override
/// header, and is at most 63 characters.
pub fn is_worker_name(value: &str) -> bool {
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() {
        return false;
    }
    let rest = &value[1..];
    rest.len() <= 62
        && rest
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn is_account(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn validate_repository(value: &str) -> Result<()> {
    let mut parts = value.split('/');
    let owner = parts.next().unwrap_or("");
    let name = parts.next().unwrap_or("");
    if parts.next().is_some()
        || owner.is_empty()
        || name.is_empty()
        || !valid_repo_part(owner)
        || !valid_repo_part(name)
    {
        return Err(Error::Permit(format!(
            "permit repository {value:?} must be owner/name"
        )));
    }
    Ok(())
}

/// An SSH key fingerprint as `ssh-keygen -l` prints it: `SHA256:` and 43 unpadded base64 characters.
pub fn is_fingerprint(value: &str) -> bool {
    value.strip_prefix("SHA256:").is_some_and(|rest| {
        rest.len() == 43
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
    })
}

fn valid_repo_part(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn is_host(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 253
        && !value.starts_with('.')
        && !value.ends_with('.')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

/// Validate every key of the release's flat `wrangler.json` against the permit and return the bindings to
/// upload, typed.
///
/// Each binding section is read in the exact shape wrangler's config reader writes, with unknown fields
/// refused: a binding can never carry a second id the check did not look at. Any binding or setting the permit
/// does not allow refuses the run, naming it. Settings of the Worker itself (triggers, observability, limits,
/// placement and the like) are OpenTofu's and refused here.
pub fn permitted_bindings<P: HasBindings>(flat: &Value, permit: &P) -> Result<Vec<Binding>> {
    let allowed = permit.bindings();
    let object = flat
        .as_object()
        .ok_or_else(|| refused("wrangler.json must be a JSON object".into()))?;
    let mut out = Vec::new();
    for (key, value) in object {
        if value.is_null() {
            continue;
        }
        match key.as_str() {
            // The release's shape, read by the caller (`upload_shape`), not bindings.
            "name"
            | "main"
            | "no_bundle"
            | "base_dir"
            | "find_additional_modules"
            | "compatibility_date"
            | "compatibility_flags"
            | "workers_dev"
            | "preview_urls"
            | "route"
            | "routes" => {}
            "assets" => {
                let assets: raw::Assets = strict(key, value)?;
                if let Some(name) = assets.binding {
                    require(allowed.allow_all || allowed.assets, "assets", &name)?;
                    out.push(Binding::Assets { name });
                }
            }
            "vars" => {
                let vars = value
                    .as_object()
                    .ok_or_else(|| refused("wrangler.json vars must be an object".into()))?;
                for (name, var) in vars {
                    match var {
                        Value::String(text) => {
                            require(allowed.allow_all || allowed.plain_text, "plain text", name)?;
                            out.push(Binding::PlainText {
                                name: name.clone(),
                                text: text.clone(),
                            });
                        }
                        json => {
                            require(allowed.allow_all || allowed.json, "json", name)?;
                            out.push(Binding::Json {
                                name: name.clone(),
                                json: json.clone(),
                            });
                        }
                    }
                }
            }
            "version_metadata" => {
                let item: raw::Named = strict(key, value)?;
                require(
                    allowed.allow_all || allowed.version_metadata,
                    "version_metadata",
                    &item.binding,
                )?;
                out.push(Binding::VersionMetadata { name: item.binding });
            }
            "ai" => {
                let item: raw::Named = strict(key, value)?;
                require(allowed.allow_all || allowed.ai, "ai", &item.binding)?;
                out.push(Binding::Ai { name: item.binding });
            }
            "d1_databases" => {
                for item in strict::<Vec<raw::D1>>(key, value)? {
                    listed(allowed, &allowed.d1, "d1", &item.database_id)?;
                    out.push(Binding::D1 {
                        name: item.binding,
                        id: item.database_id,
                    });
                }
            }
            "kv_namespaces" => {
                for item in strict::<Vec<raw::Kv>>(key, value)? {
                    listed(allowed, &allowed.kv, "kv", &item.id)?;
                    out.push(Binding::KvNamespace {
                        name: item.binding,
                        namespace_id: item.id,
                    });
                }
            }
            "r2_buckets" => {
                for item in strict::<Vec<raw::R2>>(key, value)? {
                    r2_listed(allowed, &item.bucket_name, item.jurisdiction.as_deref())?;
                    out.push(Binding::R2Bucket {
                        name: item.binding,
                        bucket_name: item.bucket_name,
                        jurisdiction: item.jurisdiction,
                    });
                }
            }
            "services" => {
                for item in strict::<Vec<raw::Service>>(key, value)? {
                    if item.entrypoint.is_some() {
                        return Err(refused(format!(
                            "wrangler.json service binding {:?}: an entrypoint is not supported by cidd",
                            item.binding
                        )));
                    }
                    if item.environment.is_some() {
                        return Err(refused(format!(
                            "wrangler.json service binding {:?}: an environment is not supported by cidd",
                            item.binding
                        )));
                    }
                    listed(allowed, &allowed.services, "service", &item.service)?;
                    out.push(Binding::Service {
                        name: item.binding,
                        service: item.service,
                        environment: item.environment,
                    });
                }
            }
            "analytics_engine_datasets" => {
                for item in strict::<Vec<raw::Dataset>>(key, value)? {
                    listed(
                        allowed,
                        &allowed.analytics_engine,
                        "analytics_engine",
                        &item.dataset,
                    )?;
                    out.push(Binding::AnalyticsEngine {
                        name: item.binding,
                        dataset: item.dataset,
                    });
                }
            }
            "queues" => {
                let queues: raw::Queues = strict(key, value)?;
                if !queues.consumers.is_empty() {
                    return Err(refused(
                        "wrangler.json queues.consumers: consumers belong to the Worker's settings (OpenTofu), not a release".into(),
                    ));
                }
                for item in queues.producers {
                    listed(allowed, &allowed.queues, "queue", &item.queue)?;
                    out.push(Binding::Queue {
                        name: item.binding,
                        queue_name: item.queue,
                    });
                }
            }
            "durable_objects" => {
                let objects: raw::DurableObjects = strict(key, value)?;
                for item in objects.bindings {
                    let permitted = allowed.allow_all
                        || allowed.durable_objects.iter().any(|entry| {
                            entry.class_name == item.class_name
                                && entry.script_name == item.script_name
                        });
                    if !permitted {
                        return Err(refused(format!(
                            "wrangler.json durable_objects binding {:?} (class {:?}) is not permitted",
                            item.name, item.class_name
                        )));
                    }
                    out.push(Binding::DurableObjectNamespace {
                        name: item.name,
                        class_name: item.class_name,
                        script_name: item.script_name,
                    });
                }
            }
            other => {
                return Err(refused(format!(
                    "wrangler.json key {other:?} is not a binding cidd delivers; Worker settings are OpenTofu's"
                )));
            }
        }
    }
    let mut names = HashSet::new();
    for binding in &out {
        if !names.insert(binding.name().to_owned()) {
            return Err(refused(format!(
                "wrangler.json binds the name {:?} twice",
                binding.name()
            )));
        }
    }
    Ok(out)
}

fn refused(message: String) -> Error {
    Error::Release(message)
}

fn require(ok: bool, kind: &str, name: &str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(refused(format!(
            "wrangler.json binding {name:?} ({kind}) is not permitted"
        )))
    }
}

/// A bucket binding is permitted when the permit lists that bucket in exactly that jurisdiction (none, `eu` or
/// `fedramp`). A bucket listed plainly is not permitted in a jurisdiction, and the other way round.
fn r2_listed(allowed: &Bindings, bucket: &str, jurisdiction: Option<&str>) -> Result<()> {
    if let Some(value) = jurisdiction {
        if !is_r2_jurisdiction(value) {
            return Err(refused(format!(
                "wrangler.json r2 binding {bucket:?}: jurisdiction {value:?} must be one of \"eu\", \"fedramp\", \"fedramp-high\", \"us\""
            )));
        }
    }
    if allowed.allow_all
        || allowed
            .r2
            .iter()
            .any(|entry| entry.bucket() == bucket && entry.jurisdiction() == jurisdiction)
    {
        return Ok(());
    }
    let place = jurisdiction.map_or_else(
        || "no jurisdiction".to_owned(),
        |j| format!("jurisdiction {j:?}"),
    );
    Err(refused(format!(
        "wrangler.json r2 binding {bucket:?} with {place} is not permitted"
    )))
}

fn listed(allowed: &Bindings, ids: &[String], kind: &str, id: &str) -> Result<()> {
    if allowed.allow_all || ids.iter().any(|entry| entry == id) {
        Ok(())
    } else {
        Err(refused(format!(
            "wrangler.json {kind} binding {id:?} is not permitted"
        )))
    }
}

fn strict<T: serde::de::DeserializeOwned>(key: &str, value: &Value) -> Result<T> {
    serde_json::from_value(value.clone()).map_err(|e| {
        refused(format!(
            "wrangler.json {key} is not in the shape cidd delivers: {e}"
        ))
    })
}

/// The shapes wrangler's config reader writes, with every field cidd does not use refused.
mod raw {
    use serde::Deserialize;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Assets {
        #[allow(dead_code)]
        pub directory: Option<String>,
        pub binding: Option<String>,
        #[allow(dead_code)]
        pub html_handling: Option<serde_json::Value>,
        #[allow(dead_code)]
        pub not_found_handling: Option<serde_json::Value>,
        #[allow(dead_code)]
        pub run_worker_first: Option<serde_json::Value>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Named {
        pub binding: String,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct D1 {
        pub binding: String,
        pub database_id: String,
        #[allow(dead_code)]
        pub database_name: Option<String>,
        #[allow(dead_code)]
        pub migrations_dir: Option<String>,
        #[allow(dead_code)]
        pub migrations_table: Option<String>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Kv {
        pub binding: String,
        pub id: String,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct R2 {
        pub binding: String,
        pub bucket_name: String,
        pub jurisdiction: Option<String>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Service {
        pub binding: String,
        pub service: String,
        pub environment: Option<String>,
        pub entrypoint: Option<String>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Dataset {
        pub binding: String,
        pub dataset: String,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Queues {
        #[serde(default)]
        pub producers: Vec<Producer>,
        #[serde(default)]
        pub consumers: Vec<serde_json::Value>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Producer {
        pub binding: String,
        pub queue: String,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct DurableObjects {
        #[serde(default)]
        pub bindings: Vec<DurableObject>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct DurableObject {
        pub name: String,
        pub class_name: String,
        pub script_name: Option<String>,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FINGERPRINT: &str = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    const PERMIT: &str = r#"
schema = 1
repository = "owner/repo"
allowed_signers = ["SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"]
required_statuses = ["ci / release (push)"]

[[target]]
name = "site"
program = "site"
account = "0123456789abcdef0123456789abcdef"
worker = "site"
first_activation = "register 2026-12-18: the style site goes live on landing"
hosts = ["site.example.com"]

[target.bindings]
plain_text = true
json = true
assets = true
version_metadata = true
ai = false
d1 = ["db-1"]
kv = ["kv-1"]
r2 = ["bucket-1"]
services = ["api"]
queues = ["jobs"]
analytics_engine = ["metrics"]

[[target.bindings.durable_objects]]
class_name = "Room"
"#;

    fn repo() -> RepoId {
        RepoId::new("owner", "repo")
    }

    fn parse(text: &str) -> Result<Permit> {
        Permit::parse(text.as_bytes(), &repo())
    }

    #[test]
    fn the_permit_lives_at_a_path_named_by_the_repository() {
        assert_eq!(permit_path(&repo()), "delivery/repo.toml");
    }

    #[test]
    fn parses_a_valid_permit_and_finds_targets() {
        let permit = parse(PERMIT).unwrap();
        assert_eq!(permit.allowed_signers, vec![FINGERPRINT]);
        let entry = permit.find("site").unwrap();
        assert_eq!(entry.worker, "site");
        assert_eq!(entry.bindings.kv, vec!["kv-1"]);
        assert!(entry
            .first_activation
            .as_deref()
            .unwrap()
            .starts_with("register 2026-12-18"));
        assert!(permit.find("other").is_none());
    }

    #[test]
    fn a_permit_for_another_repository_is_refused() {
        let err = Permit::parse(PERMIT.as_bytes(), &RepoId::new("owner", "other"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("owner/repo") && err.contains("owner/other"),
            "{err}"
        );
    }

    #[test]
    fn a_target_without_first_activation_parses_and_says_so() {
        let text = PERMIT.replace(
            "first_activation = \"register 2026-12-18: the style site goes live on landing\"\n",
            "",
        );
        let permit = parse(&text).unwrap();
        assert!(permit.find("site").unwrap().first_activation.is_none());
        let blank = PERMIT.replace(
            "register 2026-12-18: the style site goes live on landing",
            " ",
        );
        assert!(parse(&blank).is_err());
    }

    #[test]
    fn refuses_unknown_permit_keys() {
        for extra in [
            "checks = []\n",
            "migrations = []\n",
            "approved = true\n",
            "credential = \"cloudflare-deploy\"\n",
        ] {
            let top = PERMIT.replacen("schema = 1\n", &format!("schema = 1\n{extra}"), 1);
            let err = parse(&top).unwrap_err().to_string();
            assert!(err.contains("unknown field"), "{extra}: {err}");
            let in_target =
                PERMIT.replacen("name = \"site\"\n", &format!("name = \"site\"\n{extra}"), 1);
            let err = parse(&in_target).unwrap_err().to_string();
            assert!(err.contains("unknown field"), "{extra}: {err}");
        }
        let inner = PERMIT.replace("ai = false", "ai = false\nsecrets = []");
        assert!(parse(&inner).is_err());
    }

    #[test]
    fn allowed_signers_must_be_fingerprints_and_not_empty() {
        for bad in [
            "allowed_signers = []",
            "allowed_signers = [\"ssh-ed25519 AAAA\"]",
            "allowed_signers = [\"SHA256:short\"]",
        ] {
            let text = PERMIT.replace(
                "allowed_signers = [\"SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\"]",
                bad,
            );
            assert!(parse(&text).is_err(), "{bad}");
        }
    }

    #[test]
    fn refuses_invalid_worker_and_account() {
        let bad_worker = PERMIT.replace("worker = \"site\"", "worker = \"2fa-api\"");
        assert!(parse(&bad_worker).is_err());
        let long_worker = PERMIT.replace(
            "worker = \"site\"",
            &format!("worker = \"{}\"", "a".repeat(64)),
        );
        assert!(parse(&long_worker).is_err());
        let bad_account = PERMIT.replace("0123456789abcdef0123456789abcdef", "not-an-account");
        assert!(parse(&bad_account).is_err());
    }

    #[test]
    fn a_target_listed_twice_is_refused() {
        let twice = format!(
            "{PERMIT}\n{}",
            &PERMIT[PERMIT.find("[[target]]").unwrap()..]
        );
        let err = parse(&twice).unwrap_err().to_string();
        assert!(err.contains("more than once"), "{err}");
    }

    #[test]
    fn permitted_bindings_accepts_and_filters() {
        let permit = parse(PERMIT).unwrap();
        let entry = permit.find("site").unwrap();
        let flat = json!({
            "name": "site",
            "main": "worker/index.js",
            "workers_dev": false,
            "vars": {"PUBLIC": "hello"},
            "kv_namespaces": [{"binding": "KV", "id": "kv-1"}],
            "d1_databases": [{"binding": "DB", "database_id": "db-1"}],
            "durable_objects": {"bindings": [{"name": "ROOM", "class_name": "Room"}]},
            "assets": {"directory": "assets", "binding": "ASSETS"}
        });
        let out = permitted_bindings(&flat, entry).unwrap();
        assert!(out.contains(&Binding::PlainText {
            name: "PUBLIC".into(),
            text: "hello".into()
        }));
        assert!(out.contains(&Binding::KvNamespace {
            name: "KV".into(),
            namespace_id: "kv-1".into()
        }));
        assert!(out.contains(&Binding::D1 {
            name: "DB".into(),
            id: "db-1".into()
        }));
        assert!(out.contains(&Binding::DurableObjectNamespace {
            name: "ROOM".into(),
            class_name: "Room".into(),
            script_name: None
        }));
        assert!(out.contains(&Binding::Assets {
            name: "ASSETS".into()
        }));
        assert_eq!(out.len(), 5);
    }

    #[test]
    fn a_binding_cannot_carry_a_second_id() {
        let permit = parse(PERMIT).unwrap();
        let entry = permit.find("site").unwrap();
        let flat =
            json!({"d1_databases": [{"binding": "DB", "database_id": "db-1", "id": "db-other"}]});
        let err = permitted_bindings(&flat, entry).unwrap_err().to_string();
        assert!(err.contains("not in the shape"), "{err}");
        let flat = json!({"services": [{"binding": "API", "name": "api"}]});
        assert!(permitted_bindings(&flat, entry).is_err());
    }

    #[test]
    fn worker_settings_and_double_names_are_refused() {
        let permit = parse(PERMIT).unwrap();
        let entry = permit.find("site").unwrap();
        for flat in [
            json!({"triggers": {"crons": ["* * * * *"]}}),
            json!({"queues": {"consumers": [{"queue": "jobs"}]}}),
            json!({"build": {"command": "echo"}}),
        ] {
            assert!(permitted_bindings(&flat, entry).is_err(), "{flat}");
        }
        let flat = json!({"vars": {"KV": "x"}, "kv_namespaces": [{"binding": "KV", "id": "kv-1"}]});
        let err = permitted_bindings(&flat, entry).unwrap_err().to_string();
        assert!(err.contains("twice"), "{err}");
    }

    #[test]
    fn permitted_bindings_refuses_a_binding_not_in_the_permit() {
        let permit = parse(PERMIT).unwrap();
        let entry = permit.find("site").unwrap();
        let flat = json!({"kv_namespaces": [{"binding": "KV", "id": "kv-other"}]});
        let err = permitted_bindings(&flat, entry).unwrap_err().to_string();
        assert!(
            err.contains("kv-other") && err.contains("not permitted"),
            "{err}"
        );

        let ai = json!({"ai": {"binding": "AI"}});
        let err = permitted_bindings(&ai, entry).unwrap_err().to_string();
        assert!(err.contains("ai") && err.contains("not permitted"), "{err}");

        let doo = json!({"durable_objects": {"bindings": [{"class_name": "Other"}]}});
        assert!(permitted_bindings(&doo, entry).is_err());
    }

    #[test]
    fn service_binding_environment_is_refused() {
        let permit = parse(PERMIT).unwrap();
        let entry = permit.find("site").unwrap();
        let flat = json!({
            "services": [{"binding": "API", "service": "api", "environment": "staging"}]
        });
        let err = permitted_bindings(&flat, entry).unwrap_err().to_string();
        assert!(err.contains("environment"), "{err}");
    }

    #[test]
    fn allow_all_checks_shapes_but_allows_every_id() {
        let flat = json!({
            "name": "site",
            "vars": {"PUBLIC": "hello", "NUMBER": 1},
            "ai": {"binding": "AI"},
            "d1_databases": [{"binding": "DB", "database_id": "any-db"}],
            "kv_namespaces": [{"binding": "KV", "id": "any-kv"}],
            "r2_buckets": [{"binding": "B", "bucket_name": "any-bucket"}],
            "services": [{"binding": "API", "service": "any-service"}],
            "queues": {"producers": [{"binding": "Q", "queue": "any-queue"}]},
            "analytics_engine_datasets": [{"binding": "DS", "dataset": "any-dataset"}],
            "durable_objects": {"bindings": [{"name": "ROOM", "class_name": "Any"}]}
        });
        let bindings = permitted_bindings(&flat, &Bindings::allow_all()).unwrap();
        assert_eq!(bindings.len(), 10);

        let bad = json!({
            "kv_namespaces": [{"binding": "KV", "id": "any-kv", "preview_id": "x"}]
        });
        assert!(permitted_bindings(&bad, &Bindings::allow_all()).is_err());
        let refused = json!({"triggers": {"crons": ["*/5 * * * *"]}});
        assert!(permitted_bindings(&refused, &Bindings::allow_all()).is_err());
    }

    fn permit_with_r2(entries: &str) -> Permit {
        parse(&PERMIT.replace("r2 = [\"bucket-1\"]", &format!("r2 = {entries}"))).unwrap()
    }

    #[test]
    fn r2_in_the_eu_jurisdiction_is_permitted_and_kept_on_the_binding() {
        let permit =
            permit_with_r2("[\"bucket-1\", { bucket = \"eu-data\", jurisdiction = \"eu\" }]");
        let entry = permit.find("site").unwrap();
        let flat = json!({"r2_buckets": [
            {"binding": "DATA", "bucket_name": "eu-data", "jurisdiction": "eu"}
        ]});
        let out = permitted_bindings(&flat, entry).unwrap();
        assert_eq!(
            out,
            vec![Binding::R2Bucket {
                name: "DATA".into(),
                bucket_name: "eu-data".into(),
                jurisdiction: Some("eu".into()),
            }]
        );
    }

    #[test]
    fn r2_without_a_jurisdiction_stays_permitted_as_before() {
        let permit =
            permit_with_r2("[\"bucket-1\", { bucket = \"eu-data\", jurisdiction = \"eu\" }]");
        let entry = permit.find("site").unwrap();
        let flat = json!({"r2_buckets": [{"binding": "B", "bucket_name": "bucket-1"}]});
        let out = permitted_bindings(&flat, entry).unwrap();
        assert_eq!(
            out,
            vec![Binding::R2Bucket {
                name: "B".into(),
                bucket_name: "bucket-1".into(),
                jurisdiction: None,
            }]
        );
    }

    #[test]
    fn an_r2_jurisdiction_the_permit_does_not_name_is_refused() {
        let permit =
            permit_with_r2("[\"bucket-1\", { bucket = \"eu-data\", jurisdiction = \"eu\" }]");
        let entry = permit.find("site").unwrap();
        for (bucket, jurisdiction, expect) in [
            // a bucket listed plainly, bound in the EU
            ("bucket-1", Some("eu"), "jurisdiction \"eu\""),
            // a bucket listed for the EU, bound without a jurisdiction
            ("eu-data", None, "no jurisdiction"),
            // a bucket listed for the EU, bound in another jurisdiction
            ("eu-data", Some("fedramp"), "jurisdiction \"fedramp\""),
            // a bucket the permit does not list at all
            ("other", Some("eu"), "not permitted"),
        ] {
            let mut item = json!({"binding": "B", "bucket_name": bucket});
            if let Some(value) = jurisdiction {
                item["jurisdiction"] = json!(value);
            }
            let err = permitted_bindings(&json!({"r2_buckets": [item]}), entry)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("not permitted") && err.contains(expect),
                "{bucket} {jurisdiction:?}: {err}"
            );
        }
    }

    #[test]
    fn an_unknown_r2_jurisdiction_is_refused_in_the_release_and_in_the_permit() {
        let permit = permit_with_r2("[\"bucket-1\"]");
        let entry = permit.find("site").unwrap();
        let flat = json!({"r2_buckets": [
            {"binding": "B", "bucket_name": "bucket-1", "jurisdiction": "mars"}
        ]});
        let err = permitted_bindings(&flat, entry).unwrap_err().to_string();
        assert!(err.contains("\"fedramp-high\""), "{err}");
        let err = permitted_bindings(&flat, &Bindings::allow_all())
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"fedramp-high\""), "{err}");
        let bad = PERMIT.replace(
            "r2 = [\"bucket-1\"]",
            "r2 = [{ bucket = \"b\", jurisdiction = \"mars\" }]",
        );
        assert!(parse(&bad).is_err());
        let extra = PERMIT.replace(
            "r2 = [\"bucket-1\"]",
            "r2 = [{ bucket = \"b\", jurisdiction = \"eu\", extra = 1 }]",
        );
        assert!(parse(&extra).is_err());
        let empty = PERMIT.replace("r2 = [\"bucket-1\"]", "r2 = [\"\"]");
        assert!(parse(&empty).is_err());
    }

    #[test]
    fn allow_all_checks_the_shape_of_an_r2_jurisdiction_but_allows_every_bucket() {
        let flat = json!({"r2_buckets": [
            {"binding": "B", "bucket_name": "any", "jurisdiction": "eu"}
        ]});
        assert_eq!(
            permitted_bindings(&flat, &Bindings::allow_all())
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn required_statuses_must_name_at_least_one_context() {
        for bad in ["required_statuses = []", "required_statuses = [\"\"]"] {
            let text = PERMIT.replace("required_statuses = [\"ci / release (push)\"]", bad);
            assert!(parse(&text).is_err(), "{bad}");
        }
        let missing = PERMIT.replace("required_statuses = [\"ci / release (push)\"]\n", "");
        let err = parse(&missing).unwrap_err().to_string();
        assert!(err.contains("required_statuses"), "{err}");
        assert_eq!(
            parse(PERMIT).unwrap().required_statuses,
            vec!["ci / release (push)"]
        );
    }

    #[test]
    fn every_documented_r2_jurisdiction_is_accepted_when_the_permit_names_it() {
        for jurisdiction in ["eu", "fedramp", "fedramp-high", "us"] {
            let permit = permit_with_r2(&format!(
                "[{{ bucket = \"data\", jurisdiction = \"{jurisdiction}\" }}]"
            ));
            let entry = permit.find("site").unwrap();
            let flat = json!({"r2_buckets": [
                {"binding": "B", "bucket_name": "data", "jurisdiction": jurisdiction}
            ]});
            let out = permitted_bindings(&flat, entry).unwrap();
            assert_eq!(
                out,
                vec![Binding::R2Bucket {
                    name: "B".into(),
                    bucket_name: "data".into(),
                    jurisdiction: Some(jurisdiction.into()),
                }]
            );
            // The permit has to name the exact one: another documented value is refused.
            let other = if jurisdiction == "us" { "eu" } else { "us" };
            let flat = json!({"r2_buckets": [
                {"binding": "B", "bucket_name": "data", "jurisdiction": other}
            ]});
            assert!(permitted_bindings(&flat, entry).is_err());
        }
    }

    #[test]
    fn the_source_of_a_target_is_the_package_registry_unless_the_permit_says_release() {
        assert_eq!(
            parse(PERMIT).unwrap().find("site").unwrap().source,
            ReleaseOrigin::Package
        );
        for (text, expected) in [
            ("package", ReleaseOrigin::Package),
            ("release", ReleaseOrigin::Release),
        ] {
            let permit = parse(&PERMIT.replacen(
                "worker = \"site\"\n",
                &format!("worker = \"site\"\nsource = \"{text}\"\n"),
                1,
            ))
            .unwrap();
            assert_eq!(permit.find("site").unwrap().source, expected);
        }
        let bad = PERMIT.replacen(
            "worker = \"site\"\n",
            "worker = \"site\"\nsource = \"ftp\"\n",
            1,
        );
        assert!(parse(&bad).is_err());
    }

    #[test]
    fn the_sums_of_a_target_are_external_unless_the_permit_says_release() {
        assert_eq!(
            parse(PERMIT).unwrap().find("site").unwrap().sums,
            SumsOrigin::External
        );
        for (text, expected) in [
            ("external", SumsOrigin::External),
            ("release", SumsOrigin::Release),
        ] {
            let permit = parse(&PERMIT.replacen(
                "worker = \"site\"\n",
                &format!("worker = \"site\"\nsums = \"{text}\"\n"),
                1,
            ))
            .unwrap();
            assert_eq!(permit.find("site").unwrap().sums, expected);
        }
        let bad = PERMIT.replacen(
            "worker = \"site\"\n",
            "worker = \"site\"\nsums = \"none\"\n",
            1,
        );
        assert!(parse(&bad).is_err());
    }

    #[test]
    fn release_authors_are_optional_account_names() {
        assert!(parse(PERMIT)
            .unwrap()
            .find("site")
            .unwrap()
            .release_authors
            .is_empty());
        let with = PERMIT.replacen(
            "worker = \"site\"\n",
            "worker = \"site\"\nrelease_authors = [\"forgejo-actions\", \"yves\"]\n",
            1,
        );
        assert_eq!(
            parse(&with).unwrap().find("site").unwrap().release_authors,
            vec!["forgejo-actions", "yves"]
        );
        for bad in ["\"\"", "\"two words\""] {
            let text = PERMIT.replacen(
                "worker = \"site\"\n",
                &format!("worker = \"site\"\nrelease_authors = [{bad}]\n"),
                1,
            );
            assert!(parse(&text).is_err(), "{bad}");
        }
    }
}
