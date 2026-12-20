//! Direct upload of a Worker version through Cloudflare's HTTP API, without running wrangler.
//!
//! The protocol mirrors wrangler 4.175.0 (the bundled `wrangler-4.175.0-cli.js` reference):
//!
//! * asset hashing: `createFileHasher`/`hashFile` lines 62378-62384;
//! * the assets manifest, upload session, bucket uploads and completion JWT: `syncAssets` lines
//!   62509-62829 (session line 62514-62520, no-bucket completion line 62527-62541, bucket mapping
//!   62545-62558, bucket FormData and session JWT lines 62712-62722, completion JWT lines 62768 and
//!   62784-62787, manifest keys lines 16939-16942, asset MIME lookup lines 16943-16947, size limit
//!   lines 15276-15278 and 62821);
//! * metadata, bindings, module parts, keep_bindings, annotations and source maps:
//!   `createWorkerUploadForm` lines 63070-63624 and 63631-63639;
//! * the version upload call: `uploadWorkerVersion` lines 71728-71861 (`/versions`,
//!   `bindings_inherit=strict`, `keepVars`/`keepSecrets` lines 71794-71795).
//!
//! HTTP goes through [`cidf::http::Http`]. Tests use a recording fake, never the network.

use crate::secret::Secret;
use crate::{Error, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use cidf::http::{Http, Method, Request, Response};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const BASE: &str = "https://api.cloudflare.com/client/v4";

/// wrangler lines 15276-15278 and 62821: maximum size of one static asset file.
const MAX_ASSET_SIZE: u64 = 26_214_400;

/// The size limit of one Worker: 64 MiB, uncompressed, on the Free and the Paid plan.
///
/// Source: Cloudflare's "Workers limits" page, https://developers.cloudflare.com/workers/platform/limits/ (read
/// 2026-12-18): "Worker size (uncompressed): 64 MiB", and "There is no compressed size limit. Only the
/// uncompressed bundle size counts. The gzip value is shown for reference but is not a limit." The page says
/// nothing about source maps, so cidd counts every file under `worker/`, `.map` files included (the conservative
/// reading). An earlier version of cidd assumed a 10 MiB compressed limit; the page no longer says that.
pub const MAX_WORKER_SIZE: u64 = 64 * 1024 * 1024;

/// For `wrangler versions upload`, `keepSecrets` is always true (line 71795) and `keepVars` defaults
/// to false (line 106576 with the `--keep-vars` default at lines 123099-123103). Lines 63576-63588
/// turn those into `keep_bindings`, with `keepBindings` undefined for this command:
/// `["secret_text", "secret_key"]`. Only an assets-only release takes the early return at lines
/// 63081-63091, which has no `keep_bindings` field at all.
const KEEP_BINDINGS: [&str; 2] = ["secret_text", "secret_key"];

/// Everything one direct version upload needs.
pub struct VersionUpload<'a> {
    pub account: &'a str,
    pub script: &'a str,
    pub dir: &'a Path,
    pub main_module: Option<&'a str>,
    pub compatibility_date: &'a str,
    pub compatibility_flags: &'a [String],
    pub bindings: &'a [Binding],
    pub assets_config: Option<Value>,
    pub tag: &'a str,
    pub message: &'a str,
}

/// One binding to send in the version metadata, already filtered by the caller.
#[derive(Debug, Clone, PartialEq)]
pub enum Binding {
    PlainText {
        name: String,
        text: String,
    },
    Json {
        name: String,
        json: Value,
    },
    D1 {
        name: String,
        id: String,
    },
    KvNamespace {
        name: String,
        namespace_id: String,
    },
    R2Bucket {
        name: String,
        bucket_name: String,
        /// `eu`, `fedramp`, `fedramp-high` or `us`; `None` for the default jurisdiction.
        jurisdiction: Option<String>,
    },
    Service {
        name: String,
        service: String,
        environment: Option<String>,
    },
    Assets {
        name: String,
    },
    VersionMetadata {
        name: String,
    },
    Ai {
        name: String,
    },
    AnalyticsEngine {
        name: String,
        dataset: String,
    },
    Queue {
        name: String,
        queue_name: String,
    },
    DurableObjectNamespace {
        name: String,
        class_name: String,
        script_name: Option<String>,
    },
}

impl Binding {
    /// The name the Worker's code sees the binding under.
    pub fn name(&self) -> &str {
        match self {
            Binding::PlainText { name, .. }
            | Binding::Json { name, .. }
            | Binding::D1 { name, .. }
            | Binding::KvNamespace { name, .. }
            | Binding::R2Bucket { name, .. }
            | Binding::Service { name, .. }
            | Binding::Assets { name }
            | Binding::VersionMetadata { name }
            | Binding::Ai { name }
            | Binding::AnalyticsEngine { name, .. }
            | Binding::Queue { name, .. }
            | Binding::DurableObjectNamespace { name, .. } => name,
        }
    }
}

/// Upload one version of the Worker and return Cloudflare's version id.
pub fn upload_version(http: &dyn Http, token: &Secret, req: &VersionUpload) -> Result<String> {
    let worker_dir = req.dir.join("worker");
    let modules = collect_modules(&worker_dir)?;
    if let Some(main) = req.main_module {
        if !modules.iter().any(|module| module.name == main) {
            return Err(Error::Input(format!(
                "main_module {main:?} is not a regular file in {}",
                worker_dir.display()
            )));
        }
    }

    let assets_dir = req.dir.join("assets");
    let manifest = if assets_dir.is_dir() {
        Some(build_asset_manifest(&assets_dir)?)
    } else {
        None
    };
    if req.main_module.is_none() && manifest.is_none() {
        return Err(Error::Input(format!(
            "release {} has neither a main_module nor an assets directory",
            req.dir.display()
        )));
    }

    let assets_jwt = match &manifest {
        Some(manifest) => Some(sync_assets(http, token, req, manifest)?),
        None => None,
    };
    let routing = manifest
        .as_ref()
        .map(|m| m.routing.clone())
        .unwrap_or_default();
    let metadata = build_metadata(req, assets_jwt.as_deref(), &routing);
    let metadata_text = serde_json::to_string(&metadata)?;
    post_version(http, token, req, &metadata_text, &modules)
}

struct ModuleFile {
    name: String,
    path: PathBuf,
    content_type: &'static str,
}

struct AssetEntry {
    key: String,
    path: PathBuf,
    hash: String,
    size: u64,
}

struct AssetManifest {
    entries: Vec<AssetEntry>,
    /// The root `_headers` and `_redirects` files: (name, text).
    routing: Vec<(String, String)>,
}

fn collect_modules(worker_dir: &Path) -> Result<Vec<ModuleFile>> {
    if !worker_dir.is_dir() {
        return Ok(Vec::new());
    }
    let files = walk_regular_files(worker_dir)?;
    let mut modules = Vec::with_capacity(files.len());
    let mut total = 0u64;
    for relative in files {
        let name = path_to_slash(&relative)?;
        let path = worker_dir.join(&relative);
        let size = fs::symlink_metadata(&path)?.len();
        if size > MAX_WORKER_SIZE {
            return Err(Error::Input(format!(
                "module {name} is {size} bytes, over the {MAX_WORKER_SIZE} byte limit"
            )));
        }
        total = total.saturating_add(size);
        if total > MAX_WORKER_SIZE {
            return Err(Error::Input(format!(
                "the modules under worker/ are more than the {MAX_WORKER_SIZE} byte Worker size limit (source maps included)"
            )));
        }
        let content_type = module_content_type(&path);
        modules.push(ModuleFile {
            name,
            path,
            content_type,
        });
    }
    modules.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(modules)
}

