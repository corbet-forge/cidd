//! Fetch, verify and unpack a published release from the generic package registry.

use crate::{Error, Result};
use cidf::{Api, PackageFile};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Cursor, Read};
use std::path::{Component, Path, PathBuf};

/// Limits checked against `release.json` before anything is unpacked or read into memory.
///
/// Cloudflare's documented limits (https://developers.cloudflare.com/workers/platform/limits/, read 2026-12-18):
/// a Worker is at most 64 MiB uncompressed on the Free and the Paid plan, with no compressed size limit, and a
/// static asset is at most 25 MiB. The page does not say whether source maps count against the Worker size, so
/// every file under `worker/`, `.map` files included, counts (see [`crate::upload::MAX_WORKER_SIZE`]).
/// The bundle is read from a self-described `release.json`, so cidd bounds the declared sizes first: at most
/// 10000 files, 128 MiB in total (the generous second bound), 25 MiB per asset and 64 MiB in total (and per
/// file) under `worker/`.
const MAX_FILE_COUNT: usize = 10_000;
const MAX_TOTAL_DECLARED_SIZE: u64 = 128 * 1024 * 1024;
const MAX_FILE_SIZE: u64 = 25 * 1024 * 1024;
const MAX_MODULES_TOTAL_SIZE: u64 = crate::upload::MAX_WORKER_SIZE;
/// Directory entries may be empty or outnumber the files, so allow this many beyond the file count.
const MAX_EXTRA_DIRECTORIES: usize = 1_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMeta {
    pub path: String,
    pub sha256: String,
    pub size: u64,
}

/// A verified, unpacked release. The temporary directory stays alive while `dir` is held.
pub struct Release {
    pub schema: u32,
    pub kind: String,
    pub program: String,
    pub commit: String,
    pub worker_name: String,
    pub has_main: bool,
    pub wrangler_version: String,
    pub files: Vec<FileMeta>,
    /// The parsed, flattened `wrangler.json` from the bundle.
    pub wrangler: Value,
    /// A note describing the routes `release.json` declares (held by OpenTofu, not deployed here).
    pub routes_declared: Option<String>,
    /// The SHA-256 (lower-case hex) of the `SHA256SUMS` bytes this release was verified against.
    pub sums_digest: String,
    pub dir: tempfile::TempDir,
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Where the three files of a release come from.
pub trait ReleaseSource {
    /// The bytes of one file (`release.json`, `SHA256SUMS` or `bundle.tar.gz`) of the release being delivered.
    fn get(&self, file: &str) -> Result<Vec<u8>>;
}

/// The generic package registry: `owner/program/commit/<file>`.
pub struct PackageSource<'a> {
    pub api: &'a dyn Api,
    pub owner: &'a str,
    pub program: &'a str,
    pub commit: &'a str,
}

impl ReleaseSource for PackageSource<'_> {
    fn get(&self, file: &str) -> Result<Vec<u8>> {
        let package_file = PackageFile::new(self.owner, self.program, self.commit, file)?;
        self.api
            .package_get(&package_file)?
            .ok_or_else(|| Error::Store(format!("missing {file}")))
    }
}

/// The tag of the forge release that carries a delivery of `program` at `commit`:
/// `delivery-<program>-<commit>`. The release's assets are `release.json`, `SHA256SUMS` and `bundle.tar.gz`.
pub fn delivery_release_tag(program: &str, commit: &str) -> String {
    format!("delivery-{program}-{commit}")
}

/// Downloads one asset of a forge release by its address (the forge's own address only, with the forge token).
pub trait Download {
    fn get(&self, url: &str, expected_size: u64) -> Result<Vec<u8>>;
}

/// A forge release of the delivered repository: the job creates it with its own token, so the host never builds
/// product code. Each file is resolved afresh from the release (the asset list is read again before every
/// download) and downloaded; the caller checks every byte against the sums.
pub struct ReleaseAssetSource<'a> {
    pub api: &'a dyn Api,
    pub download: &'a dyn Download,
    pub repo: &'a cidf::RepoId,
    pub tag: String,
}

impl ReleaseSource for ReleaseAssetSource<'_> {
    fn get(&self, file: &str) -> Result<Vec<u8>> {
        let asset = self
            .api
            .release_asset(self.repo, &cidf::Release::Tag(self.tag.clone()), file)?
            .ok_or_else(|| {
                Error::Store(format!(
                    "the release {} of {} has no asset {file}",
                    self.tag, self.repo
                ))
            })?;
        if asset.size > MAX_ASSET_DOWNLOAD {
            return Err(Error::Store(format!(
                "the release asset {file} is {} bytes, over the {MAX_ASSET_DOWNLOAD} byte limit",
                asset.size
            )));
        }
        self.download.get(&asset.download_url, asset.size)
    }
}

/// The largest release asset cidd downloads: the bundle's declared total (see [`MAX_TOTAL_DECLARED_SIZE`]).
pub const MAX_ASSET_DOWNLOAD: u64 = MAX_TOTAL_DECLARED_SIZE;

/// [`Download`] over `cidf`'s `Http`: only the forge's own https address, with the forge token. The client is
/// the one that follows no redirect to another origin with a credential (`cidf` strips credential headers
/// across origins).
pub struct HttpDownload {
    pub http: std::sync::Arc<dyn cidf::http::Http>,
    /// The forge's web address, `https://host[:port]`.
    pub forge_base: String,
    pub token: crate::secret::Secret,
}

impl Download for HttpDownload {
    fn get(&self, url: &str, expected_size: u64) -> Result<Vec<u8>> {
        let on_forge = url
            .strip_prefix(self.forge_base.as_str())
            .is_some_and(|rest| rest.starts_with('/'));
        if !on_forge || !url.starts_with("https://") {
            return Err(Error::Store(
                "a release asset is not on the forge's own https address; it is not downloaded"
                    .into(),
            ));
        }
        let request = cidf::http::Request::new(cidf::http::Method::Get, url)
            .header("Authorization", format!("Bearer {}", self.token.expose()))
            .header("Accept", "application/octet-stream");
        let answer = self.http.send(&request)?;
        if answer.status != 200 {
            return Err(Error::Store(format!(
                "downloading a release asset answered HTTP {}",
                answer.status
            )));
        }
        if answer.body.len() as u64 != expected_size {
            return Err(Error::Store(format!(
                "a release asset is {} bytes, the forge's release lists {expected_size}",
                answer.body.len()
            )));
        }
        Ok(answer.body)
    }
}

/// Fetch `release.json`, `SHA256SUMS` and `bundle.tar.gz` from the generic package registry, verify them and
/// unpack the bundle into a fresh temp dir. `expect_sums`, when given, is the `SHA256SUMS` the release job of the
/// same commit produced; see [`verify_expected_sums`].
pub fn fetch_and_unpack(
    api: &dyn Api,
    owner: &str,
    program: &str,
    commit: &str,
    worker: &str,
    expect_sums: Option<&Path>,
) -> Result<Release> {
    let source = PackageSource {
        api,
        owner,
        program,
        commit,
    };
    fetch_and_unpack_from(&source, program, commit, worker, expect_sums)
}

