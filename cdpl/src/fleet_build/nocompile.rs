//! Never compile a kernel on the build machine: kernels come prebuilt from their binary cache, and when that cache lacks one the input is
//! not moved. This reads the output of `nix build --dry-run` and classifies the derivations that would be built locally.
//!
//! A derivation is a kernel when its name (the store path without hash and `.drv`) is `linux`, optionally followed by lowercase flavour
//! words (`linux-6.17.5`, `linux-6.17.5-modules`, `linux-cachyos-lto-6.17.5`). Names with the words headers, firmware, pam, doc, docs,
//! manual, man, man-pages, tools or rt-tests never count.

const MARKER: &str = "KERNEL_WOULD_COMPILE";

/// Derivation names (no hash, no `.drv`) listed under a "will be built" header.
fn built_names(dry_run: &str) -> Vec<&str> {
    let mut listing = false;
    let mut names = Vec::new();
    for line in dry_run.lines() {
        if line.contains("will be built:") {
            listing = true;
            continue;
        }
        if !line.starts_with(' ') && !line.is_empty() {
            listing = false;
        }
        let Some(path) = line.split_whitespace().next() else {
            continue;
        };
        if listing {
            if let Some(path) = path.strip_suffix(".drv") {
                let file = path.rsplit('/').next().unwrap_or(path);
                names.push(file.split_once('-').map_or(file, |(_, name)| name));
            }
        }
    }
    names
}

/// `linux(-[a-z][a-z0-9_]*)*-<digits>.<digits>` at the start of the name.
fn versioned_linux(name: &str) -> bool {
    let Some(mut rest) = name.strip_prefix("linux-") else {
        return false;
    };
    loop {
        if rest.starts_with(|c: char| c.is_ascii_digit()) {
            let after = rest.trim_start_matches(|c: char| c.is_ascii_digit());
            return after
                .strip_prefix('.')
                .is_some_and(|a| a.starts_with(|c: char| c.is_ascii_digit()));
        }
        let Some((word, next)) = rest.split_once('-') else {
            return false;
        };
        let flavour = word.starts_with(|c: char| c.is_ascii_lowercase())
            && word
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !flavour {
            return false;
        }
        rest = next;
    }
}

/// `linux(-[a-z0-9_]+)*-(headers|...)-` at the start of the name.
fn beside_a_kernel(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("linux-") else {
        return false;
    };
    let words: Vec<&str> = rest.split('-').collect();
    for (at, word) in words.iter().enumerate() {
        let followed = at + 1 < words.len();
        let pair = *word == "man" || *word == "rt";
        if followed
            && [
                "headers", "firmware", "pam", "doc", "docs", "manual", "man", "tools",
            ]
            .contains(word)
        {
            return true;
        }
        if pair && at + 2 < words.len() && ["pages", "tests"].contains(&words[at + 1]) {
            return true;
        }
        if word.is_empty()
            || !word
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return false;
        }
    }
    false
}

fn kernel(name: &str) -> bool {
    versioned_linux(name) && !beside_a_kernel(name)
}

/// `<k>-modules` and `<k>-modules-shrunk` are the module tree repacked (the initrd's closure of modules): allowed when the kernel `<k>`
/// itself would not be built, that is, it is fetched from the cache.
fn repack(name: &str, all: &[&str]) -> bool {
    name.strip_suffix("-modules-shrunk")
        .or_else(|| name.strip_suffix("-modules"))
        .is_some_and(|base| kernel(base) && !all.contains(&base))
}

/// The report lines of one dry run, and whether a kernel would be compiled.
pub fn report(dry_run: &str, label: &str, note: &mut dyn FnMut(&str)) -> bool {
    let all = built_names(dry_run);
    let (kernels, others): (Vec<&str>, Vec<&str>) =
        all.iter().partition(|n| !repack(n, &all) && kernel(n));
    note(&format!(
        "no-kernel-compile-guard[{label}]: {} non-kernel derivation(s) would be built locally",
        others.len()
    ));
    for name in others.iter().take(50) {
        note(&format!("  would build: {name}"));
    }
    if kernels.is_empty() {
        return false;
    }
    note(&format!(
        "{MARKER}[{label}]: {} kernel derivation(s) would be compiled locally; refusing to build",
        kernels.len()
    ));
    for name in &kernels {
        note(&format!("  kernel: {name}"));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(names: &[&str]) -> bool {
        let mut text = String::from("these 2 derivations will be built:\n");
        for name in names {
            text.push_str(&format!("  /nix/store/abc-{name}.drv\n"));
        }
        report(&text, "t", &mut |_| {})
    }

    /// Kernels are never compiled here: fail before anything is built.
    #[test]
    fn a_kernel_that_would_be_built_is_refused() {
        for name in [
            "linux-6.17.5",
            "linux-latest-6.17.5",
            "linux-cachyos-lto-6.17.5",
        ] {
            assert!(refused(&[name]), "{name}");
        }
    }

    #[test]
    fn what_only_sits_beside_a_kernel_is_not_one() {
        for name in [
            "linux-headers-6.17",
            "linux-firmware-20251011",
            "linux-pam-1.7.1",
            "linux-manual-6.17.5",
            "linux-man-pages-6.9",
            "linux-rt-tests-2.8",
            "cargo-package-x-1.0",
            "nixos-system-x",
        ] {
            assert!(!refused(&[name]), "{name}");
        }
    }

    /// The module-tree repack may be built when the kernel itself is fetched.
    #[test]
    fn a_module_repack_is_allowed_only_for_a_fetched_kernel() {
        assert!(!refused(&[
            "linux-6.17.5-modules",
            "linux-6.17.5-modules-shrunk"
        ]));
        assert!(refused(&["linux-6.17.5", "linux-6.17.5-modules-shrunk"]));
    }

    #[test]
    fn a_fetched_list_is_not_a_build_list() {
        let text = "these 1 paths will be fetched (1 MiB):\n  /nix/store/abc-linux-6.17.5.drv\n";
        assert!(!report(text, "t", &mut |_| {}));
    }
}
