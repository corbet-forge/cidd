//! The spool source: a local directory the build unit wrote and the delivery unit only reads.
//!
//! Delivery by a pair of host units: a build unit without any credential re-checks the gates, builds into a spool
//! only it can write; the delivery unit holds the provider token, checks the gates again, never runs repository
//! code, and runs `cidd` on the build unit's output. This is the strictest source: no job token can touch what is
//! delivered.
//!
//! The directory holds `release.json`, `SHA256SUMS` and `bundle.tar.gz` for exactly one commit and program. `cidd`
//! reads it and never writes there. It refuses a spool that anybody but the build unit's account or root can
//! change: every node must be owned by root or by the build unit's account and not writable by group or others, a
//! symlink is refused anywhere on the path, and a file must have exactly one link.

use crate::release::{ReleaseSource, MAX_ASSET_DOWNLOAD};
use crate::{Error, Result};
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Where the spool is and whose account built it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpoolConfig {
    /// An absolute path without a symlink.
    pub dir: PathBuf,
    /// The numeric uid of the build unit's account; root's files are accepted as well.
    pub owner: u32,
    /// Further uids accepted as owners of the directories ABOVE the spool, for a host where root is not uid 0
    /// (a user namespace or a container). Empty on a normal host.
    pub ancestors_also_owned_by: Vec<u32>,
}

/// The numeric uid for `spec`: a number, or an account name read from `/etc/passwd`.
pub fn resolve_owner(spec: &str) -> Result<u32> {
    if let Ok(uid) = spec.parse::<u32>() {
        return Ok(uid);
    }
    let passwd = fs::read_to_string("/etc/passwd").map_err(|e| {
        Error::Input(format!(
            "cannot read /etc/passwd to find the account {spec:?}: {e}"
        ))
    })?;
    owner_from_passwd(&passwd, spec).ok_or_else(|| {
        Error::Input(format!(
            "the build unit's account {spec:?} is not in /etc/passwd"
        ))
    })
}

fn owner_from_passwd(passwd: &str, name: &str) -> Option<u32> {
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        (fields.next()? == name).then(|| fields.nth(1)?.parse().ok())?
    })
}

/// A validated spool directory.
pub struct SpoolSource {
    dir: PathBuf,
    owner: u32,
}

impl SpoolSource {
    /// Check the directory and every directory above it, once.
    pub fn open(config: &SpoolConfig) -> Result<Self> {
        let dir = &config.dir;
        if !dir.is_absolute() {
            return Err(refused(format!(
                "the spool path {} is not absolute",
                dir.display()
            )));
        }
        let mut first = true;
        for ancestor in dir.ancestors() {
            if ancestor.as_os_str().is_empty() {
                continue;
            }
            let meta = fs::symlink_metadata(ancestor)
                .map_err(|e| refused(format!("cannot read {}: {e}", ancestor.display())))?;
            if meta.file_type().is_symlink() {
                return Err(refused(format!(
                    "{} is a symlink; give the spool's real path",
                    ancestor.display()
                )));
            }
            if !meta.is_dir() {
                return Err(refused(format!(
                    "{} is not a directory",
                    ancestor.display()
                )));
            }
            let trusted_above = !first && config.ancestors_also_owned_by.contains(&meta.uid());
            if meta.uid() != 0 && meta.uid() != config.owner && !trusted_above {
                return Err(refused(format!(
                    "{} is owned by uid {}, not by root or the build unit's account (uid {})",
                    ancestor.display(),
                    meta.uid(),
                    config.owner
                )));
            }
            // A directory above the spool may be sticky and world-writable (/tmp): nobody else can replace
            // an entry that is not theirs. The spool itself may not be writable by others at all.
            let sticky = meta.mode() & 0o1000 != 0;
            if meta.mode() & 0o022 != 0 && (first || !sticky) {
                return Err(refused(format!(
                    "{} is writable by group or others (mode {:o})",
                    ancestor.display(),
                    meta.mode() & 0o7777
                )));
            }
            first = false;
        }
        Ok(Self {
            dir: dir.clone(),
            owner: config.owner,
        })
    }
}

fn refused(detail: String) -> Error {
    Error::Store(format!("the spool is refused: {detail}"))
}

