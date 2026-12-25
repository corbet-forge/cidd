//! A secret held in memory. Its `Debug` and `Display` always print `[redacted]`.
//!
//! File and environment reading is delegated to the shared `cfrgl::leaf` reader in
//! [`cfrgl::leaf::Mode::ModeChecked`]: one trailing newline (then one `\r`) is removed, and a file
//! accessible by group or others is refused.

use crate::{Error, Result};
use std::fmt;
use std::path::Path;

/// Test and development fallback only: the Cloudflare API token as an environment variable, used when no
/// credentials directory is given. A delivery unit reads it from [`CLOUDFLARE_TOKEN_FILE`].
pub const CLOUDFLARE_TOKEN_VAR: &str = "CIDD_CLOUDFLARE_TOKEN";
/// Test and development fallback only: the forge token as an environment variable.
pub const FORGE_TOKEN_VAR: &str = "CIDD_FORGE_TOKEN";
/// Test and development fallback only: the package-write token as an environment variable.
pub const PACKAGE_TOKEN_VAR: &str = "CIDD_PACKAGE_TOKEN";
/// The credentials directory a systemd unit provides (`LoadCredential=`, `ImportCredential=`).
pub const CREDENTIALS_DIRECTORY_VAR: &str = cfrgl::leaf::CREDENTIALS_DIRECTORY_VAR;
/// The Cloudflare API token, a file of the credentials directory.
pub const CLOUDFLARE_TOKEN_FILE: &str = cfrgl::leaf::names::CLOUDFLARE_TOKEN;
/// The forge token that reads the repository and the release and sets commit statuses.
pub const FORGE_TOKEN_FILE: &str = cfrgl::leaf::names::FORGE_TOKEN;
/// The forge token that may write generic packages (the journal). When absent, the forge token is used.
pub const PACKAGE_TOKEN_FILE: &str = cfrgl::leaf::names::PACKAGE_TOKEN;
/// The SSH command (read-only fetch key, pinned host keys) that `ccid`'s job runtime sets for the job.
pub const SSH_COMMAND_VAR: &str = "GIT_SSH_COMMAND";

/// A credential value. It is never printed through `Debug`, `Display` or serialization.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(cfrgl::leaf::Secret);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(cfrgl::leaf::Secret::new(value))
    }

    pub fn expose(&self) -> &str {
        self.0.expose()
    }

    /// Read a credential file. The file must not be readable or writable by group or others, and one trailing
    /// newline is removed.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let Some(file_name) = path.file_name() else {
            return Err(Error::Secret(format!(
                "credential {} is not a regular file",
                path.display()
            )));
        };
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        cfrgl::leaf::Directory::in_dir(parent)
            .read(&file_name.to_string_lossy(), cfrgl::leaf::Mode::ModeChecked)
            .map(Self)
            .map_err(|e| Error::Secret(e.to_string()))
    }

    /// Read a credential from the environment variable `name`. An unset, empty or non-UTF-8 variable is refused;
    /// the error names the variable, never its value.
    pub fn from_env(name: &str) -> Result<Self> {
        cfrgl::leaf::secret_from_env(name)
            .map(Self)
            .map_err(|e| Error::Secret(e.to_string()))
    }

    /// Replace every occurrence of the secret in `text` with `[redacted]`.
    pub fn redact(&self, text: &str) -> String {
        self.0.redact(text)
    }
}

/// Which credential of a delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Credential {
    Cloudflare,
    Forge,
    Package,
}

impl Credential {
    fn file(self) -> &'static str {
        match self {
            Credential::Cloudflare => CLOUDFLARE_TOKEN_FILE,
            Credential::Forge => FORGE_TOKEN_FILE,
            Credential::Package => PACKAGE_TOKEN_FILE,
        }
    }

    fn variable(self) -> &'static str {
        match self {
            Credential::Cloudflare => CLOUDFLARE_TOKEN_VAR,
            Credential::Forge => FORGE_TOKEN_VAR,
            Credential::Package => PACKAGE_TOKEN_VAR,
        }
    }
}

/// Where the credentials of a delivery are read from, and only when asked: nothing is read when the source is
/// built, so a token that a gate never reaches is never opened.
///
/// A delivery unit has a credentials directory (`$CREDENTIALS_DIRECTORY`, or `--credentials-dir`): each credential
/// is the file of that directory named for it, which must not be accessible to group or others. Without a
/// directory the environment variables are used; that is for tests and development only. With a directory a
/// missing file is an error: there is no fallback to the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenSource {
    Directory(std::path::PathBuf),
    Environment,
}

impl TokenSource {
    /// The directory given, else `$CREDENTIALS_DIRECTORY`, else the environment.
    pub fn resolve(directory: Option<std::path::PathBuf>) -> Self {
        match cfrgl::leaf::Directory::resolve(directory.as_deref()) {
            Ok(dir) => TokenSource::Directory(dir.as_path().to_path_buf()),
            Err(_) => TokenSource::Environment,
        }
    }