/// Content types from wrangler's `moduleTypeMimeType` (lines 63631-63639). Source maps are sent with
/// `application/source-map` by `createWorkerUploadForm` (line 63623). Unknown extensions fall back to
/// `application/octet-stream`, as the build-output conversion does (lines 72928 and 72932).
fn module_content_type(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match extension.as_str() {
        "js" | "mjs" => "application/javascript+module",
        "cjs" => "application/javascript",
        "wasm" => "application/wasm",
        "txt" => "text/plain",
        "bin" => "application/octet-stream",
        "py" => "text/x-python",
        "map" => "application/source-map",
        _ => "application/octet-stream",
    }
}

fn walk_regular_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    walk_dir(root, Path::new(""), &mut files)?;
    files.sort();
    Ok(files)
}

fn walk_dir(root: &Path, relative: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    let directory = if relative.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(relative)
    };
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let relative_path = relative.join(entry.file_name());
        let metadata = fs::symlink_metadata(entry.path())?;
        let kind = metadata.file_type();
        if kind.is_dir() {
            walk_dir(root, &relative_path, files)?;
        } else if kind.is_file() {
            files.push(relative_path);
        }
    }
    Ok(())
}

fn path_to_slash(path: &Path) -> Result<String> {
    let mut parts = Vec::new();
    for component in path.components() {
        let text = component
            .as_os_str()
            .to_str()
            .ok_or_else(|| Error::Input(format!("path is not valid UTF-8: {}", path.display())))?;
        parts.push(text);
    }
    Ok(parts.join("/"))
}

fn build_asset_manifest(dir: &Path) -> Result<AssetManifest> {
    let files = walk_regular_files(dir)?;
    let mut entries = Vec::with_capacity(files.len());
    let mut routing = Vec::new();
    for relative in files {
        // wrangler 4.175.0 cli.js 16903-16907 and 16965-16966: the root _headers and _redirects are not assets,
        // their text goes into metadata.assets.config.
        if let Some(name @ ("_headers" | "_redirects")) = relative.to_str() {
            let text = fs::read_to_string(dir.join(&relative)).map_err(|e| {
                Error::Input(format!("asset routing file {name} is not UTF-8 text: {e}"))
            })?;
            routing.push((name.to_owned(), text));
            continue;
        }
        for component in relative.components() {
            let name = component.as_os_str().to_str().ok_or_else(|| {
                Error::Input(format!(
                    "asset path is not valid UTF-8: {}",
                    relative.display()
                ))
            })?;
            if name.starts_with('.') && !crate::release::allowed_dot_component(name, true) {
                return Err(Error::Input(format!(
                    "refusing asset with a dot-prefixed path component: {}",
                    relative.display()
                )));
            }
        }
        let path = dir.join(&relative);
        let size = fs::symlink_metadata(&path)?.len();
        if size > MAX_ASSET_SIZE {
            return Err(Error::Input(format!(
                "asset {} is {size} bytes, over the {MAX_ASSET_SIZE} byte limit",
                relative.display()
            )));
        }
        let contents = fs::read(&path)?;
        let hash = asset_hash(&contents, &path);
        // wrangler normalizeFilePath lines 16939-16942: leading slash and forward slashes.
        let key = format!("/{}", path_to_slash(&relative)?);
        entries.push(AssetEntry {
            key,
            path,
            hash,
            size,
        });
    }
    entries.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(AssetManifest { entries, routing })
}

/// wrangler `hashFile` lines 62378-62384: BLAKE3 over the base64 of the file contents followed by
/// the file extension without its dot, hex encoded, first 32 characters.
fn asset_hash(contents: &[u8], path: &Path) -> String {
    let encoded = STANDARD.encode(contents);
    let extension = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
    let mut hasher = blake3::Hasher::new();
    hasher.update(encoded.as_bytes());
    hasher.update(extension.as_bytes());
    let hex = hasher.finalize().to_hex().to_string();
    hex[..32].to_owned()
}

fn manifest_json(manifest: &AssetManifest) -> Value {
    let mut object = Map::new();
    for entry in &manifest.entries {
        object.insert(
            entry.key.clone(),
            json!({"hash": entry.hash, "size": entry.size}),
        );
    }
    Value::Object(object)
}

fn sync_assets(
    http: &dyn Http,
    token: &Secret,
    req: &VersionUpload,
    manifest: &AssetManifest,
) -> Result<String> {
    let session_url = format!(
        "{BASE}/accounts/{}/workers/scripts/{}/assets-upload-session",
        encode_segment(req.account),
        encode_segment(req.script)
    );
    // wrangler lines 62514-62520: POST the manifest with the API token.
    let body = json!({"manifest": manifest_json(manifest)});
    let request = Request::new(Method::Post, session_url)
        .header("Authorization", bearer(token))
        .header("Accept", "application/json")
        .json(&body);
    let answer = send(http, token, &request)?;
    let result = parse_result(&answer, token)?;

    // wrangler lines 62525-62526: result has `jwt` and `buckets`.
    let session_jwt = result
        .get("jwt")
        .and_then(Value::as_str)
        .filter(|jwt| !jwt.is_empty())
        .ok_or_else(|| Error::CloudflareStatus {
            status: answer.status,
            body: "assets upload session response has no result.jwt".into(),
        })?
        .to_owned();
    let buckets_value = result
        .get("buckets")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::CloudflareStatus {
            status: answer.status,
            body: "assets upload session response has no result.buckets list".into(),
        })?;
    let mut buckets = Vec::with_capacity(buckets_value.len());
    for bucket in buckets_value {
        let hashes = bucket.as_array().ok_or_else(|| Error::CloudflareStatus {
            status: answer.status,
            body: "assets upload session bucket is not a list".into(),
        })?;
        let mut parsed = Vec::with_capacity(hashes.len());
        for hash in hashes {
            let hash = hash.as_str().ok_or_else(|| Error::CloudflareStatus {
                status: answer.status,
                body: "assets upload session bucket hash is not a string".into(),
            })?;
            parsed.push(hash.to_owned());
        }
        buckets.push(parsed);
    }
    let total: usize = buckets.iter().map(Vec::len).sum();

    // wrangler lines 62527-62541: with no buckets to upload, the session jwt is the completion jwt.
    if total == 0 {
        return Ok(session_jwt);
    }

    // wrangler lines 62545-62558: map hashes back to manifest paths, first path wins for duplicates.
    let mut lookup: HashMap<&str, &AssetEntry> = HashMap::new();
    for entry in &manifest.entries {
        lookup.entry(entry.hash.as_str()).or_insert(entry);
    }

    let mut completion_jwt: Option<String> = None;
    for bucket in &buckets {
        let mut form = Multipart::new(next_boundary());
        for hash in bucket {
            let entry = lookup.get(hash.as_str()).ok_or_else(|| {
                Error::Input(format!(
                    "assets upload session requested unknown hash {hash}"
                ))
            })?;
            let contents = fs::read(&entry.path)?;
            let encoded = STANDARD.encode(contents);
            let content_type = asset_content_type(&entry.path).unwrap_or("application/null");
            // wrangler lines 62712-62717: FormData field filename and type, content is base64 text.
            form.file(hash, hash, content_type, encoded.as_bytes());
        }
        let boundary = form.boundary().to_owned();
        let body = form.into_body();
        // wrangler lines 62718-62722: upload with the session JWT, never the API token.
        let upload_url = format!(
            "{BASE}/accounts/{}/workers/assets/upload?base64=true",
            encode_segment(req.account)
        );
        let mut request = Request::new(Method::Post, upload_url)
            .header("Authorization", format!("Bearer {session_jwt}"))
            .header("Accept", "application/json")
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            );
        request.body = Some(body);
        let answer = send(http, token, &request)?;
        let result = parse_result(&answer, token)?;
        // wrangler lines 62768 and 62784-62787: take the completion jwt from a bucket response.
        if let Some(jwt) = result
            .get("jwt")
            .and_then(Value::as_str)
            .filter(|jwt| !jwt.is_empty())
        {
            completion_jwt = Some(jwt.to_owned());
        }
    }
    completion_jwt.ok_or_else(|| Error::CloudflareStatus {
        status: 200,
        body: "asset upload completed without a completion jwt".into(),
    })
}

