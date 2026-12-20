//! A secret held in memory. Its `Debug` and `Display` always print `[redacted]`.

use crate::{Error, Result};
use std::fmt;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Test and development fallback only: the Cloudflare API token as an environment variable, used when no
/// credentials directory is given. A delivery unit reads it from [`CLOUDFLARE_TOKEN_FILE`].
pub const CLOUDFLARE_TOKEN_VAR: &str = "CIDD_CLOUDFLARE_TOKEN";
/// Test and development fallback only: the forge token as an environment variable.
pub const FORGE_TOKEN_VAR: &str = "CIDD_FORGE_TOKEN";
/// Test and development fallback only: the package-write token as an environment variable.
pub const PACKAGE_TOKEN_VAR: &str = "CIDD_PACKAGE_TOKEN";
/// The credentials directory a systemd unit provides (`LoadCredential=`, `ImportCredential=`).
pub const CREDENTIALS_DIRECTORY_VAR: &str = "CREDENTIALS_DIRECTORY";
/// The Cloudflare API token, a file of the credentials directory.
pub const CLOUDFLARE_TOKEN_FILE: &str = "cloudflare-token";
/// The forge token that reads the repository and the release and sets commit statuses.
pub const FORGE_TOKEN_FILE: &str = "forge-token";
/// The forge token that may write generic packages (the journal). When absent, the forge token is used.
pub const PACKAGE_TOKEN_FILE: &str = "package-token";
/// The SSH command (read-only fetch key, pinned host keys) that `ccid`'s job runtime sets for the job.
pub const SSH_COMMAND_VAR: &str = "GIT_SSH_COMMAND";

/// A credential value. It is never printed through `Debug`, `Display` or serialization.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Read a credential file. The file must not be readable or writable by group or others, and one trailing
    /// newline is removed.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let meta = fs::metadata(path).map_err(|e| {
            Error::Secret(format!("cannot read credential {}: {e}", path.display()))
        })?;
        if !meta.is_file() {
            return Err(Error::Secret(format!(
                "credential {} is not a regular file",
                path.display()
            )));
        }
        let mode = meta.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(Error::Secret(format!(
                "credential {} is accessible by group or others (mode {:o})",
                path.display(),
                mode & 0o777
            )));
        }
        let bytes = fs::read(path).map_err(|e| {
            Error::Secret(format!("cannot read credential {}: {e}", path.display()))
        })?;
        let text = String::from_utf8(bytes)
            .map_err(|_| Error::Secret(format!("credential {} is not UTF-8", path.display())))?;
        let trimmed = text.strip_suffix('\n').unwrap_or(&text);
        let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
        if trimmed.is_empty() {
            return Err(Error::Secret(format!(
                "credential {} is empty",
                path.display()
            )));
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Read a credential from the environment variable `name`. An unset, empty or non-UTF-8 variable is refused;
    /// the error names the variable, never its value.
    pub fn from_env(name: &str) -> Result<Self> {
        Self::from_env_value(name, std::env::var_os(name))
    }

    fn from_env_value(name: &str, value: Option<std::ffi::OsString>) -> Result<Self> {
        let Some(value) = value else {
            return Err(Error::Secret(format!(
                "the environment variable {name} is not set"
            )));
        };
        let text = value
            .into_string()
            .map_err(|_| Error::Secret(format!("the environment variable {name} is not UTF-8")))?;
        let trimmed = text.trim_end_matches(['\n', '\r']);
        if trimmed.is_empty() {
            return Err(Error::Secret(format!(
                "the environment variable {name} is empty"
            )));
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Replace every occurrence of the secret in `text` with `[redacted]`.
    pub fn redact(&self, text: &str) -> String {
        if self.0.is_empty() {
            text.to_owned()
        } else {
            text.replace(&self.0, "[redacted]")
        }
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
        match directory.or_else(|| {
            std::env::var_os(CREDENTIALS_DIRECTORY_VAR)
                .filter(|value| !value.is_empty())
                .map(std::path::PathBuf::from)
        }) {
            Some(directory) => TokenSource::Directory(directory),
            None => TokenSource::Environment,
        }
    }

    /// Open one credential now.
    pub fn open(&self, credential: Credential) -> Result<Secret> {
        match self {
            TokenSource::Directory(directory) => {
                Secret::from_file(directory.join(credential.file()))
            }
            TokenSource::Environment => Secret::from_env(credential.variable()),
        }
    }

    /// Open the package-write credential: the forge credential when the unit has no separate one.
    pub fn open_package(&self) -> Result<Secret> {
        match self {
            TokenSource::Directory(directory) => {
                let path = directory.join(PACKAGE_TOKEN_FILE);
                // Fall back to the forge token only when the file is absent: a file that is there but cannot be
                // read or is too open is an error, not a reason to use another credential.
                match fs::symlink_metadata(&path) {
                    Ok(_) => Secret::from_file(path),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        self.open(Credential::Forge)
                    }
                    Err(e) => Err(Error::Secret(format!(
                        "cannot read credential {}: {e}",
                        path.display()
                    ))),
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
    use std::io::Write;

    #[test]
    fn debug_and_display_are_redacted() {
        let s = Secret::new("super-secret-value");
        assert_eq!(format!("{s:?}"), "[redacted]");
        assert_eq!(format!("{s}"), "[redacted]");
    }

    #[test]
    fn refuses_group_or_world_readable_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credential");
        let mut f = fs::File::create(&path).unwrap();
        f.write_all(b"token\n").unwrap();
        f.flush().unwrap();
        drop(f);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let err = Secret::from_file(&path).unwrap_err().to_string();
        assert!(err.contains("group or others"), "{err}");
        assert!(!err.contains("token"));
    }

    #[test]
    fn reads_private_file_and_trims_one_newline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credential");
        fs::write(&path, b"token-value\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let s = Secret::from_file(&path).unwrap();
        assert_eq!(s.expose(), "token-value");
    }

    #[test]
    fn environment_value_is_read_and_refused_without_naming_a_value() {
        let ok = Secret::from_env_value("CIDD_X", Some("token-value\n".into())).unwrap();
        assert_eq!(ok.expose(), "token-value");
        let unset = Secret::from_env_value("CIDD_X", None)
            .unwrap_err()
            .to_string();
        assert!(
            unset.contains("CIDD_X") && unset.contains("not set"),
            "{unset}"
        );
        let empty = Secret::from_env_value("CIDD_X", Some("\n".into()))
            .unwrap_err()
            .to_string();
        assert!(empty.contains("empty"), "{empty}");
    }

    #[test]
    fn a_package_token_that_is_there_but_too_open_is_an_error_not_a_fallback() {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [("forge-token", "forge\n"), ("package-token", "package\n")] {
            let path = dir.path().join(name);
            fs::write(&path, text).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let source = TokenSource::Directory(dir.path().to_path_buf());
        assert_eq!(source.open_package().unwrap().expose(), "package");
        fs::set_permissions(
            dir.path().join("package-token"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(source.open_package().is_err());
        fs::remove_file(dir.path().join("package-token")).unwrap();
        assert_eq!(source.open_package().unwrap().expose(), "forge");
    }
}
