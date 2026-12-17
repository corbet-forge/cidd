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
pub mod journal;
pub mod permit;
pub mod probe;
pub mod release;
pub mod secret;
pub mod upload;
pub mod uploader;

pub use uploader::{UploadRequest, Uploader};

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
    #[error("lock: {0}")]
    Lock(String),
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
