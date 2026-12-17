//! Fetch, verify and unpack a published release from the generic package registry.

use crate::{Error, Result};
use cidf::{Api, PackageFile};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Cursor};
use std::path::{Component, Path, PathBuf};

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
    pub dir: tempfile::TempDir,
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Fetch `release.json`, `SHA256SUMS` and `bundle.tar.gz`, verify them and unpack the bundle into a fresh temp dir.
/// When `expect_sums` is given, each fetched file's sha256 must also match the line for it in that build journal.
pub fn fetch_and_unpack(
    api: &dyn Api,
    owner: &str,
    program: &str,
    commit: &str,
    worker: &str,
    expect_sums: Option<&Path>,
) -> Result<Release> {
    let get = |file: &str| -> Result<Vec<u8>> {
        let package_file = PackageFile::new(owner, program, commit, file)?;
        api.package_get(&package_file)?
            .ok_or_else(|| Error::Store(format!("missing {file}")))
    };
    let release_bytes = get("release.json")?;
    let sums_bytes = get("SHA256SUMS")?;
    let bundle_bytes = get("bundle.tar.gz")?;
    if let Some(path) = expect_sums {
        verify_expected_sums(path, &release_bytes, &sums_bytes, &bundle_bytes)?;
    }
    verify_and_unpack(
        &release_bytes,
        &sums_bytes,
        &bundle_bytes,
        program,
        commit,
        worker,
    )
}

fn verify_expected_sums(
    path: &Path,
    release_bytes: &[u8],
    sums_bytes: &[u8],
    bundle_bytes: &[u8],
) -> Result<()> {
    let text = fs::read_to_string(path).map_err(|e| {
        Error::Release(format!(
            "release bytes differ from the build journal: cannot read {}: {e}",
            path.display()
        ))
    })?;
    let expected = parse_sums(&text).map_err(|e| {
        Error::Release(format!(
            "release bytes differ from the build journal: {}: {e}",
            path.display()
        ))
    })?;
    let actual = [
        ("release.json", sha256_hex(release_bytes)),
        ("bundle.tar.gz", sha256_hex(bundle_bytes)),
        ("SHA256SUMS", sha256_hex(sums_bytes)),
    ];
    for (name, hash) in actual {
        match expected.get(name) {
            Some(want) if want == &hash => {}
            Some(want) => {
                return Err(Error::Release(format!(
                    "release bytes differ from the build journal: {name} is {hash}, build journal says {want}"
                )))
            }
            None => {
                return Err(Error::Release(format!(
                    "release bytes differ from the build journal: {} has no {name} line",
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
    let mut seen = BTreeSet::new();
    for file in &files {
        sanitize_path(Path::new(&file.path))?;
        if file.sha256.len() != 64 || !file.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::Release(format!(
                "release file {:?} has an invalid sha256",
                file.path
            )));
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

fn sanitize_path(path: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                if part.as_encoded_bytes().starts_with(b".") {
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
    let mut entry_count = 0usize;
    for entry in entries {
        let mut entry = entry.map_err(|e| Error::Release(format!("cannot read tar entry: {e}")))?;
        let path = entry
            .path()
            .map_err(|e| Error::Release(format!("cannot read tar path: {e}")))?
            .into_owned();
        let sanitized = sanitize_path(&path)?;
        entry_count += 1;
        if entry_count > files.len() {
            return Err(Error::Release(format!(
                "bundle contains more entries than release.json's {} files",
                files.len()
            )));
        }
        let kind = entry.header().entry_type();
        match kind {
            tar::EntryType::Directory => {
                fs::create_dir_all(root.join(&sanitized)).map_err(|e| {
                    Error::Release(format!(
                        "cannot create directory {}: {e}",
                        sanitized.display()
                    ))
                })?;
            }
            tar::EntryType::Regular => {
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
    if entry_count != files.len() {
        return Err(Error::Release(format!(
            "bundle has {entry_count} entries but release.json lists {} files",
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
        let bytes = fs::read(&target).map_err(|e| {
            Error::Release(format!("cannot read release file {:?}: {e}", file.path))
        })?;
        if bytes.len() as u64 != file.size {
            return Err(Error::Release(format!(
                "release file {:?} size {} does not match {}",
                file.path,
                bytes.len(),
                file.size
            )));
        }
        let actual = sha256_hex(&bytes);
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

        let api = FakeApi {
            files: [
                ("release.json".to_owned(), release),
                ("SHA256SUMS".to_owned(), sums),
                ("bundle.tar.gz".to_owned(), bundle),
            ]
            .into_iter()
            .collect(),
        };
        let fetched = fetch_and_unpack(&api, "owner", "site", &commit(), "site", None).unwrap();
        assert!(fetched.dir.path().join("assets/index.html").is_file());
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
}