/// Fetch the three files from `source`, verify them and unpack the bundle. The sums come first and must be the
/// release job's own (`expect_sums`, when given) before anything else is downloaded; `release.json` and the bundle are then
/// held to those sums, so a file replaced at the source after the sums were read fails its hash.
pub fn fetch_and_unpack_from(
    source: &dyn ReleaseSource,
    program: &str,
    commit: &str,
    worker: &str,
    expect_sums: Option<&Path>,
) -> Result<Release> {
    let sums_bytes = source.get("SHA256SUMS")?;
    if let Some(path) = expect_sums {
        verify_expected_sums_file(path, &sums_bytes)?;
    }
    let release_bytes = source.get("release.json")?;
    let bundle_bytes = source.get("bundle.tar.gz")?;
    if let Some(path) = expect_sums {
        verify_expected_sums(path, &release_bytes, &sums_bytes, &bundle_bytes)?;
    }
    // Without `expect_sums` the release's own `SHA256SUMS` is the reference: `verify_and_unpack` holds
    // `release.json` and the bundle to it. Whoever can write the release can then replace all three
    // consistently (see the README, "What the release's source proves").
    verify_and_unpack(
        &release_bytes,
        &sums_bytes,
        &bundle_bytes,
        program,
        commit,
        worker,
    )
}

/// The registry's `SHA256SUMS` must be byte-identical to the file the release job produced.
fn verify_expected_sums_file(path: &Path, sums_bytes: &[u8]) -> Result<()> {
    let expected = fs::read(path).map_err(|e| {
        Error::Release(format!(
            "release bytes differ from the release job's SHA256SUMS: cannot read {}: {e}",
            path.display()
        ))
    })?;
    if sums_bytes != expected.as_slice() {
        return Err(Error::Release(
            "release bytes differ from the release job's SHA256SUMS: the SHA256SUMS of the release is not the one the release job produced"
                .into(),
        ));
    }
    Ok(())
}

/// The registry's copies must be the bytes the release job of the same commit produced: `expected` is that job's
/// own `SHA256SUMS`. The registry's `SHA256SUMS` must be byte-identical to it, and `release.json` and
/// `bundle.tar.gz` must match its lines.
fn verify_expected_sums(
    path: &Path,
    release_bytes: &[u8],
    sums_bytes: &[u8],
    bundle_bytes: &[u8],
) -> Result<()> {
    let expected_bytes = fs::read(path).map_err(|e| {
        Error::Release(format!(
            "release bytes differ from the release job's SHA256SUMS: cannot read {}: {e}",
            path.display()
        ))
    })?;
    let text = String::from_utf8(expected_bytes.clone()).map_err(|_| {
        Error::Release(format!(
            "release bytes differ from the release job's SHA256SUMS: {} is not UTF-8",
            path.display()
        ))
    })?;
    let expected = parse_sums(&text).map_err(|e| {
        Error::Release(format!(
            "release bytes differ from the release job's SHA256SUMS: {}: {e}",
            path.display()
        ))
    })?;
    if sums_bytes != expected_bytes.as_slice() {
        return Err(Error::Release(
            "release bytes differ from the release job's SHA256SUMS: the SHA256SUMS of the release is not the one the release job produced"
                .into(),
        ));
    }
    let actual = [
        ("release.json", sha256_hex(release_bytes)),
        ("bundle.tar.gz", sha256_hex(bundle_bytes)),
    ];
    for (name, hash) in actual {
        match expected.get(name) {
            Some(want) if want == &hash => {}
            Some(want) => {
                return Err(Error::Release(format!(
                    "release bytes differ from the release job's SHA256SUMS: {name} is {hash}, the release job says {want}"
                )))
            }
            None => {
                return Err(Error::Release(format!(
                    "release bytes differ from the release job's SHA256SUMS: {} has no {name} line",
                    path.display()
                )))
            }
        }
    }
    Ok(())
}

/// The verification and unpacking half of [`fetch_and_unpack`], usable directly in tests.
pub fn verify_and_unpack(
    release_bytes: &[u8],
    sums_bytes: &[u8],
    bundle_bytes: &[u8],
    expected_program: &str,
    expected_commit: &str,
    expected_worker: &str,
) -> Result<Release> {
    let sums_text = std::str::from_utf8(sums_bytes)
        .map_err(|_| Error::Release("SHA256SUMS is not UTF-8".into()))?;
    let sums = parse_sums(sums_text)?;
    let bundle_hash = sha256_hex(bundle_bytes);
    let release_hash = sha256_hex(release_bytes);

    match sums.get("release.json") {
        Some(hash) if hash == &release_hash => {}
        Some(hash) => {
            return Err(Error::Release(format!(
                "SHA256SUMS mismatch for release.json: listed {hash}, actual {release_hash}"
            )));
        }
        None => {
            return Err(Error::Release(
                "SHA256SUMS has no release.json entry".into(),
            ))
        }
    }
    match sums.get("bundle.tar.gz") {
        Some(hash) if hash == &bundle_hash => {}
        Some(hash) => {
            return Err(Error::Release(format!(
                "SHA256SUMS mismatch for bundle.tar.gz: listed {hash}, actual {bundle_hash}"
            )));
        }
        None => {
            return Err(Error::Release(
                "SHA256SUMS has no bundle.tar.gz entry".into(),
            ))
        }
    }
    for name in sums.keys() {
        if name != "release.json" && name != "bundle.tar.gz" {
            return Err(Error::Release(format!(
                "SHA256SUMS lists unknown file {name:?}"
            )));
        }
    }

    let value: Value = serde_json::from_slice(release_bytes)
        .map_err(|e| Error::Release(format!("release.json is not JSON: {e}")))?;
    let schema = value
        .get("schema")
        .and_then(Value::as_u64)
        .ok_or_else(|| Error::Release("release.json has no schema".into()))?;
    if schema != 1 {
        return Err(Error::Release(format!(
            "unsupported release schema {schema} (only 1 is supported)"
        )));
    }
    let kind = required_str(&value, "kind")?;
    if kind != "worker" {
        return Err(Error::Release(format!(
            "release kind {kind:?} is not \"worker\""
        )));
    }
    let program = required_str(&value, "program")?;
    if program != expected_program {
        return Err(Error::Release(format!(
            "release program {program:?} does not match target program {expected_program:?}"
        )));
    }
    let commit = required_str(&value, "commit")?;
    if commit != expected_commit {
        return Err(Error::Release(format!(
            "release commit {commit:?} does not match {expected_commit:?}"
        )));
    }
    let worker_name = required_str(&value, "worker_name")?;
    if worker_name != expected_worker {
        return Err(Error::Release(format!(
            "release worker_name {worker_name:?} does not match target worker {expected_worker:?}"
        )));
    }
    let has_main = value
        .get("has_main")
        .and_then(Value::as_bool)
        .ok_or_else(|| Error::Release("release.json has no has_main".into()))?;
    let wrangler_version = required_str(&value, "wrangler_version")?;
    let routes_declared = routes_declared(value.get("routes_declared"));
    if let Some(migrations) = value.get("migrations").and_then(Value::as_array) {
        if !migrations.is_empty() {
            return Err(Error::Release(
                "release declares migrations, which this driver does not support".into(),
            ));
        }
    } else if value.get("migrations").is_some_and(|v| !v.is_null()) {
        return Err(Error::Release("release migrations is not a list".into()));
    }

    let bundle = value
        .get("bundle")
        .ok_or_else(|| Error::Release("release.json has no bundle".into()))?;
    let bundle_file = required_str(bundle, "file")?;
    if bundle_file != "bundle.tar.gz" {
        return Err(Error::Release(format!(
            "release bundle file {bundle_file:?} is not bundle.tar.gz"
        )));
    }
    let bundle_sha = required_str(bundle, "sha256")?;
    if bundle_sha != bundle_hash {
        return Err(Error::Release(format!(
            "release.json bundle sha256 {bundle_sha} does not match bundle {bundle_hash}"
        )));
    }
    if let Some(sum_hash) = sums.get("bundle.tar.gz") {
        if sum_hash != bundle_sha {
            return Err(Error::Release(format!(
                "release.json bundle sha256 {bundle_sha} differs from SHA256SUMS {sum_hash}"
            )));
        }
    }
    let bundle_size = bundle
        .get("size")
        .and_then(Value::as_u64)
        .ok_or_else(|| Error::Release("release.json bundle has no size".into()))?;
    if bundle_size != bundle_bytes.len() as u64 {
        return Err(Error::Release(format!(
            "release.json bundle size {bundle_size} does not match {} bytes",
            bundle_bytes.len()
        )));
    }

    let files = parse_files(value.get("files"))?;

    let dir = tempfile::Builder::new()
        .prefix("cidd-release-")
        .tempdir()
        .map_err(|e| Error::Release(format!("cannot make a temporary directory: {e}")))?;
    unpack_tar_gz(bundle_bytes, dir.path(), &files)?;
    verify_unpacked(dir.path(), &files)?;
    let wrangler = verify_wrangler_json(dir.path(), expected_worker)?;

    Ok(Release {
        schema: schema as u32,
        kind: kind.to_owned(),
        program: program.to_owned(),
        commit: commit.to_owned(),
        worker_name: worker_name.to_owned(),
        has_main,
        wrangler_version: wrangler_version.to_owned(),
        files,
        wrangler,
        routes_declared,
        sums_digest: sha256_hex(sums_bytes),
        dir,
    })
}