impl ReleaseSource for SpoolSource {
    fn get(&self, file: &str) -> Result<Vec<u8>> {
        if !matches!(file, "release.json" | "SHA256SUMS" | "bundle.tar.gz") {
            return Err(Error::Store(format!("the spool has no file named {file}")));
        }
        let path = self.dir.join(file);
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| refused(format!("cannot read {}: {e}", path.display())))?;
        self.check_file(&path, &meta)?;
        let mut opened = fs::File::open(&path)
            .map_err(|e| refused(format!("cannot open {}: {e}", path.display())))?;
        // The file that was checked is the file that is read: a swap in between changes the inode.
        let again = opened
            .metadata()
            .map_err(|e| refused(format!("cannot read {}: {e}", path.display())))?;
        if (again.dev(), again.ino()) != (meta.dev(), meta.ino()) {
            return Err(refused(format!(
                "{} changed while it was opened",
                path.display()
            )));
        }
        self.check_file(&path, &again)?;
        let mut bytes = Vec::new();
        (&mut opened)
            .take(MAX_ASSET_DOWNLOAD + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| refused(format!("cannot read {}: {e}", path.display())))?;
        if bytes.len() as u64 > MAX_ASSET_DOWNLOAD {
            return Err(refused(format!(
                "{} is larger than {MAX_ASSET_DOWNLOAD} bytes",
                path.display()
            )));
        }
        Ok(bytes)
    }
}