fn build_metadata(
    req: &VersionUpload,
    assets_jwt: Option<&str>,
    routing: &[(String, String)],
) -> Value {
    let annotations = json!({
        "workers/message": req.message,
        "workers/tag": req.tag,
    });
    let assets_config = || {
        let mut config = req.assets_config.clone().unwrap_or_else(|| json!({}));
        if let Some(object) = config.as_object_mut() {
            for (name, text) in routing {
                object.insert(name.clone(), Value::String(text.clone()));
            }
        }
        config
    };

    if req.main_module.is_none() {
        // wrangler lines 63081-63091: assets-only releases take this early branch: assets,
        // annotations, compatibility_date and compatibility_flags only. No main_module, bindings or
        // keep_bindings.
        let mut metadata = Map::new();
        if let Some(jwt) = assets_jwt {
            metadata.insert(
                "assets".into(),
                json!({"jwt": jwt, "config": assets_config()}),
            );
        }
        metadata.insert("annotations".into(), annotations);
        if !req.compatibility_date.is_empty() {
            metadata.insert("compatibility_date".into(), json!(req.compatibility_date));
        }
        metadata.insert("compatibility_flags".into(), json!(req.compatibility_flags));
        return Value::Object(metadata);
    }

    // wrangler lines 63589-63618: module Worker metadata.
    let mut metadata = Map::new();
    metadata.insert(
        "main_module".into(),
        json!(req.main_module.unwrap_or_default()),
    );
    let bindings: Vec<Value> = req.bindings.iter().map(binding_json).collect();
    metadata.insert("bindings".into(), Value::Array(bindings));
    if !req.compatibility_date.is_empty() {
        metadata.insert("compatibility_date".into(), json!(req.compatibility_date));
    }
    metadata.insert("compatibility_flags".into(), json!(req.compatibility_flags));
    metadata.insert("keep_bindings".into(), json!(KEEP_BINDINGS));
    metadata.insert("annotations".into(), annotations);
    if let Some(jwt) = assets_jwt {
        metadata.insert(
            "assets".into(),
            json!({"jwt": jwt, "config": assets_config()}),
        );
    }
    Value::Object(metadata)
}

/// Convert one caller-supplied binding to wrangler's metadata JSON. Field names and types follow
/// `createWorkerUploadForm` lines 63140-63538; optional fields absent from [`Binding`] are omitted
/// because `JSON.stringify` drops undefined values.
fn binding_json(binding: &Binding) -> Value {
    match binding {
        Binding::PlainText { name, text } => {
            json!({"name": name, "type": "plain_text", "text": text})
        }
        Binding::Json { name, json: value } => {
            json!({"name": name, "type": "json", "json": value})
        }
        Binding::D1 { name, id } => {
            json!({"name": name, "type": "d1", "database_id": id})
        }
        Binding::KvNamespace { name, namespace_id } => {
            json!({"name": name, "type": "kv_namespace", "namespace_id": namespace_id})
        }
        Binding::R2Bucket {
            name,
            bucket_name,
            jurisdiction,
        } => {
            let mut binding =
                json!({"name": name, "type": "r2_bucket", "bucket_name": bucket_name});
            if let (Some(jurisdiction), Some(object)) = (jurisdiction, binding.as_object_mut()) {
                object.insert("jurisdiction".into(), json!(jurisdiction));
            }
            binding
        }
        Binding::Service {
            name,
            service,
            environment,
        } => {
            let mut value = json!({"name": name, "type": "service", "service": service});
            if let Some(environment) = environment.as_deref().filter(|value| !value.is_empty()) {
                value["environment"] = json!(environment);
            }
            value
        }
        Binding::Assets { name } => json!({"name": name, "type": "assets"}),
        Binding::VersionMetadata { name } => json!({"name": name, "type": "version_metadata"}),
        Binding::Ai { name } => json!({"name": name, "type": "ai"}),
        Binding::AnalyticsEngine { name, dataset } => {
            json!({"name": name, "type": "analytics_engine", "dataset": dataset})
        }
        Binding::Queue { name, queue_name } => {
            json!({"name": name, "type": "queue", "queue_name": queue_name})
        }
        Binding::DurableObjectNamespace {
            name,
            class_name,
            script_name,
        } => {
            let mut value =
                json!({"name": name, "type": "durable_object_namespace", "class_name": class_name});
            if let Some(script_name) = script_name.as_deref().filter(|value| !value.is_empty()) {
                value["script_name"] = json!(script_name);
            }
            value
        }
    }
}

fn post_version(
    http: &dyn Http,
    token: &Secret,
    req: &VersionUpload,
    metadata_text: &str,
    modules: &[ModuleFile],
) -> Result<String> {
    let mut form = Multipart::new(next_boundary());
    // wrangler line 63620: formData.set("metadata", JSON.stringify(metadata)).
    form.field("metadata", metadata_text.as_bytes());

    // wrangler line 63622: main module first, then the other modules; line 63623: source maps.
    // An assets-only release takes the early return at lines 63081-63091 and sends no module parts.
    if req.main_module.is_some() {
        let mut ordered: Vec<&ModuleFile> = modules.iter().collect();
        ordered.sort_by(|a, b| {
            let rank = |module: &ModuleFile| {
                if Some(module.name.as_str()) == req.main_module {
                    0u8
                } else if module.content_type == "application/source-map" {
                    2u8
                } else {
                    1u8
                }
            };
            rank(a).cmp(&rank(b)).then_with(|| a.name.cmp(&b.name))
        });
        for module in ordered {
            let contents = fs::read(&module.path)?;
            form.file(&module.name, &module.name, module.content_type, &contents);
        }
    }

    let boundary = form.boundary().to_owned();
    let body = form.into_body();
    // wrangler lines 71741, 71844-71851: POST /accounts/{account}/workers/scripts/{script}/versions
    // with ?bindings_inherit=strict.
    let url = format!(
        "{BASE}/accounts/{}/workers/scripts/{}/versions?bindings_inherit=strict",
        encode_segment(req.account),
        encode_segment(req.script)
    );
    let mut request = Request::new(Method::Post, url)
        .header("Authorization", bearer(token))
        .header("Accept", "application/json")
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        );
    request.body = Some(body);
    let answer = send(http, token, &request)?;
    let result = parse_result(&answer, token)?;
    // wrangler lines 71861-71862: versionId = result.id.
    let id = result
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| Error::CloudflareStatus {
            status: answer.status,
            body: "version upload response has no result.id".into(),
        })?;
    Ok(id.to_owned())
}