fn routes_declared(value: Option<&Value>) -> Option<String> {
    let value = value?;
    match value {
        Value::Null => None,
        Value::Bool(false) => None,
        Value::Bool(true) => Some("declared".into()),
        Value::String(text) if text.is_empty() => None,
        Value::String(text) => Some(text.clone()),
        Value::Array(items) if items.is_empty() => None,
        Value::Array(items) => Some(
            items
                .iter()
                .map(|item| match item {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                })
                .collect::<Vec<_>>()
                .join(", "),
        ),
        Value::Object(map) if map.is_empty() => None,
        other => Some(other.to_string()),
    }
}

fn required_str<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Release(format!("release.json has no string field {key}")))
}

fn parse_sums(text: &str) -> Result<BTreeMap<String, String>> {
    let mut sums = BTreeMap::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let hash = parts.next().unwrap_or("");
        let name = parts
            .next()
            .unwrap_or("")
            .trim_start_matches('*')
            .to_owned();
        if parts.next().is_some() {
            return Err(Error::Release(format!(
                "SHA256SUMS line {} has extra fields",
                index + 1
            )));
        }
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::Release(format!(
                "SHA256SUMS line {} has an invalid hash",
                index + 1
            )));
        }
        if name.is_empty() {
            return Err(Error::Release(format!(
                "SHA256SUMS line {} has no file name",
                index + 1
            )));
        }
        if sums
            .insert(name.clone(), hash.to_ascii_lowercase())
            .is_some()
        {
            return Err(Error::Release(format!(
                "SHA256SUMS lists {name:?} more than once"
            )));
        }
    }
    Ok(sums)
}

fn parse_files(value: Option<&Value>) -> Result<Vec<FileMeta>> {
    let value = value.ok_or_else(|| Error::Release("release.json has no files list".into()))?;
    let mut files = Vec::new();
    match value {
        Value::Array(items) => {
            for item in items {
                let path = item
                    .get("path")
                    .or_else(|| item.get("name"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| Error::Release("a release file entry has no path".into()))?;
                let sha256 = item.get("sha256").and_then(Value::as_str).ok_or_else(|| {
                    Error::Release(format!("release file {path:?} has no sha256"))
                })?;
                let size = item
                    .get("size")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| Error::Release(format!("release file {path:?} has no size")))?;
                files.push(FileMeta {
                    path: path.to_owned(),
                    sha256: sha256.to_ascii_lowercase(),
                    size,
                });
            }
        }
        Value::Object(map) => {
            for (path, item) in map {
                let sha256 = item.get("sha256").and_then(Value::as_str).ok_or_else(|| {
                    Error::Release(format!("release file {path:?} has no sha256"))
                })?;
                let size = item
                    .get("size")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| Error::Release(format!("release file {path:?} has no size")))?;
                files.push(FileMeta {
                    path: path.clone(),
                    sha256: sha256.to_ascii_lowercase(),
                    size,
                });
            }
        }
        _ => {
            return Err(Error::Release(
                "release.json files must be a list or an object".into(),
            ))
        }
    }
    if files.len() > MAX_FILE_COUNT {
        return Err(Error::Release(format!(
            "release.json lists {} files, over the {MAX_FILE_COUNT} file limit",
            files.len()
        )));
    }
    let mut seen = BTreeSet::new();
    let mut total_size = 0u64;
    let mut modules_total = 0u64;
    for file in &files {
        let sanitized = sanitize_path(Path::new(&file.path))?;
        if file.sha256.len() != 64 || !file.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::Release(format!(
                "release file {:?} has an invalid sha256",
                file.path
            )));
        }
        let is_module = sanitized.starts_with("worker");
        let per_file = if is_module {
            MAX_MODULES_TOTAL_SIZE
        } else {
            MAX_FILE_SIZE
        };
        if file.size > per_file {
            return Err(Error::Release(format!(
                "release file {:?} declares {} bytes, over the {per_file} byte per-file limit",
                file.path, file.size
            )));
        }
        total_size = total_size.saturating_add(file.size);
        if total_size > MAX_TOTAL_DECLARED_SIZE {
            return Err(Error::Release(format!(
                "release.json declares more than the {MAX_TOTAL_DECLARED_SIZE} byte total limit"
            )));
        }
        if is_module {
            modules_total = modules_total.saturating_add(file.size);
            if modules_total > MAX_MODULES_TOTAL_SIZE {
                return Err(Error::Release(format!(
                    "release.json declares more than the {MAX_MODULES_TOTAL_SIZE} byte Worker size limit for the uncompressed worker/ files (source maps included)"
                )));
            }
        }
        if !seen.insert(file.path.clone()) {
            return Err(Error::Release(format!(
                "release.json lists file {:?} more than once",
                file.path
            )));
        }
    }
    Ok(files)
}

/// Whether a dot-prefixed path component is allowed. Only `.well-known` exactly, and only
/// somewhere under `assets/` (for `assets/.well-known/security.txt` and the like).
pub fn allowed_dot_component(component: &str, under_assets: bool) -> bool {
    under_assets && component == ".well-known"
}

fn sanitize_path(path: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    let mut first = true;
    let mut under_assets = false;
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                if first {
                    under_assets = part.as_encoded_bytes() == b"assets";
                    first = false;
                }
                if part.as_encoded_bytes().starts_with(b".")
                    && !(under_assets
                        && part
                            .to_str()
                            .is_some_and(|name| allowed_dot_component(name, true)))
                {
                    return Err(Error::Release(format!(
                        "refusing dotfile path component: {}",
                        path.display()
                    )));
                }
                out.push(part);
            }
            Component::CurDir => {
                return Err(Error::Release(format!(
                    "refusing dotfile path component: {}",
                    path.display()
                )))
            }
            Component::ParentDir => {
                return Err(Error::Release(format!(
                    "refusing path with '..': {}",
                    path.display()
                )))
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(Error::Release(format!(
                    "refusing absolute path: {}",
                    path.display()
                )))
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err(Error::Release(format!(
            "refusing empty path: {}",
            path.display()
        )));
    }
    Ok(out)
}

