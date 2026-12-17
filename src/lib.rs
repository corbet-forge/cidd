//! `cidd` delivers a published release to its target, proves it, records it and can roll it back.
//!
//! The crate is built as a library plus the `cidd` binary. The delivery logic works over small traits
//! ([`Store`], [`cloudflare::Provider`] and `cidf::http::Http`) so every test runs against fakes without a
//! network or a real worker.

pub mod checks;
pub mod cloudflare;
pub mod decl;
pub mod deliver;
pub mod journal;
pub mod release;
pub mod secret;
pub mod wrangler;

use cidf::http::{Http, Method, Request};
use secret::Secret;
use std::sync::Arc;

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
    #[error("wrangler: {0}")]
    Wrangler(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// The generic package registry operations `cidd` needs (the current `cidf` crate has no package helpers yet).
///
/// `package_get` returns the bytes of one file of a generic package; `package_put` stores or replaces it. The
/// production implementation speaks Forgejo's generic package API through `cidf`'s ureq-backed HTTP client; the
/// tests use an in-memory fake.
pub trait Store: Send + Sync {
    fn package_get(&self, owner: &str, package: &str, version: &str, file: &str)
        -> Result<Vec<u8>>;

    fn package_put(
        &self,
        owner: &str,
        package: &str,
        version: &str,
        file: &str,
        bytes: &[u8],
    ) -> Result<()>;
}

/// The real generic package registry, over `cidf::http::Http`.
pub struct HttpStore {
    base: String,
    token: Secret,
    http: Arc<dyn Http>,
}

impl HttpStore {
    pub fn new(base: impl Into<String>, token: Secret, http: Arc<dyn Http>) -> Self {
        Self {
            base: base.into().trim_end_matches('/').to_owned(),
            token,
            http,
        }
    }

    fn url(&self, owner: &str, package: &str, version: &str, file: &str) -> String {
        format!(
            "{}/api/packages/{}/generic/{}/{}/{}",
            self.base,
            cidf::url::encode_path(owner),
            cidf::url::encode_path(package),
            cidf::url::encode_path(version),
            cidf::url::encode_path(file)
        )
    }
}

impl Store for HttpStore {
    fn package_get(
        &self,
        owner: &str,
        package: &str,
        version: &str,
        file: &str,
    ) -> Result<Vec<u8>> {
        let request = Request::new(Method::Get, self.url(owner, package, version, file))
            .header("Authorization", format!("token {}", self.token.expose()));
        let answer = self.http.send(&request)?;
        if answer.status != 200 {
            return Err(Error::Store(format!(
                "GET {}/{}/{} answered HTTP {}: {}",
                package,
                version,
                file,
                answer.status,
                answer.excerpt()
            )));
        }
        Ok(answer.body)
    }

    fn package_put(
        &self,
        owner: &str,
        package: &str,
        version: &str,
        file: &str,
        bytes: &[u8],
    ) -> Result<()> {
        let request = Request::new(Method::Put, self.url(owner, package, version, file))
            .header("Authorization", format!("token {}", self.token.expose()))
            .header("Content-Type", "application/octet-stream");
        let mut request = request;
        request.body = Some(bytes.to_vec());
        let answer = self.http.send(&request)?;
        if !matches!(answer.status, 200 | 201 | 204) {
            return Err(Error::Store(format!(
                "PUT {}/{}/{} answered HTTP {}: {}",
                package,
                version,
                file,
                answer.status,
                answer.excerpt()
            )));
        }
        Ok(())
    }
}