    /// Open one credential now.
    pub fn open(&self, credential: Credential) -> Result<Secret> {
        match self {
            TokenSource::Directory(directory) => cfrgl::leaf::Directory::in_dir(directory)
                .read(credential.file(), cfrgl::leaf::Mode::ModeChecked)
                .map(Secret)
                .map_err(|e| Error::Secret(e.to_string())),
            TokenSource::Environment => Secret::from_env(credential.variable()),
        }
    }

    /// Open the package-write credential: the forge credential when the unit has no separate one.
    pub fn open_package(&self) -> Result<Secret> {
        match self {
            TokenSource::Directory(directory) => {
                match cfrgl::leaf::Directory::in_dir(directory)
                    .read(PACKAGE_TOKEN_FILE, cfrgl::leaf::Mode::ModeChecked)
                {
                    Ok(secret) => Ok(Secret(secret)),
                    // Fall back to the forge token only when the file is absent: a file that is there but cannot be
                    // read or is too open is an error, not a reason to use another credential.
                    Err(cfrgl::leaf::ReadError::Absent { .. }) => self.open(Credential::Forge),
                    Err(err) => Err(Error::Secret(err.to_string())),
                }
            }
            TokenSource::Environment => match std::env::var_os(PACKAGE_TOKEN_VAR) {
                Some(_) => Secret::from_env(PACKAGE_TOKEN_VAR),
                None => self.open(Credential::Forge),
            },
        }
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn write_credential(dir: &Path, name: &str, text: &[u8], mode: u32) -> std::path::PathBuf {
        let path = dir.join(name);
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn debug_and_display_are_redacted() {
        let s = Secret::new("super-secret-value");
        assert_eq!(format!("{s:?}"), "[redacted]");
        assert_eq!(format!("{s}"), "[redacted]");
    }

    #[test]
    fn delivered_file_and_directory_names() {
        assert_eq!(CLOUDFLARE_TOKEN_FILE, "cloudflare-token");
        assert_eq!(FORGE_TOKEN_FILE, "forge-token");
        assert_eq!(PACKAGE_TOKEN_FILE, "package-token");
        assert_eq!(CREDENTIALS_DIRECTORY_VAR, "CREDENTIALS_DIRECTORY");
    }

    #[test]
    fn refuses_group_or_world_readable_file() {
        let dir = tempfile::tempdir().unwrap();
        for loose in [0o644, 0o640, 0o604] {
            let path = write_credential(dir.path(), "credential", b"token-value\n", loose);
            let err = Secret::from_file(&path).unwrap_err().to_string();
            assert!(err.contains("group or others"), "mode {loose:o}: {err}");
            assert!(!err.contains("token-value"), "mode {loose:o}: {err}");
        }
    }

    #[test]
    fn reads_private_file_and_trims_one_newline() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_credential(dir.path(), "credential", b"token-value\n", 0o600);
        assert_eq!(Secret::from_file(&path).unwrap().expose(), "token-value");
        let path = write_credential(dir.path(), "credential", b"token-value\r\n", 0o600);
        assert_eq!(Secret::from_file(&path).unwrap().expose(), "token-value");
        let path = write_credential(dir.path(), "credential", b"token-value\n\n", 0o600);
        assert_eq!(Secret::from_file(&path).unwrap().expose(), "token-value\n");
        let path = write_credential(dir.path(), "credential", b"token-value\n", 0o400);
        assert_eq!(Secret::from_file(&path).unwrap().expose(), "token-value");
    }

    #[test]
    fn refuses_empty_or_newline_only_file() {
        let dir = tempfile::tempdir().unwrap();
        for text in [&b""[..], b"\n"] {
            let path = write_credential(dir.path(), "credential", text, 0o600);
            let err = Secret::from_file(&path).unwrap_err().to_string();
            assert!(err.contains("empty"), "{err}");
        }
    }

    #[test]
    fn from_env_on_an_unset_variable_names_the_variable_never_a_value() {
        let err = Secret::from_env("CIDD_TEST_UNSET_SECRET_VAR")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("CIDD_TEST_UNSET_SECRET_VAR") && err.contains("not set"),
            "{err}"
        );
    }

    #[test]
    fn a_package_token_that_is_there_but_too_open_is_an_error_not_a_fallback() {
        let dir = tempfile::tempdir().unwrap();
        write_credential(dir.path(), "forge-token", b"forge\n", 0o600);
        write_credential(dir.path(), "package-token", b"package\n", 0o600);
        let source = TokenSource::Directory(dir.path().to_path_buf());
        assert_eq!(source.open_package().unwrap().expose(), "package");
        write_credential(dir.path(), "package-token", b"package\n", 0o644);
        assert!(source.open_package().is_err());
        write_credential(dir.path(), "package-token", b"", 0o600);
        assert!(source.open_package().is_err());
        fs::remove_file(dir.path().join("package-token")).unwrap();
        assert_eq!(source.open_package().unwrap().expose(), "forge");
    }
}