fn unpack_tar_gz(bytes: &[u8], root: &Path, files: &[FileMeta]) -> Result<()> {
    let declared: BTreeMap<PathBuf, u64> = files
        .iter()
        .map(|file| sanitize_path(Path::new(&file.path)).map(|path| (path, file.size)))
        .collect::<Result<_>>()?;
    let decoder = flate2::read::GzDecoder::new(Cursor::new(bytes));
    let mut archive = tar::Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|e| Error::Release(format!("cannot read bundle.tar.gz: {e}")))?;
    let mut seen_files = BTreeSet::new();
    let mut file_count = 0usize;
    let mut dir_count = 0usize;
    for entry in entries {
        let mut entry = entry.map_err(|e| Error::Release(format!("cannot read tar entry: {e}")))?;
        let path = entry
            .path()
            .map_err(|e| Error::Release(format!("cannot read tar path: {e}")))?
            .into_owned();
        let sanitized = sanitize_path(&path)?;
        let kind = entry.header().entry_type();
        match kind {
            tar::EntryType::Directory => {
                dir_count += 1;
                if dir_count > files.len().saturating_add(MAX_EXTRA_DIRECTORIES) {
                    return Err(Error::Release(format!(
                        "bundle contains more directory entries than release.json's {} files plus {} extra directories",
                        files.len(),
                        MAX_EXTRA_DIRECTORIES
                    )));
                }
                fs::create_dir_all(root.join(&sanitized)).map_err(|e| {
                    Error::Release(format!(
                        "cannot create directory {}: {e}",
                        sanitized.display()
                    ))
                })?;
            }
            tar::EntryType::Regular => {
                file_count += 1;
                if file_count > files.len() {
                    return Err(Error::Release(format!(
                        "bundle contains more entries than release.json's {} files",
                        files.len()
                    )));
                }
                if !seen_files.insert(sanitized.clone()) {
                    return Err(Error::Release(format!(
                        "bundle contains duplicate file {}",
                        sanitized.display()
                    )));
                }
                let declared_size = declared.get(&sanitized).copied().ok_or_else(|| {
                    Error::Release(format!(
                        "bundle contains unlisted file {}",
                        sanitized.display()
                    ))
                })?;
                let header_size = entry.header().size().map_err(|e| {
                    Error::Release(format!("cannot read size of {}: {e}", sanitized.display()))
                })?;
                if header_size != declared_size {
                    return Err(Error::Release(format!(
                        "tar entry {} size {header_size} does not match release.json size {declared_size}",
                        sanitized.display()
                    )));
                }
                let target = root.join(&sanitized);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        Error::Release(format!("cannot create directory {}: {e}", parent.display()))
                    })?;
                }
                let mut file = File::create(&target).map_err(|e| {
                    Error::Release(format!("cannot create {}: {e}", target.display()))
                })?;
                let limit = declared_size.saturating_add(1);
                let mut limited = std::io::Read::take(&mut entry, limit);
                let copied = io::copy(&mut limited, &mut file).map_err(|e| {
                    Error::Release(format!("cannot unpack {}: {e}", sanitized.display()))
                })?;
                if copied > declared_size {
                    return Err(Error::Release(format!(
                        "tar entry {} exceeds its declared size {declared_size}",
                        sanitized.display()
                    )));
                }
                if copied != declared_size {
                    return Err(Error::Release(format!(
                        "tar entry {} size {copied} does not match release.json size {declared_size}",
                        sanitized.display()
                    )));
                }
            }
            other => {
                return Err(Error::Release(format!(
                    "refusing tar entry {} of type {:?} (only regular files and directories are allowed)",
                    path.display(),
                    other
                )));
            }
        }
    }
    if file_count != files.len() {
        return Err(Error::Release(format!(
            "bundle has {file_count} files but release.json lists {} files",
            files.len()
        )));
    }
    Ok(())
}

fn verify_unpacked(root: &Path, files: &[FileMeta]) -> Result<()> {
    let mut listed = BTreeMap::new();
    for file in files {
        let rel = sanitize_path(Path::new(&file.path))?;
        if listed.insert(rel.clone(), file).is_some() {
            return Err(Error::Release(format!(
                "release.json lists {} more than once",
                file.path
            )));
        }
    }
    for (rel, file) in &listed {
        let target = root.join(rel);
        let meta = fs::symlink_metadata(&target).map_err(|_| {
            Error::Release(format!(
                "release file {:?} is missing from the bundle",
                file.path
            ))
        })?;
        if !meta.file_type().is_file() {
            return Err(Error::Release(format!(
                "release file {:?} is not a regular file",
                file.path
            )));
        }
        let mut handle = File::open(&target).map_err(|e| {
            Error::Release(format!("cannot read release file {:?}: {e}", file.path))
        })?;
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        let mut size = 0u64;
        loop {
            let read = handle.read(&mut buffer).map_err(|e| {
                Error::Release(format!("cannot read release file {:?}: {e}", file.path))
            })?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            size += read as u64;
        }
        if size != file.size {
            return Err(Error::Release(format!(
                "release file {:?} size {size} does not match {}",
                file.path, file.size
            )));
        }
        let actual = hex::encode(hasher.finalize());
        if actual != file.sha256 {
            return Err(Error::Release(format!(
                "release file {:?} sha256 {actual} does not match {}",
                file.path, file.sha256
            )));
        }
    }
    for rel in collect_files(root, root)? {
        if !listed.contains_key(&rel) {
            return Err(Error::Release(format!(
                "bundle contains unlisted file {}",
                rel.display()
            )));
        }
    }
    Ok(())
}

fn collect_files(root: &Path, at: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let entries = fs::read_dir(at)
        .map_err(|e| Error::Release(format!("cannot read {}: {e}", at.display())))?;
    for entry in entries {
        let entry =
            entry.map_err(|e| Error::Release(format!("cannot read {}: {e}", at.display())))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| Error::Release(format!("cannot inspect {}: {e}", path.display())))?;
        if meta.file_type().is_dir() {
            out.extend(collect_files(root, &path)?);
        } else if meta.file_type().is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|_| Error::Release("path is outside the unpacked directory".into()))?;
            out.push(rel.to_owned());
        } else {
            return Err(Error::Release(format!(
                "bundle contains non-regular entry {}",
                path.display()
            )));
        }
    }
    out.sort();
    Ok(out)
}

fn verify_wrangler_json(root: &Path, expected_worker: &str) -> Result<Value> {
    let path = root.join("wrangler.json");
    let bytes = fs::read(&path)
        .map_err(|e| Error::Release(format!("bundle has no readable wrangler.json: {e}")))?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|e| Error::Release(format!("wrangler.json is not JSON: {e}")))?;
    if !value.is_object() {
        return Err(Error::Release("wrangler.json is not a JSON object".into()));
    }
    match value.get("name").and_then(Value::as_str) {
        Some(name) if name == expected_worker => {}
        Some(name) => {
            return Err(Error::Release(format!(
                "wrangler.json name {name:?} must equal target worker {expected_worker:?}"
            )))
        }
        None => {
            return Err(Error::Release(format!(
                "wrangler.json has no name (target worker {expected_worker:?})"
            )))
        }
    }
    if value.get("workers_dev") != Some(&Value::Bool(false)) {
        return Err(Error::Release(
            "wrangler.json must set workers_dev = false".into(),
        ));
    }
    if value.get("preview_urls") != Some(&Value::Bool(false)) {
        return Err(Error::Release(
            "wrangler.json must set preview_urls = false".into(),
        ));
    }
    if let Some(route) = value.get("route") {
        if !route.is_null() {
            return Err(Error::Release("wrangler.json must declare no route".into()));
        }
    }
    if let Some(routes) = value.get("routes") {
        let empty = routes.as_array().is_some_and(|list| list.is_empty());
        if !routes.is_null() && !empty {
            return Err(Error::Release(
                "wrangler.json must declare no routes".into(),
            ));
        }
    }
    if let Some(migrations) = value.get("migrations") {
        let empty =
            migrations.is_null() || migrations.as_array().is_some_and(|list| list.is_empty());
        if !empty {
            return Err(Error::Release(
                "wrangler.json must declare no migrations".into(),
            ));
        }
    }
    Ok(value)
}

