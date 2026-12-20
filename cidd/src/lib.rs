//! `cidd` delivers a published release to its target, proves it, records it and can roll it back.
//!
//! The crate is built as a library plus the `cidd` binary. The delivery logic works over small traits
//! (`cidf::Api`, [`cloudflare::Provider`], [`uploader::Uploader`] and `cidf::http::Http`) so every test runs
//! against fakes without a network or a real worker.

pub mod check;
pub mod checks;
pub mod cloudflare;
pub mod decl;
pub mod deliver;
pub mod guard;
pub mod journal;
pub mod permit;
pub mod probe;
pub mod release;
pub mod secret;
pub mod spool;
pub mod upload;
pub mod uploader;

pub use uploader::{UploadRequest, Uploader};

/// Held while a test writes an executable and while it forks a child, so no fork overlaps an open
/// stub (`ETXTBSY`). One lock for the whole library test binary.
#[cfg(test)]
pub(crate) static EXEC_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) fn exec_lock() -> std::sync::MutexGuard<'static, ()> {
    EXEC_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
use std::os::unix::fs::PermissionsExt as _;

#[cfg(test)]
pub(crate) fn install_exec(path: &std::path::Path, bytes: &[u8]) {
    let _guard = exec_lock();
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// The one error type of the library.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("forge: {0}")]
    Forge(#[from] cidf::Error),
    #[error("input: {0}")]
    Input(String),
    #[error("declaration: {0}")]
    Declaration(String),
    #[error("permit: {0}")]
    Permit(String),
    #[error("secret: {0}")]
    Secret(String),
    #[error("release: {0}")]
    Release(String),
    #[error("store: {0}")]
    Store(String),
    #[error("http: {0}")]
    Http(String),
    #[error("check: {0}")]
    Check(String),
    #[error("cloudflare error {code}: {message}")]
    Cloudflare { code: i64, message: String },
    #[error("cloudflare answered HTTP {status}: {body}")]
    CloudflareStatus { status: u16, body: String },
    #[error("cloudflare: {0}")]
    CloudflareTransport(String),
    #[error("uploader: {0}")]
    Uploader(String),
}

pub type Result<T> = std::result::Result<T, Error>;
