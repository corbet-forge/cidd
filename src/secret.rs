//! A secret held in memory. Its `Debug` and `Display` always print `[redacted]`.

use crate::{Error, Result};
use std::fmt;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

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

    /// Replace every occurrence of the secret in `text` with `[redacted]`.
    pub fn redact(&self, text: &str) -> String {
        if self.0.is_empty() {
            text.to_owned()
        } else {
            text.replace(&self.0, "[redacted]")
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
}