fn encode_segment(value: &str) -> String {
    cidf::url::encode_path(value)
}

fn bearer(token: &Secret) -> String {
    format!("Bearer {}", token.expose())
}

fn send(http: &dyn Http, token: &Secret, request: &Request) -> Result<Response> {
    http.send(request)
        .map_err(|e| Error::Http(token.redact(&format!("request failed: {e}"))))
}

/// Parse Cloudflare's `{success, result, errors}` envelope. API errors keep only code and message
/// (with the token redacted if the server echoed it), never a request body.
fn parse_result(answer: &Response, token: &Secret) -> Result<Value> {
    let value: Value =
        serde_json::from_slice(&answer.body).map_err(|e| Error::CloudflareStatus {
            status: answer.status,
            body: token.redact(&format!("not JSON ({e}): {}", answer.excerpt())),
        })?;
    if value.get("success").and_then(Value::as_bool) == Some(true) {
        return Ok(value.get("result").cloned().unwrap_or(Value::Null));
    }
    if let Some(errors) = value.get("errors").and_then(Value::as_array) {
        if let Some(first) = errors.first() {
            let code = first.get("code").and_then(Value::as_i64).unwrap_or(0);
            let message = first
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("no message");
            return Err(Error::Cloudflare {
                code,
                message: token.redact(message),
            });
        }
    }
    Err(Error::CloudflareStatus {
        status: answer.status,
        body: token.redact(&answer.excerpt()),
    })
}

/// MIME lookup for asset bucket uploads, matching the `mime` package used by wrangler
/// (lines 16943-16947: `getType`, and a `; charset=utf-8` suffix on text types without a charset).
/// Only the common web extensions are listed; anything else uses wrangler's `application/null`
/// fallback (line 62716).
fn asset_content_type(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    let mime = match extension.as_str() {
        "html" | "htm" | "shtml" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "json5" => "application/json5",
        "webmanifest" => "application/manifest+json",
        "xml" => "text/xml; charset=utf-8",
        "txt" | "text" | "conf" | "def" | "list" | "log" | "in" | "ini" => {
            "text/plain; charset=utf-8"
        }
        "csv" => "text/csv; charset=utf-8",
        "md" | "markdown" => "text/markdown; charset=utf-8",
        "yaml" | "yml" => "text/yaml; charset=utf-8",
        "toml" => "application/toml",
        "svg" | "svgz" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" | "jpe" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" | "dib" => "image/bmp",
        "ico" => "image/vnd.microsoft.icon",
        "tif" | "tiff" => "image/tiff",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "bin" | "exe" | "dll" | "so" | "dmg" | "iso" | "img" | "deb" | "pkg" => {
            "application/octet-stream"
        }
        _ => return None,
    };
    Some(mime)
}

static BOUNDARY_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn next_boundary() -> String {
    let count = BOUNDARY_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("----cidd-{:x}-{count:x}", std::process::id())
}

/// A tiny multipart/form-data builder that writes the exact bytes undici's `FormData` would put on
/// the wire: text fields without a filename or content type, and file parts with filename and type.
pub(crate) struct Multipart {
    boundary: String,
    body: Vec<u8>,
}

impl Multipart {
    pub(crate) fn new(boundary: impl Into<String>) -> Self {
        Self {
            boundary: boundary.into(),
            body: Vec::new(),
        }
    }

    pub(crate) fn boundary(&self) -> &str {
        &self.boundary
    }

    fn start_part(&mut self) {
        self.body.extend_from_slice(b"--");
        self.body.extend_from_slice(self.boundary.as_bytes());
        self.body.extend_from_slice(b"\r\n");
    }

    pub(crate) fn field(&mut self, name: &str, value: &[u8]) {
        self.start_part();
        self.body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{}\"\r\n\r\n",
                escape_header_parameter(name)
            )
            .as_bytes(),
        );
        self.body.extend_from_slice(value);
        self.body.extend_from_slice(b"\r\n");
    }

    pub(crate) fn file(&mut self, name: &str, filename: &str, content_type: &str, data: &[u8]) {
        self.start_part();
        self.body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
                escape_header_parameter(name),
                escape_header_parameter(filename),
                content_type
            )
            .as_bytes(),
        );
        self.body.extend_from_slice(data);
        self.body.extend_from_slice(b"\r\n");
    }

    pub(crate) fn into_body(mut self) -> Vec<u8> {
        self.body.extend_from_slice(b"--");
        self.body.extend_from_slice(self.boundary.as_bytes());
        self.body.extend_from_slice(b"--\r\n");
        self.body
    }
}