impl SpoolSource {
    fn check_file(&self, path: &Path, meta: &fs::Metadata) -> Result<()> {
        if meta.file_type().is_symlink() {
            return Err(refused(format!("{} is a symlink", path.display())));
        }
        if !meta.is_file() {
            return Err(refused(format!("{} is not a regular file", path.display())));
        }
        if meta.uid() != 0 && meta.uid() != self.owner {
            return Err(refused(format!(
                "{} is owned by uid {}, not by root or the build unit's account (uid {})",
                path.display(),
                meta.uid(),
                self.owner
            )));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(refused(format!(
                "{} is writable by group or others (mode {:o})",
                path.display(),
                meta.mode() & 0o7777
            )));
        }
        if meta.nlink() != 1 {
            return Err(refused(format!(
                "{} has {} links; a spool file has one",
                path.display(),
                meta.nlink()
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn me() -> u32 {
        fs::metadata("/proc/self").unwrap().uid()
    }

    fn spool() -> (tempfile::TempDir, SpoolConfig) {
        // Under /tmp: root-owned and sticky, so the ancestors are acceptable.
        let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755)).unwrap();
        for (name, text) in [
            ("release.json", "{}"),
            ("SHA256SUMS", "sums"),
            ("bundle.tar.gz", "bundle"),
        ] {
            let path = root.path().join(name);
            fs::write(&path, text).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        }
        let config = SpoolConfig {
            dir: root.path().to_path_buf(),
            owner: me(),
            // In a container root may be mapped to another uid: /tmp is trusted by whoever owns it here.
            ancestors_also_owned_by: vec![fs::metadata("/tmp").unwrap().uid()],
        };
        (root, config)
    }

    #[test]
    fn a_spool_the_build_unit_owns_is_read() {
        let (_root, config) = spool();
        let source = SpoolSource::open(&config).unwrap();
        assert_eq!(source.get("SHA256SUMS").unwrap(), b"sums");
        assert_eq!(source.get("bundle.tar.gz").unwrap(), b"bundle");
        assert!(source.get("other").is_err());
    }

    #[test]
    fn nothing_is_written_to_the_spool() {
        let (root, config) = spool();
        let before: Vec<_> = fs::read_dir(root.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        let source = SpoolSource::open(&config).unwrap();
        for file in ["release.json", "SHA256SUMS", "bundle.tar.gz"] {
            source.get(file).unwrap();
        }
        let mut after: Vec<_> = fs::read_dir(root.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        let mut before = before;
        before.sort();
        after.sort();
        assert_eq!(before, after);
    }

    #[test]
    fn a_file_writable_by_group_or_others_is_refused() {
        for mode in [0o664, 0o646, 0o666] {
            let (root, config) = spool();
            fs::set_permissions(
                root.path().join("bundle.tar.gz"),
                fs::Permissions::from_mode(mode),
            )
            .unwrap();
            let source = SpoolSource::open(&config).unwrap();
            let err = source.get("bundle.tar.gz").unwrap_err().to_string();
            assert!(
                err.contains("writable by group or others"),
                "{mode:o}: {err}"
            );
            // The others are still read.
            assert!(source.get("SHA256SUMS").is_ok());
        }
    }

    #[test]
    fn a_directory_writable_by_group_or_others_is_refused() {
        for mode in [0o775, 0o757, 0o777, 0o1777] {
            let (root, config) = spool();
            fs::set_permissions(root.path(), fs::Permissions::from_mode(mode)).unwrap();
            let err = SpoolSource::open(&config).err().unwrap().to_string();
            assert!(
                err.contains("writable by group or others"),
                "{mode:o}: {err}"
            );
        }
    }

    #[test]
    fn a_symlink_is_refused_as_a_file_and_on_the_path() {
        let (root, config) = spool();
        let outside = root.path().join("real");
        fs::write(&outside, "elsewhere").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o644)).unwrap();
        fs::remove_file(root.path().join("release.json")).unwrap();
        symlink(&outside, root.path().join("release.json")).unwrap();
        let source = SpoolSource::open(&config).unwrap();
        let err = source.get("release.json").unwrap_err().to_string();
        assert!(err.contains("symlink"), "{err}");

        let (root, config) = spool();
        let link = root.path().with_extension("link");
        symlink(root.path(), &link).unwrap();
        let via = SpoolConfig {
            dir: link.clone(),
            ..config.clone()
        };
        let err = SpoolSource::open(&via).err().unwrap().to_string();
        assert!(err.contains("symlink"), "{err}");
        let _ = fs::remove_file(link);
    }

    #[test]
    fn a_file_with_two_links_is_refused() {
        let (root, config) = spool();
        fs::hard_link(
            root.path().join("SHA256SUMS"),
            root.path().join("SHA256SUMS.again"),
        )
        .unwrap();
        let source = SpoolSource::open(&config).unwrap();
        let err = source.get("SHA256SUMS").unwrap_err().to_string();
        assert!(err.contains("2 links"), "{err}");
    }

    #[test]
    fn a_spool_of_another_account_is_refused() {
        if me() == 0 {
            return; // root owns everything root may read: the case cannot arise
        }
        let (_root, mut config) = spool();
        config.owner = me() + 1;
        let err = SpoolSource::open(&config).err().unwrap().to_string();
        assert!(
            err.contains("not by root or the build unit's account"),
            "{err}"
        );
    }

    #[test]
    fn a_missing_file_and_a_relative_path_are_refused() {
        let (root, config) = spool();
        fs::remove_file(root.path().join("bundle.tar.gz")).unwrap();
        let source = SpoolSource::open(&config).unwrap();
        assert!(source.get("bundle.tar.gz").is_err());
        let relative = SpoolConfig {
            dir: PathBuf::from("spool"),
            ..config.clone()
        };
        assert!(SpoolSource::open(&relative).is_err());
    }

    #[test]
    fn the_owner_is_a_number_or_an_account_of_passwd() {
        assert_eq!(resolve_owner("1234").unwrap(), 1234);
        let passwd = "root:x:0:0::/root:/bin/sh\nbuild:x:991:991::/var/lib/build:/sbin/nologin\n";
        assert_eq!(owner_from_passwd(passwd, "build"), Some(991));
        assert_eq!(owner_from_passwd(passwd, "root"), Some(0));
        assert_eq!(owner_from_passwd(passwd, "nobody"), None);
    }
    #[test]
    fn what_cidr_worker_build_writes_passes_every_spool_check() {
        // The release of `cidr::fixture` is built by the real `cidr worker build` code, into a directory the build
        // unit would own: this is the shared fixture that `cidr`'s own suite checks from the writer's side.
        let root = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let dir = root.path().join("spool");
        cidr::fixture::build_into(&dir).unwrap();
        let config = SpoolConfig {
            dir: dir.clone(),
            owner: me(),
            ancestors_also_owned_by: vec![fs::metadata("/tmp").unwrap().uid()],
        };
        let source = SpoolSource::open(&config).unwrap();
        let sums = String::from_utf8(source.get("SHA256SUMS").unwrap()).unwrap();
        let release = source.get("release.json").unwrap();
        let bundle = source.get("bundle.tar.gz").unwrap();
        assert_eq!(
            sums,
            format!(
                "{}  bundle.tar.gz\n{}  release.json\n",
                crate::release::sha256_hex(&bundle),
                crate::release::sha256_hex(&release)
            )
        );
        // Nothing but the three files is there.
        let mut names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["SHA256SUMS", "bundle.tar.gz", "release.json"]);
    }
}