/// The upload shape of a flat `wrangler.json`: main module, compatibility date and flags, and
/// the routing settings of the assets configuration. Shared by delivery and `cidd check`.
pub type UploadShape = (Option<String>, Option<String>, Vec<String>, Option<Value>);

fn safe_relative_path(value: &str, label: &str) -> std::result::Result<(), String> {
    let path = Path::new(value);
    if path.is_absolute() {
        return Err(format!("{label} {value:?} must be a relative path"));
    }
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                if part.as_encoded_bytes().starts_with(b".") {
                    return Err(format!("{label} {value:?} must not contain dotfiles"));
                }
            }
            _ => return Err(format!("{label} {value:?} must be a clean relative path")),
        }
    }
    Ok(())
}

pub fn upload_shape(flat: &Value) -> std::result::Result<UploadShape, String> {
    let main = match flat.get("main") {
        None | Some(Value::Null) => None,
        Some(Value::String(path)) => {
            safe_relative_path(path, "main")?;
            Some(path.clone())
        }
        Some(_) => return Err("wrangler.json main must be a string".into()),
    };
    let compatibility_date = match flat.get("compatibility_date") {
        None | Some(Value::Null) => None,
        Some(Value::String(date)) => Some(date.clone()),
        Some(_) => return Err("wrangler.json compatibility_date must be a string".into()),
    };
    let compatibility_flags = match flat.get("compatibility_flags") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut flags = Vec::with_capacity(items.len());
            for item in items {
                let flag = item.as_str().ok_or_else(|| {
                    "wrangler.json compatibility_flags must be strings".to_owned()
                })?;
                flags.push(flag.to_owned());
            }
            flags
        }
        Some(_) => return Err("wrangler.json compatibility_flags must be a list".into()),
    };
    // Only the routing settings wrangler sends as `metadata.assets.config` (wrangler 4.175.0 cli.js 63073-63080).
    let assets = match flat.get("assets") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let object = value
                .as_object()
                .ok_or_else(|| "wrangler.json assets must be an object".to_owned())?;
            if let Some(directory) = object.get("directory") {
                if directory.as_str() != Some("assets") {
                    return Err(
                        "wrangler.json assets.directory must be \"assets\" (the release layout)"
                            .into(),
                    );
                }
            }
            let mut config = serde_json::Map::new();
            for key in ["html_handling", "not_found_handling", "run_worker_first"] {
                if let Some(setting) = object.get(key).filter(|v| !v.is_null()) {
                    config.insert(key.to_owned(), setting.clone());
                }
            }
            Some(Value::Object(config))
        }
    };
    Ok((main, compatibility_date, compatibility_flags, assets))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct FakeApi {
        files: std::collections::HashMap<String, Vec<u8>>,
    }

    impl Api for FakeApi {
        fn forge(&self) -> &cidf::Forge {
            unreachable!()
        }

        fn package_get(&self, file: &PackageFile) -> cidf::Result<Option<Vec<u8>>> {
            Ok(self.files.get(&file.file).cloned())
        }
    }

    fn tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for (path, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            builder
                .append_data(&mut header, *path, Cursor::new(*data))
                .unwrap();
        }
        let encoder = builder.into_inner().unwrap();
        encoder.finish().unwrap()
    }

    fn commit() -> String {
        "0123456789abcdef0123456789abcdef01234567".to_owned()
    }

    fn package(entries: &[(&str, &[u8])], worker: &str) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        package_with_routes(entries, worker, json!(false))
    }

    fn package_with_routes(
        entries: &[(&str, &[u8])],
        worker: &str,
        routes_declared: Value,
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let bundle = tar_gz(entries);
        let files: Vec<Value> = entries
            .iter()
            .map(|(path, data)| {
                json!({
                    "path": path,
                    "sha256": sha256_hex(data),
                    "size": data.len(),
                })
            })
            .collect();
        let release = json!({
            "schema": 1,
            "kind": "worker",
            "program": "site",
            "commit": commit(),
            "worker_name": worker,
            "has_main": true,
            "wrangler_version": "4.0.0",
            "bundle": {
                "file": "bundle.tar.gz",
                "sha256": sha256_hex(&bundle),
                "size": bundle.len(),
            },
            "files": files,
            "routes_declared": routes_declared,
            "migrations": [],
        })
        .to_string()
        .into_bytes();
        let sums = format!(
            "{}  release.json\n{}  bundle.tar.gz\n",
            sha256_hex(&release),
            sha256_hex(&bundle)
        )
        .into_bytes();
        (release, sums, bundle)
    }

    fn good_entries() -> Vec<(&'static str, &'static [u8])> {
        vec![
            (
                "wrangler.json",
                br#"{"name":"site","workers_dev":false,"preview_urls":false,"no_bundle":true}"#
                    .as_slice(),
            ),
            ("worker/index.js", b"export default {};".as_slice()),
            (
                "assets/index.html",
                b"<!doctype html><title>site</title>".as_slice(),
            ),
        ]
    }

    #[test]
    fn good_release_unpacks() {
        let (release, sums, bundle) = package(&good_entries(), "site");
        let unpacked =
            verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site").unwrap();
        assert_eq!(unpacked.kind, "worker");
        assert_eq!(unpacked.worker_name, "site");
        assert_eq!(unpacked.files.len(), 3);
        assert!(unpacked.dir.path().join("wrangler.json").is_file());
        assert_eq!(
            fs::read_to_string(unpacked.dir.path().join("worker/index.js")).unwrap(),
            "export default {};"
        );

        let expected_dir = tempfile::tempdir().unwrap();
        let expected = expected_dir.path().join("SHA256SUMS");
        fs::write(&expected, &sums).unwrap();
        let api = FakeApi {
            files: [
                ("release.json".to_owned(), release),
                ("SHA256SUMS".to_owned(), sums),
                ("bundle.tar.gz".to_owned(), bundle),
            ]
            .into_iter()
            .collect(),
        };
        let fetched =
            fetch_and_unpack(&api, "owner", "site", &commit(), "site", Some(&expected)).unwrap();
        assert!(fetched.dir.path().join("assets/index.html").is_file());
    }

    #[test]
    fn fetch_and_unpack_refuses_a_different_expected_sums_file() {
        let (release, sums, bundle) = package(&good_entries(), "site");
        let dir = tempfile::tempdir().unwrap();
        let expected = dir.path().join("SHA256SUMS");
        // The release job's sums disagree with the registry's copy.
        let other = format!(
            "{}  release.json\n{}  bundle.tar.gz\n",
            "0".repeat(64),
            sha256_hex(&bundle)
        );
        assert_ne!(other.as_bytes(), sums.as_slice());
        fs::write(&expected, other).unwrap();
        let api = FakeApi {
            files: [
                ("release.json".to_owned(), release),
                ("SHA256SUMS".to_owned(), sums),
                ("bundle.tar.gz".to_owned(), bundle),
            ]
            .into_iter()
            .collect(),
        };
        let err = fetch_and_unpack(&api, "owner", "site", &commit(), "site", Some(&expected))
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("release job"), "{err}");
    }

    #[test]
    fn sums_mismatch_is_refused() {
        let (release, _sums, bundle) = package(&good_entries(), "site");
        let wrong = format!(
            "{}  release.json\n{}  bundle.tar.gz\n",
            "0".repeat(64),
            sha256_hex(&bundle)
        )
        .into_bytes();
        let err = verify_and_unpack(&release, &wrong, &bundle, "site", &commit(), "site")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("SHA256SUMS"), "{err}");

        let (release, sums, mut bundle) = package(&good_entries(), "site");
        bundle.push(0);
        let err = verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("SHA256SUMS") || err.contains("size"), "{err}");
    }

    #[test]
    fn tar_with_parent_path_is_refused() {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(3);
        header.set_mode(0o644);
        header.as_gnu_mut().unwrap().name[..5].copy_from_slice(b"../x\0");
        header.set_cksum();
        builder
            .append(&header, Cursor::new(b"bad".as_slice()))
            .unwrap();
        let bundle = builder.into_inner().unwrap().finish().unwrap();
        let release = json!({
            "schema": 1, "kind": "worker", "program": "site", "commit": commit(),
            "worker_name": "site", "has_main": true, "wrangler_version": "4",
            "bundle": {"file": "bundle.tar.gz", "sha256": sha256_hex(&bundle), "size": bundle.len()},
            "files": [], "routes_declared": false, "migrations": [],
        })
        .to_string()
        .into_bytes();
        let sums = format!(
            "{}  release.json\n{}  bundle.tar.gz\n",
            sha256_hex(&release),
            sha256_hex(&bundle)
        )
        .into_bytes();
        let err = verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains(".."), "{err}");
    }

    #[test]
    fn symlink_is_refused() {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        header.set_link_name("target.txt").unwrap();
        builder
            .append_data(&mut header, "link", io::empty())
            .unwrap();
        let bundle = builder.into_inner().unwrap().finish().unwrap();
        let release = json!({
            "schema": 1, "kind": "worker", "program": "site", "commit": commit(),
            "worker_name": "site", "has_main": true, "wrangler_version": "4",
            "bundle": {"file": "bundle.tar.gz", "sha256": sha256_hex(&bundle), "size": bundle.len()},
            "files": [{"path": "link", "sha256": sha256_hex(b""), "size": 0}],
            "routes_declared": false, "migrations": [],
        })
        .to_string()
        .into_bytes();
        let sums = format!(
            "{}  release.json\n{}  bundle.tar.gz\n",
            sha256_hex(&release),
            sha256_hex(&bundle)
        )
        .into_bytes();
        let err = verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("refusing tar entry"), "{err}");
    }

    #[test]
    fn worker_name_mismatch_is_refused() {
        let (release, sums, bundle) = package(&good_entries(), "other");
        let err = verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("worker_name"), "{err}");
    }

    #[test]
    fn wrangler_routes_are_refused() {
        let entries: Vec<(&str, &[u8])> = vec![
            (
                "wrangler.json",
                br#"{"name":"site","workers_dev":false,"preview_urls":false,"routes":["site.example.com/*"]}"#
                    .as_slice(),
            ),
            ("worker/index.js", b"x".as_slice()),
        ];
        let (release, sums, bundle) = package(&entries, "site");
        let err = verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("no routes"), "{err}");
    }

    #[test]
    fn wrangler_name_and_preview_urls_are_checked() {
        let mismatch: Vec<(&str, &[u8])> = vec![
            (
                "wrangler.json",
                br#"{"name":"other","workers_dev":false,"preview_urls":false}"#.as_slice(),
            ),
            ("worker/index.js", b"x".as_slice()),
        ];
        let (release, sums, bundle) = package(&mismatch, "site");
        let err = verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("name") && err.contains("other"), "{err}");

        let preview: Vec<(&str, &[u8])> = vec![
            (
                "wrangler.json",
                br#"{"name":"site","workers_dev":false,"preview_urls":true}"#.as_slice(),
            ),
            ("worker/index.js", b"x".as_slice()),
        ];
        let (release, sums, bundle) = package(&preview, "site");
        let err = verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("preview_urls"), "{err}");

        let absent: Vec<(&str, &[u8])> = vec![
            (
                "wrangler.json",
                br#"{"name":"site","workers_dev":false}"#.as_slice(),
            ),
            ("worker/index.js", b"x".as_slice()),
        ];
        let (release, sums, bundle) = package(&absent, "site");
        let err = verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("preview_urls"), "{err}");
    }

    #[test]
    fn routes_declared_is_recorded_not_refused() {
        for declared in [
            json!(true),
            json!(["site.example.com/*", "www.example.com/*"]),
            json!("site.example.com/*"),
        ] {
            let (release, sums, bundle) = package_with_routes(&good_entries(), "site", declared);
            let unpacked =
                verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site").unwrap();
            assert!(unpacked.routes_declared.is_some());
        }
        let (release, sums, bundle) = package(&good_entries(), "site");
        let unpacked =
            verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site").unwrap();
        assert!(unpacked.routes_declared.is_none());
    }

    #[test]
    fn dotfile_paths_are_refused() {
        for path in [".env", "worker/.wrangler/config.json"] {
            let entry = (path, b"secret".as_slice());
            let mut entries = good_entries();
            entries.push(entry);
            let (release, sums, bundle) = package(&entries, "site");
            let err = verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site")
                .err()
                .unwrap()
                .to_string();
            assert!(err.contains("dotfile"), "{path}: {err}");
        }
    }

    fn manual_package(
        entries: &[(&str, &[u8])],
        declared: &[(&str, &[u8], u64)],
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let bundle = tar_gz(entries);
        let files: Vec<Value> = declared
            .iter()
            .map(|(path, data, size)| {
                json!({
                    "path": path,
                    "sha256": sha256_hex(data),
                    "size": size,
                })
            })
            .collect();
        let release = json!({
            "schema": 1, "kind": "worker", "program": "site", "commit": commit(),
            "worker_name": "site", "has_main": true, "wrangler_version": "4",
            "bundle": {"file": "bundle.tar.gz", "sha256": sha256_hex(&bundle), "size": bundle.len()},
            "files": files, "routes_declared": false, "migrations": [],
        })
        .to_string()
        .into_bytes();
        let sums = format!(
            "{}  release.json\n{}  bundle.tar.gz\n",
            sha256_hex(&release),
            sha256_hex(&bundle)
        )
        .into_bytes();
        (release, sums, bundle)
    }

    #[test]
    fn extra_tar_entries_beyond_release_file_count_are_refused() {
        let entries = [
            ("wrangler.json", good_entries()[0].1),
            ("worker/index.js", b"x".as_slice()),
            ("worker/extra.js", b"y".as_slice()),
        ];
        let declared = [
            (
                "wrangler.json",
                good_entries()[0].1,
                good_entries()[0].1.len() as u64,
            ),
            ("worker/index.js", b"x".as_slice(), 1),
        ];
        let (release, sums, bundle) = manual_package(&entries, &declared);
        let err = verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("more entries"), "{err}");
    }

    #[test]
    fn tar_entry_size_must_match_declared_size() {
        let entries = [
            ("wrangler.json", good_entries()[0].1),
            ("worker/index.js", b"xxxx".as_slice()),
        ];
        let declared = [
            (
                "wrangler.json",
                good_entries()[0].1,
                good_entries()[0].1.len() as u64,
            ),
            ("worker/index.js", b"xxxx".as_slice(), 2),
        ];
        let (release, sums, bundle) = manual_package(&entries, &declared);
        let err = verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("does not match release.json size"), "{err}");
    }

    fn tar_gz_with_dirs(dirs: &[&str], files: &[(&str, &[u8])]) -> Vec<u8> {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for dir in dirs {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(0o755);
            builder
                .append_data(&mut header, format!("{dir}/"), io::empty())
                .unwrap();
        }
        for (path, data) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            builder
                .append_data(&mut header, *path, Cursor::new(*data))
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn package_entries(
        bundle: Vec<u8>,
        listed: &[(&str, &[u8], u64)],
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let files: Vec<Value> = listed
            .iter()
            .map(|(path, data, size)| {
                json!({"path": path, "sha256": sha256_hex(data), "size": size})
            })
            .collect();
        let release = json!({
            "schema": 1, "kind": "worker", "program": "site", "commit": commit(),
            "worker_name": "site", "has_main": true, "wrangler_version": "4",
            "bundle": {"file": "bundle.tar.gz", "sha256": sha256_hex(&bundle), "size": bundle.len()},
            "files": files, "routes_declared": false, "migrations": [],
        })
        .to_string()
        .into_bytes();
        let sums = format!(
            "{}  release.json\n{}  bundle.tar.gz\n",
            sha256_hex(&release),
            sha256_hex(&bundle)
        )
        .into_bytes();
        (release, sums, bundle)
    }

    #[test]
    fn directory_entries_must_be_sanitized_and_bounded() {
        let wrangler = br#"{"name":"site","workers_dev":false,"preview_urls":false}"#;
        let files: [(&str, &[u8]); 2] = [
            ("wrangler.json", wrangler.as_slice()),
            ("worker/index.js", b"export default {};".as_slice()),
        ];
        let listed: Vec<(&str, &[u8], u64)> = files
            .iter()
            .map(|(path, data)| (*path, *data, data.len() as u64))
            .collect();
        let bundle = tar_gz_with_dirs(
            &[
                "worker",
                "empty",
                "assets/docs/v1/guide",
                "worker",
                "worker",
            ],
            &files,
        );
        let (release, sums, bundle) = package_entries(bundle, &listed);
        let unpacked =
            verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site").unwrap();
        assert!(unpacked.dir.path().join("empty").is_dir());
        assert!(unpacked.dir.path().join("assets/docs/v1/guide").is_dir());

        let bundle = tar_gz_with_dirs(&[".hidden"], &files);
        let (release, sums, bundle) = package_entries(bundle, &listed);
        let err = verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("dotfile"), "{err}");

        let dirs: Vec<String> = (0..=files.len() + MAX_EXTRA_DIRECTORIES)
            .map(|index| format!("dir{index}"))
            .collect();
        let dir_refs: Vec<&str> = dirs.iter().map(String::as_str).collect();
        let bundle = tar_gz_with_dirs(&dir_refs, &files);
        let (release, sums, bundle) = package_entries(bundle, &listed);
        let err = verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("directory entries"), "{err}");
    }

    #[test]
    fn dot_well_known_under_assets_is_allowed() {
        let mut entries = good_entries();
        entries.push(("assets/.well-known/security.txt", b"Contact: x".as_slice()));
        let (release, sums, bundle) = package(&entries, "site");
        let unpacked =
            verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site").unwrap();
        assert!(unpacked
            .dir
            .path()
            .join("assets/.well-known/security.txt")
            .is_file());
    }

    #[test]
    fn a_worker_the_size_of_the_adapter_cloudflare_10_build_passes_the_caps() {
        // The ui Worker's real Build Output: 11.9 MB of modules and 16.5 MB of source maps (28.4 MB in all,
        // about 2.9 MB gzipped without the maps), over the old 10 MiB uncompressed cap, under the 64 MiB limit.
        let wrangler = br#"{"name":"site","workers_dev":false,"preview_urls":false}"#.to_vec();
        let code = vec![b' '; 11_946_409];
        let maps = vec![b' '; 16_496_946];
        let entries: Vec<(&str, &[u8])> = vec![
            ("wrangler.json", wrangler.as_slice()),
            ("worker/index.js", code.as_slice()),
            ("worker/index.js.map", maps.as_slice()),
        ];
        let (release, sums, bundle) = package(&entries, "site");
        let unpacked =
            verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site").unwrap();
        assert_eq!(unpacked.files.len(), 3);
        assert!(unpacked.dir.path().join("worker/index.js.map").is_file());
    }

    #[test]
    fn worker_files_over_the_documented_limit_together_are_refused() {
        let wrangler = br#"{"name":"site","workers_dev":false,"preview_urls":false}"#;
        let modules: [(&str, &[u8]); 3] = [
            ("wrangler.json", wrangler.as_slice()),
            ("worker/a.js", b"a".as_slice()),
            ("worker/a.js.map", b"b".as_slice()),
        ];
        let bundle = tar_gz(&modules);
        // 33 MiB of code and 33 MiB of maps: each is fine alone, together they are over 64 MiB.
        let listed = [
            ("wrangler.json", wrangler.as_slice(), wrangler.len() as u64),
            ("worker/a.js", b"a".as_slice(), 33 * 1024 * 1024),
            ("worker/a.js.map", b"b".as_slice(), 33 * 1024 * 1024),
        ];
        let (release, sums, bundle) = package_entries(bundle, &listed);
        let err = verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("source maps included"), "{err}");
    }

    #[test]
    fn declared_caps_are_checked_before_unpacking() {
        let wrangler = br#"{"name":"site","workers_dev":false,"preview_urls":false}"#;
        let files: [(&str, &[u8]); 2] = [
            ("wrangler.json", wrangler.as_slice()),
            ("worker/index.js", b"x".as_slice()),
        ];
        let bundle = tar_gz(&files);
        let listed = [
            ("wrangler.json", wrangler.as_slice(), wrangler.len() as u64),
            (
                "worker/index.js",
                b"x".as_slice(),
                MAX_MODULES_TOTAL_SIZE + 1,
            ),
        ];
        let (release, sums, bundle) = package_entries(bundle, &listed);
        let err = verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("per-file"), "{err}");

        let modules: [(&str, &[u8]); 3] = [
            ("wrangler.json", wrangler.as_slice()),
            ("worker/a.js", b"a".as_slice()),
            ("worker/b.js", b"b".as_slice()),
        ];
        let bundle = tar_gz(&modules);
        let listed = [
            ("wrangler.json", wrangler.as_slice(), wrangler.len() as u64),
            ("worker/a.js", b"a".as_slice(), 40 * 1024 * 1024),
            ("worker/b.js", b"b".as_slice(), 40 * 1024 * 1024),
        ];
        let (release, sums, bundle) = package_entries(bundle, &listed);
        let err = verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("worker/"), "{err}");

        let big_asset = [
            ("wrangler.json", wrangler.as_slice(), wrangler.len() as u64),
            ("assets/a.bin", b"a".as_slice(), MAX_FILE_SIZE + 1),
        ];
        let bundle = tar_gz(&[
            ("wrangler.json", wrangler.as_slice()),
            ("assets/a.bin", b"a".as_slice()),
        ]);
        let (release, sums, bundle) = package_entries(bundle, &big_asset);
        let err = verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("per-file"), "{err}");

        let assets: [(&str, &[u8]); 2] = [
            ("wrangler.json", wrangler.as_slice()),
            ("assets/a.bin", b"a".as_slice()),
        ];
        let bundle = tar_gz(&assets);
        let mut listed: Vec<(&str, &[u8], u64)> = Vec::new();
        for index in 0..6 {
            let path = match index {
                0 => "wrangler.json",
                1 => "assets/a.bin",
                2 => "assets/b.bin",
                3 => "assets/c.bin",
                4 => "assets/d.bin",
                _ => "assets/e.bin",
            };
            listed.push((path, b"a".as_slice(), 22 * 1024 * 1024));
        }
        let (release, sums, bundle) = package_entries(bundle, &listed);
        let err = verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site")
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("total limit"), "{err}");
    }

    fn cidr_stage(with_assets: bool) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("worker")).unwrap();
        fs::write(root.join("worker/index.js"), b"export default {};").unwrap();
        if with_assets {
            fs::create_dir_all(root.join("assets")).unwrap();
            fs::write(root.join("assets/index.html"), b"<title>x</title>").unwrap();
            fs::write(root.join("assets/__release.txt"), format!("{}\n", commit())).unwrap();
        }
        let flat = json!({
            "name": "site",
            "main": "worker/index.js",
            "no_bundle": true,
            "find_additional_modules": true,
            "base_dir": "worker",
            "compatibility_date": "2026-12-01",
            "workers_dev": false,
            "preview_urls": false
        });
        fs::write(
            root.join("wrangler.json"),
            format!("{}\n", serde_json::to_string_pretty(&flat).unwrap()),
        )
        .unwrap();
        dir
    }

    fn cidr_release_for(
        stage_dir: &Path,
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>, cidr::worker::pack::FileEntry) {
        let (bundle, files) = cidr::worker::pack::pack(stage_dir).unwrap();
        let first = files[0].clone();
        let release = cidr::worker::Release {
            schema: 1,
            kind: "worker".into(),
            program: "site".into(),
            commit: commit(),
            worker_name: "site".into(),
            has_main: true,
            wrangler_version: "4.0.0".into(),
            bundle: cidr::worker::BundleInfo {
                file: "bundle.tar.gz".into(),
                sha256: cidr::worker::pack::sha256_hex(&bundle),
                size: bundle.len() as u64,
            },
            files,
            routes_declared: Vec::new(),
            migrations: Vec::new(),
            environment: None,
            source: None,
        };
        let release_json = format!("{}\n", serde_json::to_string_pretty(&release).unwrap());
        let sums = format!(
            "{}  bundle.tar.gz\n{}  release.json\n",
            cidr::worker::pack::sha256_hex(&bundle),
            cidr::worker::pack::sha256_hex(release_json.as_bytes())
        );
        (release_json.into_bytes(), sums.into_bytes(), bundle, first)
    }

    #[test]
    fn a_real_cidr_bundle_is_accepted_by_cidd() {
        for with_assets in [false, true] {
            let dir = cidr_stage(with_assets);
            let (release, sums, bundle, _) = cidr_release_for(dir.path());
            let unpacked = verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site")
                .unwrap_or_else(|e| panic!("with_assets={with_assets}: {e}"));
            assert_eq!(unpacked.worker_name, "site");
        }
    }

    #[test]
    fn a_cidr_bundle_with_empty_directories_is_accepted_by_cidd() {
        let dir = cidr_stage(true);
        fs::create_dir_all(dir.path().join("assets/empty")).unwrap();
        fs::create_dir_all(dir.path().join("worker/empty/nested")).unwrap();
        fs::create_dir_all(dir.path().join("assets/docs/v1/guide")).unwrap();
        fs::write(
            dir.path().join("assets/docs/v1/guide/index.html"),
            b"<title>guide</title>",
        )
        .unwrap();
        let (release, sums, bundle, _) = cidr_release_for(dir.path());
        let unpacked =
            verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site").unwrap();
        assert!(unpacked.dir.path().join("assets/empty").is_dir());
        assert!(unpacked.dir.path().join("worker/empty/nested").is_dir());
        assert!(unpacked
            .dir
            .path()
            .join("assets/docs/v1/guide/index.html")
            .is_file());
    }

    #[test]
    fn a_cidr_bundle_with_dot_well_known_assets_is_accepted_by_cidd() {
        let dir = cidr_stage(true);
        fs::create_dir_all(dir.path().join("assets/.well-known")).unwrap();
        fs::write(
            dir.path().join("assets/.well-known/security.txt"),
            b"Contact: x",
        )
        .unwrap();
        let (release, sums, bundle, _) = cidr_release_for(dir.path());
        let unpacked =
            verify_and_unpack(&release, &sums, &bundle, "site", &commit(), "site").unwrap();
        assert!(unpacked
            .dir
            .path()
            .join("assets/.well-known/security.txt")
            .is_file());
    }

    struct Canned {
        status: u16,
        body: Vec<u8>,
        seen: std::sync::Mutex<Vec<cidf::http::Request>>,
    }

    impl cidf::http::Http for Canned {
        fn send(&self, request: &cidf::http::Request) -> cidf::Result<cidf::http::Response> {
            self.seen.lock().unwrap().push(request.clone());
            Ok(cidf::http::Response {
                status: self.status,
                headers: Vec::new(),
                body: self.body.clone(),
                url: request.url.clone(),
            })
        }
    }

    fn download(status: u16, body: &[u8]) -> (HttpDownload, std::sync::Arc<Canned>) {
        let http = std::sync::Arc::new(Canned {
            status,
            body: body.to_vec(),
            seen: std::sync::Mutex::new(Vec::new()),
        });
        (
            HttpDownload {
                http: http.clone(),
                forge_base: "https://forge.example".to_owned(),
                token: crate::secret::Secret::new("forge-token-value"),
            },
            http,
        )
    }

    const ASSET_URL: &str = "https://forge.example/owner/repo/releases/download/t/bundle.tar.gz";

    #[test]
    fn an_asset_is_downloaded_from_the_forge_with_its_token_and_its_listed_size() {
        let (download, http) = download(200, b"bytes");
        assert_eq!(download.get(ASSET_URL, 5).unwrap(), b"bytes");
        let seen = http.seen.lock().unwrap();
        assert_eq!(seen[0].url, ASSET_URL);
        let auth = seen[0]
            .headers
            .iter()
            .find(|(k, _)| k == "Authorization")
            .unwrap();
        assert_eq!(auth.1, "Bearer forge-token-value");
    }

    #[test]
    fn an_asset_outside_the_forge_or_over_http_is_never_requested() {
        for url in [
            "https://elsewhere.example/owner/repo/releases/download/t/bundle.tar.gz",
            "https://forge.example.evil.test/x",
            "https://forge.example",
            "http://forge.example/owner/repo/releases/download/t/bundle.tar.gz",
        ] {
            let (download, http) = download(200, b"bytes");
            assert!(download.get(url, 5).is_err(), "{url}");
            assert!(http.seen.lock().unwrap().is_empty(), "{url}");
        }
    }

    #[test]
    fn a_failed_or_short_download_is_an_error_that_does_not_print_the_token() {
        let (download_a, _) = download(404, b"");
        let err = download_a.get(ASSET_URL, 5).unwrap_err().to_string();
        assert!(
            err.contains("HTTP 404") && !err.contains("forge-token-value"),
            "{err}"
        );
        let (download_b, _) = download(200, b"short");
        let err = download_b.get(ASSET_URL, 9).unwrap_err().to_string();
        assert!(err.contains("5 bytes") && err.contains('9'), "{err}");
    }

    #[test]
    fn the_release_tag_names_the_program_and_the_commit() {
        assert_eq!(
            delivery_release_tag("site", "0123456789abcdef0123456789abcdef01234567"),
            "delivery-site-0123456789abcdef0123456789abcdef01234567"
        );
    }
}