fn escape_header_parameter(value: &str) -> String {
    value
        .replace('\r', "%0D")
        .replace('\n', "%0A")
        .replace('"', "%22")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Mutex};

    type Responder = Box<dyn Fn(&Request) -> (u16, Value) + Send + Sync>;

    struct FakeHttp {
        seen: Mutex<Vec<Request>>,
        calls: AtomicUsize,
        responder: Responder,
    }

    impl FakeHttp {
        fn new<F>(responder: F) -> Arc<Self>
        where
            F: Fn(&Request) -> (u16, Value) + Send + Sync + 'static,
        {
            Arc::new(Self {
                seen: Mutex::new(Vec::new()),
                calls: AtomicUsize::new(0),
                responder: Box::new(responder),
            })
        }

        fn requests(&self) -> Vec<Request> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl Http for FakeHttp {
        fn send(&self, request: &Request) -> cidf::Result<Response> {
            self.seen.lock().unwrap().push(request.clone());
            self.calls.fetch_add(1, Ordering::SeqCst);
            let (status, value) = (self.responder)(request);
            Ok(Response {
                status,
                headers: vec![("content-type".into(), "application/json".into())],
                body: value.to_string().into_bytes(),
                url: request.url.clone(),
            })
        }
    }

    #[derive(Debug)]
    struct FormPart {
        name: String,
        filename: Option<String>,
        content_type: Option<String>,
        data: Vec<u8>,
    }

    fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        if needle.is_empty() {
            return Some(0);
        }
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    fn header_value<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
        request
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn parse_form(request: &Request) -> Vec<FormPart> {
        let content_type = header_value(request, "content-type").expect("content-type header");
        let boundary = content_type
            .strip_prefix("multipart/form-data; boundary=")
            .expect("multipart boundary")
            .to_owned();
        let marker = format!("--{boundary}");
        let marker_bytes = marker.as_bytes();
        let body = request.body.as_deref().expect("request body");
        let mut parts = Vec::new();
        let mut position = 0usize;
        while let Some(found) = find_subslice(&body[position..], marker_bytes) {
            let after_marker = position + found + marker_bytes.len();
            if body[after_marker..].starts_with(b"--") {
                break;
            }
            let start = if body[after_marker..].starts_with(b"\r\n") {
                after_marker + 2
            } else {
                after_marker
            };
            let end = find_subslice(&body[start..], marker_bytes).expect("next boundary");
            let part = &body[start..start + end];
            let part = part.strip_suffix(b"\r\n").unwrap_or(part);
            let separator = find_subslice(part, b"\r\n\r\n").expect("part header separator");
            let headers = String::from_utf8_lossy(&part[..separator]);
            let data = part[separator + 4..].to_vec();
            let mut name = String::new();
            let mut filename = None;
            let mut content_type = None;
            for line in headers.lines() {
                if let Some(rest) = line.strip_prefix("Content-Disposition: form-data; name=\"") {
                    if let Some(end) = rest.find('"') {
                        name = rest[..end].to_owned();
                        let tail = &rest[end + 1..];
                        if let Some(rest) = tail.strip_prefix("; filename=\"") {
                            if let Some(end) = rest.find('"') {
                                filename = Some(rest[..end].to_owned());
                            }
                        }
                    }
                } else if let Some(rest) = line.strip_prefix("Content-Type: ") {
                    content_type = Some(rest.to_owned());
                }
            }
            parts.push(FormPart {
                name,
                filename,
                content_type,
                data,
            });
            position = start + end;
        }
        parts
    }

    fn metadata_of(request: &Request) -> Value {
        let parts = parse_form(request);
        let metadata = parts
            .iter()
            .find(|part| part.name == "metadata")
            .expect("metadata part");
        assert_eq!(metadata.filename, None);
        assert_eq!(metadata.content_type, None);
        serde_json::from_slice(&metadata.data).expect("metadata JSON")
    }

    fn write_file(root: &Path, relative: &str, contents: &[u8]) {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn multipart_builder_writes_fields_and_files() {
        let mut form = Multipart::new("BOUNDARY");
        form.field("metadata", b"{\"ok\":true}");
        form.file(
            "index.js",
            "index.js",
            "application/javascript+module",
            b"export default {};",
        );
        assert_eq!(form.boundary(), "BOUNDARY");
        let body = form.into_body();
        let expected = concat!(
            "--BOUNDARY\r\n",
            "Content-Disposition: form-data; name=\"metadata\"\r\n",
            "\r\n",
            "{\"ok\":true}\r\n",
            "--BOUNDARY\r\n",
            "Content-Disposition: form-data; name=\"index.js\"; filename=\"index.js\"\r\n",
            "Content-Type: application/javascript+module\r\n",
            "\r\n",
            "export default {};\r\n",
            "--BOUNDARY--\r\n",
        );
        assert_eq!(body, expected.as_bytes());
    }

    #[test]
    fn asset_hash_matches_wranglers_algorithm() {
        let work = tempfile::tempdir().unwrap();
        let assets = work.path().join("assets");
        fs::create_dir_all(&assets).unwrap();
        fs::write(assets.join("index.txt"), b"hello\n").unwrap();

        // wrangler hashFile (lines 62378-62384): base64 of the file contents, followed by the
        // extension without its dot ("txt"), hashed with BLAKE3; take hex characters [0..32].
        // base64("hello\n") is "aGVsbG8K" by hand (6 bytes -> 8 base64 characters).
        let base64_contents = "aGVsbG8K";
        assert_eq!(STANDARD.encode(b"hello\n"), base64_contents);
        let mut hasher = blake3::Hasher::new();
        hasher.update(base64_contents.as_bytes());
        hasher.update(b"txt");
        let expected = hasher.finalize().to_hex().to_string()[..32].to_owned();

        let manifest = build_asset_manifest(&assets).unwrap();
        assert_eq!(manifest.entries.len(), 1);
        assert_eq!(manifest.entries[0].key, "/index.txt");
        assert_eq!(manifest.entries[0].size, 6);
        assert_eq!(manifest.entries[0].hash, expected);
        assert_eq!(expected.len(), 32);
    }

    #[test]
    fn uploads_only_requested_assets_with_session_jwt_and_completion_jwt() {
        let work = tempfile::tempdir().unwrap();
        let assets = work.path().join("assets");
        fs::create_dir_all(&assets).unwrap();
        fs::write(assets.join("a.txt"), b"alpha").unwrap();
        fs::write(assets.join("b.txt"), b"bravo").unwrap();
        fs::write(assets.join("c.txt"), b"charlie").unwrap();
        let manifest = build_asset_manifest(&assets).unwrap();
        let hash_of = |key: &str| {
            manifest
                .entries
                .iter()
                .find(|entry| entry.key == key)
                .unwrap()
                .hash
                .clone()
        };
        let hash_a = hash_of("/a.txt");
        let hash_b = hash_of("/b.txt");
        let hash_c = hash_of("/c.txt");

        let session_result = json!({
            "success": true,
            "result": {
                "jwt": "session-jwt-abc",
                "buckets": [[hash_a.clone(), hash_b.clone()]]
            }
        });
        let bucket_result = json!({
            "success": true,
            "result": {"jwt": "completion-jwt-final"}
        });
        let version_result = json!({
            "success": true,
            "result": {"id": "version-123"}
        });
        let http = FakeHttp::new(move |request| {
            if request
                .url
                .ends_with("/accounts/acct123/workers/scripts/site/assets-upload-session")
            {
                (200, session_result.clone())
            } else if request
                .url
                .ends_with("/accounts/acct123/workers/assets/upload?base64=true")
            {
                (200, bucket_result.clone())
            } else if request.url.ends_with(
                "/accounts/acct123/workers/scripts/site/versions?bindings_inherit=strict",
            ) {
                (200, version_result.clone())
            } else {
                panic!("unexpected request {}", request.url);
            }
        });

        let api_token = "api-token-secret-xyz";
        let token = Secret::new(api_token);
        let flags = vec!["nodejs_compat".to_owned()];
        let bindings: Vec<Binding> = Vec::new();
        let config = json!({"html_handling": "auto-trailing-slash"});
        let req = VersionUpload {
            account: "acct123",
            script: "site",
            dir: work.path(),
            main_module: None,
            compatibility_date: "2026-12-01",
            compatibility_flags: &flags,
            bindings: &bindings,
            assets_config: Some(config),
            tag: "tag-1",
            message: "msg-1",
        };
        let id = upload_version(http.as_ref(), &token, &req).unwrap();
        assert_eq!(id, "version-123");

        let requests = http.requests();
        assert_eq!(requests.len(), 3);

        let session = requests
            .iter()
            .find(|request| request.url.ends_with("/assets-upload-session"))
            .unwrap();
        assert_eq!(session.method, Method::Post);
        assert_eq!(
            header_value(session, "authorization"),
            Some(format!("Bearer {api_token}").as_str())
        );
        let session_body: Value = serde_json::from_slice(session.body.as_deref().unwrap()).unwrap();
        let sent_manifest = session_body["manifest"].as_object().unwrap();
        assert_eq!(sent_manifest.len(), 3);
        assert_eq!(sent_manifest["/a.txt"]["hash"], hash_a);
        assert_eq!(sent_manifest["/b.txt"]["hash"], hash_b);
        assert_eq!(sent_manifest["/c.txt"]["hash"], hash_c);
        assert_eq!(sent_manifest["/a.txt"]["size"], 5);

        let bucket = requests
            .iter()
            .find(|request| request.url.contains("/workers/assets/upload"))
            .unwrap();
        assert_eq!(bucket.method, Method::Post);
        assert!(bucket
            .url
            .ends_with("/accounts/acct123/workers/assets/upload?base64=true"));
        // Bucket upload uses the session JWT, not the API token.
        assert_eq!(
            header_value(bucket, "authorization"),
            Some("Bearer session-jwt-abc")
        );
        assert_ne!(
            header_value(bucket, "authorization"),
            Some(format!("Bearer {api_token}").as_str())
        );
        let parts = parse_form(bucket);
        assert_eq!(parts.len(), 2, "exactly two of the three assets uploaded");
        let mut names: Vec<&str> = parts.iter().map(|part| part.name.as_str()).collect();
        names.sort_unstable();
        let mut expected_names = vec![hash_a.as_str(), hash_b.as_str()];
        expected_names.sort_unstable();
        assert_eq!(names, expected_names);
        assert!(!names.contains(&hash_c.as_str()));
        for part in &parts {
            assert_eq!(part.filename.as_deref(), Some(part.name.as_str()));
            assert_eq!(
                part.content_type.as_deref(),
                Some("text/plain; charset=utf-8")
            );
            let expected_data = if part.name == hash_a {
                STANDARD.encode(b"alpha")
            } else {
                STANDARD.encode(b"bravo")
            };
            assert_eq!(part.data, expected_data.as_bytes());
        }

        let version = requests
            .iter()
            .find(|request| request.url.contains("/versions?bindings_inherit=strict"))
            .unwrap();
        assert_eq!(version.method, Method::Post);
        assert!(version
            .url
            .ends_with("/accounts/acct123/workers/scripts/site/versions?bindings_inherit=strict"));
        assert_eq!(
            header_value(version, "authorization"),
            Some(format!("Bearer {api_token}").as_str())
        );
        let metadata = metadata_of(version);
        assert_eq!(metadata["assets"]["jwt"], "completion-jwt-final");

        // The API token appears only in Authorization headers of API calls, never in the bucket
        // upload, URLs, other headers, request bodies or errors.
        for request in &requests {
            assert!(!request.url.contains(api_token));
            for (name, value) in &request.headers {
                if name.eq_ignore_ascii_case("authorization") {
                    if request.url.contains("/workers/assets/upload") {
                        assert_eq!(value, "Bearer session-jwt-abc");
                        assert!(!value.contains(api_token));
                    } else {
                        assert_eq!(value, &format!("Bearer {api_token}"));
                    }
                } else {
                    assert!(!value.contains(api_token), "token leaked in header {name}");
                }
            }
            if let Some(body) = &request.body {
                assert!(
                    !String::from_utf8_lossy(body).contains(api_token),
                    "token leaked in request body"
                );
            }
        }
    }

    #[test]
    fn assets_only_metadata_uses_session_jwt_when_no_buckets_are_asked_for() {
        let work = tempfile::tempdir().unwrap();
        write_file(work.path(), "assets/index.html", b"<h1>hi</h1>");
        let session_result = json!({
            "success": true,
            "result": {"jwt": "session-jwt-only", "buckets": []}
        });
        let version_result = json!({
            "success": true,
            "result": {"id": "version-assets"}
        });
        let http = FakeHttp::new(move |request| {
            if request
                .url
                .ends_with("/accounts/acct123/workers/scripts/site/assets-upload-session")
            {
                (200, session_result.clone())
            } else if request.url.ends_with(
                "/accounts/acct123/workers/scripts/site/versions?bindings_inherit=strict",
            ) {
                (200, version_result.clone())
            } else {
                panic!("unexpected request {}", request.url);
            }
        });

        let token = Secret::new("api-token-assets");
        let flags = vec!["nodejs_compat".to_owned()];
        let bindings: Vec<Binding> = Vec::new();
        let config = json!({
            "html_handling": "auto-trailing-slash",
            "not_found_handling": "none",
            "run_worker_first": false
        });
        let req = VersionUpload {
            account: "acct123",
            script: "site",
            dir: work.path(),
            main_module: None,
            compatibility_date: "2026-12-01",
            compatibility_flags: &flags,
            bindings: &bindings,
            assets_config: Some(config.clone()),
            tag: "tag-assets",
            message: "msg-assets",
        };
        let id = upload_version(http.as_ref(), &token, &req).unwrap();
        assert_eq!(id, "version-assets");

        let requests = http.requests();
        assert_eq!(requests.len(), 2, "no bucket upload is made");
        assert!(requests
            .iter()
            .all(|request| !request.url.contains("/workers/assets/upload")));
        let version = requests
            .iter()
            .find(|request| request.url.contains("/versions?bindings_inherit=strict"))
            .unwrap();
        let parts = parse_form(version);
        assert_eq!(parts.len(), 1, "assets-only upload has no module parts");
        assert_eq!(parts[0].name, "metadata");
        let metadata = metadata_of(version);
        assert_eq!(metadata["assets"]["jwt"], "session-jwt-only");
        assert_eq!(metadata["assets"]["config"], config);
        assert!(metadata.get("main_module").is_none());
        assert!(metadata.get("modules").is_none());
        assert!(metadata.get("bindings").is_none());
        assert!(metadata.get("keep_bindings").is_none());
        assert_eq!(
            metadata["annotations"],
            json!({"workers/message": "msg-assets", "workers/tag": "tag-assets"})
        );
        assert_eq!(metadata["compatibility_date"], "2026-12-01");
        assert_eq!(metadata["compatibility_flags"], json!(["nodejs_compat"]));
    }

    #[test]
    fn root_headers_and_redirects_go_into_the_assets_config_not_the_manifest() {
        let work = tempfile::tempdir().unwrap();
        write_file(work.path(), "assets/index.html", b"<h1>hi</h1>");
        write_file(
            work.path(),
            "assets/_headers",
            b"/*\n  X-Frame-Options: DENY\n",
        );
        write_file(work.path(), "assets/_redirects", b"/old /new 301\n");
        write_file(work.path(), "assets/docs/_headers", b"kept as an asset");
        let seen_manifest = std::sync::Arc::new(std::sync::Mutex::new(Value::Null));
        let seen = seen_manifest.clone();
        let http = FakeHttp::new(move |request| {
            if request.url.ends_with("/assets-upload-session") {
                let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
                *seen.lock().unwrap() = body["manifest"].clone();
                (
                    200,
                    json!({"success": true, "result": {"jwt": "j", "buckets": []}}),
                )
            } else {
                (200, json!({"success": true, "result": {"id": "v"}}))
            }
        });
        let bindings: Vec<Binding> = Vec::new();
        let req = VersionUpload {
            account: "acct123",
            script: "site",
            dir: work.path(),
            main_module: None,
            compatibility_date: "2026-12-01",
            compatibility_flags: &[],
            bindings: &bindings,
            assets_config: Some(json!({"html_handling": "auto-trailing-slash"})),
            tag: "t",
            message: "m",
        };
        upload_version(http.as_ref(), &Secret::new("tok"), &req).unwrap();
        let manifest = seen_manifest.lock().unwrap().clone();
        let keys: Vec<&String> = manifest.as_object().unwrap().keys().collect();
        assert_eq!(keys, vec!["/docs/_headers", "/index.html"]);
        let version = http
            .requests()
            .into_iter()
            .find(|r| r.url.contains("/versions"))
            .unwrap();
        let config = &metadata_of(&version)["assets"]["config"];
        assert_eq!(config["html_handling"], "auto-trailing-slash");
        assert_eq!(config["_headers"], "/*\n  X-Frame-Options: DENY\n");
        assert_eq!(config["_redirects"], "/old /new 301\n");
    }

    #[test]
    fn module_worker_metadata_and_module_content_types() {
        let work = tempfile::tempdir().unwrap();
        write_file(work.path(), "worker/index.js", b"export default {};");
        write_file(work.path(), "worker/helper.mjs", b"export const x = 1;");
        write_file(work.path(), "worker/data.txt", b"hello");
        write_file(work.path(), "worker/code.wasm", b"\0asm");
        write_file(work.path(), "worker/bytes.bin", b"\x00\x01\x02");
        write_file(work.path(), "worker/index.js.map", b"{}");

        let version_result = json!({
            "success": true,
            "result": {"id": "version-module"}
        });
        let http = FakeHttp::new(move |request| {
            if request.url.ends_with(
                "/accounts/acct123/workers/scripts/site/versions?bindings_inherit=strict",
            ) {
                (200, version_result.clone())
            } else {
                panic!("unexpected request {}", request.url);
            }
        });

        let token = Secret::new("api-token-module");
        let flags = vec!["nodejs_compat".to_owned()];
        let bindings = vec![
            Binding::D1 {
                name: "DB".into(),
                id: "db-id-123".into(),
            },
            Binding::VersionMetadata {
                name: "VERSION".into(),
            },
        ];
        let req = VersionUpload {
            account: "acct123",
            script: "site",
            dir: work.path(),
            main_module: Some("index.js"),
            compatibility_date: "2026-12-01",
            compatibility_flags: &flags,
            bindings: &bindings,
            assets_config: None,
            tag: "tag-module",
            message: "msg-module",
        };
        let id = upload_version(http.as_ref(), &token, &req).unwrap();
        assert_eq!(id, "version-module");

        let requests = http.requests();
        assert_eq!(requests.len(), 1);
        let version = &requests[0];
        assert_eq!(version.method, Method::Post);
        let metadata = metadata_of(version);
        assert_eq!(metadata["main_module"], "index.js");
        assert_eq!(
            metadata["bindings"],
            json!([
                {"name": "DB", "type": "d1", "database_id": "db-id-123"},
                {"name": "VERSION", "type": "version_metadata"}
            ])
        );
        assert_eq!(
            metadata["keep_bindings"],
            json!(["secret_text", "secret_key"])
        );
        assert_eq!(
            metadata["annotations"],
            json!({"workers/message": "msg-module", "workers/tag": "tag-module"})
        );
        assert_eq!(metadata["compatibility_date"], "2026-12-01");
        assert_eq!(metadata["compatibility_flags"], json!(["nodejs_compat"]));
        assert!(metadata.get("assets").is_none());

        let parts = parse_form(version);
        assert_eq!(parts.len(), 7);
        assert_eq!(parts[0].name, "metadata");
        assert_eq!(parts[1].name, "index.js", "main module comes first");
        assert_eq!(parts.last().unwrap().name, "index.js.map");
        let expected = [
            (
                "index.js",
                "application/javascript+module",
                b"export default {};".as_slice(),
            ),
            (
                "helper.mjs",
                "application/javascript+module",
                b"export const x = 1;".as_slice(),
            ),
            ("data.txt", "text/plain", b"hello".as_slice()),
            ("code.wasm", "application/wasm", b"\0asm".as_slice()),
            (
                "bytes.bin",
                "application/octet-stream",
                b"\x00\x01\x02".as_slice(),
            ),
            ("index.js.map", "application/source-map", b"{}".as_slice()),
        ];
        for (name, content_type, data) in expected {
            let part = parts
                .iter()
                .find(|part| part.name == name)
                .unwrap_or_else(|| panic!("missing module part {name}"));
            assert_eq!(part.filename.as_deref(), Some(name));
            assert_eq!(part.content_type.as_deref(), Some(content_type));
            assert_eq!(part.data, data);
        }
    }

    #[test]
    fn all_binding_variants_convert_to_wrangler_metadata_json() {
        let bindings = vec![
            Binding::PlainText {
                name: "TEXT".into(),
                text: "value".into(),
            },
            Binding::Json {
                name: "JSON".into(),
                json: json!({"a": 1}),
            },
            Binding::D1 {
                name: "DB".into(),
                id: "db-id".into(),
            },
            Binding::KvNamespace {
                name: "KV".into(),
                namespace_id: "ns-id".into(),
            },
            Binding::R2Bucket {
                name: "BUCKET".into(),
                bucket_name: "bucket-name".into(),
                jurisdiction: None,
            },
            Binding::R2Bucket {
                name: "EU_BUCKET".into(),
                bucket_name: "eu-bucket".into(),
                jurisdiction: Some("eu".into()),
            },
            Binding::Service {
                name: "SERVICE".into(),
                service: "other".into(),
                environment: Some("staging".into()),
            },
            Binding::Service {
                name: "SERVICE_NO_ENV".into(),
                service: "other".into(),
                environment: None,
            },
            Binding::Assets {
                name: "ASSETS".into(),
            },
            Binding::VersionMetadata {
                name: "VERSION".into(),
            },
            Binding::Ai { name: "AI".into() },
            Binding::AnalyticsEngine {
                name: "ANALYTICS".into(),
                dataset: "dataset-name".into(),
            },
            Binding::Queue {
                name: "QUEUE".into(),
                queue_name: "queue-name".into(),
            },
            Binding::DurableObjectNamespace {
                name: "DO".into(),
                class_name: "Counter".into(),
                script_name: Some("other-worker".into()),
            },
            Binding::DurableObjectNamespace {
                name: "DO_LOCAL".into(),
                class_name: "Counter".into(),
                script_name: None,
            },
        ];
        let got: Vec<Value> = bindings.iter().map(binding_json).collect();
        assert_eq!(
            got,
            vec![
                json!({"name": "TEXT", "type": "plain_text", "text": "value"}),
                json!({"name": "JSON", "type": "json", "json": {"a": 1}}),
                json!({"name": "DB", "type": "d1", "database_id": "db-id"}),
                json!({"name": "KV", "type": "kv_namespace", "namespace_id": "ns-id"}),
                json!({"name": "BUCKET", "type": "r2_bucket", "bucket_name": "bucket-name"}),
                json!({"name": "EU_BUCKET", "type": "r2_bucket", "bucket_name": "eu-bucket", "jurisdiction": "eu"}),
                json!({"name": "SERVICE", "type": "service", "service": "other", "environment": "staging"}),
                json!({"name": "SERVICE_NO_ENV", "type": "service", "service": "other"}),
                json!({"name": "ASSETS", "type": "assets"}),
                json!({"name": "VERSION", "type": "version_metadata"}),
                json!({"name": "AI", "type": "ai"}),
                json!({"name": "ANALYTICS", "type": "analytics_engine", "dataset": "dataset-name"}),
                json!({"name": "QUEUE", "type": "queue", "queue_name": "queue-name"}),
                json!({"name": "DO", "type": "durable_object_namespace", "class_name": "Counter", "script_name": "other-worker"}),
                json!({"name": "DO_LOCAL", "type": "durable_object_namespace", "class_name": "Counter"}),
            ]
        );
    }

    #[test]
    fn dotfile_under_assets_is_refused_without_requests() {
        for path in [".env", "nested/.hidden"] {
            let work = tempfile::tempdir().unwrap();
            write_file(work.path(), &format!("assets/{path}"), b"secret");
            let http = FakeHttp::new(|_| panic!("no HTTP request expected"));
            let token = Secret::new("api-token-dotfile");
            let flags: Vec<String> = Vec::new();
            let bindings: Vec<Binding> = Vec::new();
            let req = VersionUpload {
                account: "acct123",
                script: "site",
                dir: work.path(),
                main_module: None,
                compatibility_date: "2026-12-01",
                compatibility_flags: &flags,
                bindings: &bindings,
                assets_config: None,
                tag: "tag",
                message: "message",
            };
            let error = upload_version(http.as_ref(), &token, &req)
                .unwrap_err()
                .to_string();
            assert!(error.contains(path), "{error}");
            assert!(error.contains("dot-prefixed"), "{error}");
            assert!(!error.contains("api-token-dotfile"), "{error}");
            assert!(http.requests().is_empty());
        }
    }

    #[test]
    fn oversize_asset_is_refused_without_requests() {
        let work = tempfile::tempdir().unwrap();
        write_file(work.path(), "assets/big.bin", b"");
        let big = work.path().join("assets/big.bin");
        let file = fs::File::create(&big).unwrap();
        file.set_len(MAX_ASSET_SIZE + 1).unwrap();
        drop(file);

        let http = FakeHttp::new(|_| panic!("no HTTP request expected"));
        let token = Secret::new("api-token-oversize");
        let flags: Vec<String> = Vec::new();
        let bindings: Vec<Binding> = Vec::new();
        let req = VersionUpload {
            account: "acct123",
            script: "site",
            dir: work.path(),
            main_module: None,
            compatibility_date: "2026-12-01",
            compatibility_flags: &flags,
            bindings: &bindings,
            assets_config: None,
            tag: "tag",
            message: "message",
        };
        let error = upload_version(http.as_ref(), &token, &req)
            .unwrap_err()
            .to_string();
        assert!(error.contains("big.bin"), "{error}");
        assert!(error.contains("26214400"), "{error}");
        assert!(error.contains("limit"), "{error}");
        assert!(!error.contains("api-token-oversize"), "{error}");
        assert!(http.requests().is_empty());
    }

    #[test]
    fn cloudflare_error_names_code_and_message_without_request_body_or_token() {
        let work = tempfile::tempdir().unwrap();
        write_file(
            work.path(),
            "worker/index.js",
            b"SECRET_REQUEST_BODY_MARKER_42",
        );
        let api_token = "api-token-error-secret";
        let message = format!("invalid credential {api_token}");
        let error_result = json!({
            "success": false,
            "errors": [{"code": 10034, "message": message}]
        });
        let http = FakeHttp::new(move |request| {
            assert!(
                request.url.contains("/versions?bindings_inherit=strict"),
                "unexpected request {}",
                request.url
            );
            (400, error_result.clone())
        });

        let token = Secret::new(api_token);
        let flags: Vec<String> = Vec::new();
        let bindings: Vec<Binding> = Vec::new();
        let req = VersionUpload {
            account: "acct123",
            script: "site",
            dir: work.path(),
            main_module: Some("index.js"),
            compatibility_date: "2026-12-01",
            compatibility_flags: &flags,
            bindings: &bindings,
            assets_config: None,
            tag: "tag",
            message: "message",
        };
        let error = upload_version(http.as_ref(), &token, &req)
            .unwrap_err()
            .to_string();
        assert!(error.contains("10034"), "{error}");
        assert!(error.contains("invalid credential"), "{error}");
        assert_eq!(
            error,
            "cloudflare error 10034: invalid credential [redacted]"
        );
        assert!(!error.contains(api_token), "{error}");
        assert!(!error.contains("SECRET_REQUEST_BODY_MARKER_42"), "{error}");

        let requests = http.requests();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert!(!request.url.contains(api_token));
        for (name, value) in &request.headers {
            if name.eq_ignore_ascii_case("authorization") {
                assert_eq!(value, &format!("Bearer {api_token}"));
            } else {
                assert!(!value.contains(api_token), "token leaked in header {name}");
            }
        }
        assert!(!String::from_utf8_lossy(request.body.as_deref().unwrap()).contains(api_token));
    }

    #[test]
    fn dot_well_known_assets_are_accepted() {
        let work = tempfile::tempdir().unwrap();
        write_file(
            work.path(),
            "assets/.well-known/security.txt",
            b"Contact: x",
        );
        let session = json!({
            "success": true,
            "result": {"jwt": "completion", "buckets": []}
        });
        let version = json!({
            "success": true,
            "result": {"id": "version-well-known"}
        });
        let http = FakeHttp::new(move |request| {
            if request.url.ends_with("/assets-upload-session") {
                let body = String::from_utf8_lossy(request.body.as_deref().unwrap()).into_owned();
                assert!(body.contains("/.well-known/security.txt"), "{body}");
                (200, session.clone())
            } else if request.url.contains("/versions?bindings_inherit=strict") {
                (200, version.clone())
            } else {
                panic!("unexpected request {}", request.url);
            }
        });
        let token = Secret::new("api-token-well-known");
        let flags: Vec<String> = Vec::new();
        let bindings: Vec<Binding> = Vec::new();
        let req = VersionUpload {
            account: "acct123",
            script: "site",
            dir: work.path(),
            main_module: None,
            compatibility_date: "2026-12-01",
            compatibility_flags: &flags,
            bindings: &bindings,
            assets_config: None,
            tag: "tag",
            message: "message",
        };
        upload_version(http.as_ref(), &token, &req).unwrap();
        assert_eq!(http.requests().len(), 2);
    }

    #[test]
    fn oversize_module_is_refused_without_requests() {
        let work = tempfile::tempdir().unwrap();
        write_file(work.path(), "worker/big.js", b"");
        let big = work.path().join("worker/big.js");
        let file = fs::File::create(&big).unwrap();
        file.set_len(MAX_WORKER_SIZE + 1).unwrap();
        drop(file);

        let http = FakeHttp::new(|_| panic!("no HTTP request expected"));
        let token = Secret::new("api-token-module-oversize");
        let flags: Vec<String> = Vec::new();
        let bindings: Vec<Binding> = Vec::new();
        let req = VersionUpload {
            account: "acct123",
            script: "site",
            dir: work.path(),
            main_module: Some("big.js"),
            compatibility_date: "2026-12-01",
            compatibility_flags: &flags,
            bindings: &bindings,
            assets_config: None,
            tag: "tag",
            message: "message",
        };
        let error = upload_version(http.as_ref(), &token, &req)
            .unwrap_err()
            .to_string();
        assert!(error.contains("big.js"), "{error}");
        assert!(error.contains("67108864"), "{error}");
        assert!(error.contains("limit"), "{error}");
        assert!(!error.contains("api-token-module-oversize"), "{error}");
        assert!(http.requests().is_empty());
    }

    #[test]
    fn modules_that_add_up_to_more_than_the_worker_limit_are_refused_without_requests() {
        let work = tempfile::tempdir().unwrap();
        for name in ["worker/a.js", "worker/a.js.map"] {
            write_file(work.path(), name, b"");
            let file = fs::File::create(work.path().join(name)).unwrap();
            file.set_len(MAX_WORKER_SIZE / 2 + 1).unwrap();
        }
        let http = FakeHttp::new(|_| panic!("no HTTP request expected"));
        let token = Secret::new("api-token-total");
        let flags: Vec<String> = Vec::new();
        let bindings: Vec<Binding> = Vec::new();
        let req = VersionUpload {
            account: "acct123",
            script: "site",
            dir: work.path(),
            main_module: Some("a.js"),
            compatibility_date: "2026-12-01",
            compatibility_flags: &flags,
            bindings: &bindings,
            assets_config: None,
            tag: "tag",
            message: "message",
        };
        let error = upload_version(http.as_ref(), &token, &req)
            .unwrap_err()
            .to_string();
        assert!(error.contains("source maps included"), "{error}");
        assert!(http.requests().is_empty());
    }
}
