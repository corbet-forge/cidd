//! The upload boundary. `cidd` hands the uploader only permitted, verified data; the real Cloudflare API
//! uploader is integrated separately.

use crate::upload::Binding;
use crate::Result;
use serde_json::Value;
use std::path::PathBuf;

/// Everything one version upload needs. Binding data comes from [`crate::permit::permitted_bindings`].
#[derive(Debug, Clone, PartialEq)]
pub struct UploadRequest {
    pub account: String,
    pub worker: String,
    pub dir: PathBuf,
    pub main: Option<String>,
    pub compatibility_date: Option<String>,
    pub compatibility_flags: Vec<String>,
    pub bindings: Vec<Binding>,
    /// `metadata.assets.config`: only html_handling, not_found_handling and run_worker_first.
    pub assets_config: Option<Value>,
    pub tag: String,
    pub message: String,
}

/// Upload one version of a Worker and return its version id.
pub trait Uploader {
    fn upload(&self, req: &UploadRequest) -> Result<String>;
}

/// Uploads through Cloudflare's API (`crate::upload`). The token is opened from the credentials at the moment of
/// the upload, never before.
pub struct ApiUploader {
    pub http: std::sync::Arc<dyn cidf::http::Http>,
    pub tokens: crate::secret::TokenSource,
}

impl Uploader for ApiUploader {
    fn upload(&self, req: &UploadRequest) -> Result<String> {
        let token = self.tokens.open(crate::secret::Credential::Cloudflare)?;
        let date = req.compatibility_date.as_deref().ok_or_else(|| {
            crate::Error::Uploader("the release has no compatibility_date".into())
        })?;
        let main = req
            .main
            .as_deref()
            .map(|path| path.strip_prefix("worker/").unwrap_or(path));
        crate::upload::upload_version(
            self.http.as_ref(),
            &token,
            &crate::upload::VersionUpload {
                account: &req.account,
                script: &req.worker,
                dir: &req.dir,
                main_module: main,
                compatibility_date: date,
                compatibility_flags: &req.compatibility_flags,
                bindings: &req.bindings,
                assets_config: req.assets_config.clone(),
                tag: &req.tag,
                message: &req.message,
            },
        )
    }
}

/// The version message: the full commit, a space, and the run truncated so the whole message is at most 100
/// characters.
pub fn version_message(commit: &str, run: &str) -> String {
    const LIMIT: usize = 100;
    let used = commit.chars().count() + 1;
    let run: String = run.chars().take(LIMIT.saturating_sub(used)).collect();
    format!("{commit} {run}")
}

/// The version tag: the first 12 characters of the commit.
pub fn version_tag(commit: &str) -> String {
    commit.chars().take(12).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_message_keeps_the_full_commit_and_is_at_most_100_characters() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let message = version_message(commit, &"x".repeat(80));
        assert_eq!(message.chars().count(), 100);
        assert!(message.starts_with(&format!("{commit} ")));
        assert_eq!(&message[41..], &"x".repeat(59));
        assert_eq!(
            version_message(commit, "run-42"),
            format!("{commit} run-42")
        );
        assert_eq!(version_tag(commit), &commit[..12]);
    }
}
