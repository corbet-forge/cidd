//! The declaration `.ci/delivery.toml` read from the forge at the commit. It only says what the
//! product owns; where and how to release is in the operator's permit.

use crate::{Error, Result};
use serde::Deserialize;
use std::collections::HashSet;

pub const DEFAULT_IDENTITY: &str = "/__release.txt";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declaration {
    pub schema: u32,
    pub targets: Vec<Target>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub name: String,
    pub driver: String,
    pub program: String,
    pub identity: String,
    pub checks: Vec<Check>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub url: String,
    pub expect: u16,
    pub contains: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDocument {
    schema: u32,
    #[serde(rename = "target", default)]
    targets: Vec<RawTarget>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTarget {
    name: String,
    driver: String,
    program: String,
    #[serde(default)]
    identity: Option<String>,
    #[serde(rename = "check", default)]
    checks: Vec<RawCheck>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCheck {
    url: String,
    expect: u16,
    #[serde(default)]
    contains: Option<String>,
}

impl Declaration {
    /// Parse and validate strictly: any problem is an error (all problems, one per line).
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let (declaration, problems) = parse_document(bytes).map_err(Error::Declaration)?;
        if !problems.is_empty() {
            return Err(Error::Declaration(problems.join("; ")));
        }
        Ok(declaration)
    }

    /// Parse and validate, collecting every problem found (for `cidd check`).
    ///
    /// A declaration with per-target problems is still returned alongside the problem lines, so callers can keep
    /// checking its targets. Only a fatal error (not UTF-8, invalid TOML, unknown keys, unsupported schema) is `Err`.
    pub fn parse_collecting(bytes: &[u8]) -> std::result::Result<(Self, Vec<String>), String> {
        parse_document(bytes)
    }

    pub fn target(&self, name: &str) -> Result<&Target> {
        self.targets
            .iter()
            .find(|t| t.name == name)
            .ok_or_else(|| Error::Declaration(format!("target {name:?} is not declared")))
    }
}

fn parse_document(bytes: &[u8]) -> std::result::Result<(Declaration, Vec<String>), String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "delivery.toml is not UTF-8".to_owned())?;
    let raw: RawDocument =
        toml::from_str(text).map_err(|e| format!("delivery.toml does not parse: {e}"))?;
    if raw.schema != 1 {
        return Err(format!(
            "unsupported delivery.toml schema {} (only 1 is supported)",
            raw.schema
        ));
    }
    let mut names = HashSet::new();
    let mut problems = Vec::new();
    let mut targets = Vec::with_capacity(raw.targets.len());
    for target in raw.targets {
        if !is_name(&target.name) {
            problems.push(format!(
                "target name {:?} must match [a-z0-9-]+",
                target.name
            ));
        }
        if !names.insert(target.name.clone()) {
            problems.push(format!("duplicate target name {:?}", target.name));
        }
        for (label, value) in [("driver", &target.driver), ("program", &target.program)] {
            if !is_name(value) {
                problems.push(format!(
                    "target {}: {} {:?} must match [a-z0-9-]+",
                    target.name, label, value
                ));
            }
        }
        let identity = target
            .identity
            .unwrap_or_else(|| DEFAULT_IDENTITY.to_owned());
        if !is_identity_path(&identity) {
            problems.push(format!(
                "target {}: identity {:?} must be an absolute path without whitespace or a host",
                target.name, identity
            ));
        }
        if target.checks.is_empty() {
            problems.push(format!(
                "target {}: at least one [[target.check]] is required",
                target.name
            ));
        }
        let mut checks = Vec::with_capacity(target.checks.len());
        for check in target.checks {
            if !is_https_url(&check.url) {
                problems.push(format!(
                    "target {}: check url {:?} must be an https URL",
                    target.name, check.url
                ));
            }
            checks.push(Check {
                url: check.url,
                expect: check.expect,
                contains: check.contains,
            });
        }
        targets.push(Target {
            name: target.name,
            driver: target.driver,
            program: target.program,
            identity,
            checks,
        });
    }
    Ok((
        Declaration {
            schema: raw.schema,
            targets,
        },
        problems,
    ))
}

pub fn is_name(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn is_identity_path(value: &str) -> bool {
    value.starts_with('/')
        && !value.starts_with("//")
        && !value.is_empty()
        && !value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
}

pub fn is_https_url(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    if rest.is_empty() || value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let authority = authority_of(rest);
    !authority.is_empty() && !authority.contains('@')
}

/// The host of an https URL (the authority without a port), lower case.
pub fn https_url_host(value: &str) -> Option<String> {
    if !is_https_url(value) {
        return None;
    }
    let rest = value.strip_prefix("https://")?;
    let authority = authority_of(rest);
    if authority.starts_with('[') {
        let end = authority.find(']')?;
        return Some(authority[..=end].to_ascii_lowercase());
    }
    let host = authority.split(':').next().unwrap_or("");
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

fn authority_of(rest: &str) -> &str {
    rest.split(['/', '?', '#']).next().unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = r#"
schema = 1

[[target]]
name = "site"
driver = "cloudflare-worker"
program = "site"

[[target.check]]
url = "https://site.example.com/"
expect = 200
contains = "<title>"
"#;

    #[test]
    fn parses_a_valid_declaration_with_default_identity() {
        let decl = Declaration::parse(VALID.as_bytes()).unwrap();
        assert_eq!(decl.schema, 1);
        let t = decl.target("site").unwrap();
        assert_eq!(t.driver, "cloudflare-worker");
        assert_eq!(t.identity, DEFAULT_IDENTITY);
        assert_eq!(t.checks.len(), 1);
        assert_eq!(t.checks[0].expect, 200);
    }

    #[test]
    fn parses_custom_identity() {
        let text = VALID.replace(
            "program = \"site\"",
            "program = \"site\"\nidentity = \"/version\"",
        );
        let decl = Declaration::parse(text.as_bytes()).unwrap();
        assert_eq!(decl.target("site").unwrap().identity, "/version");
    }

    #[test]
    fn refuses_unknown_key_including_operator_fields() {
        for line in [
            "extra = true",
            "account = \"0123456789abcdef0123456789abcdef\"",
            "worker = \"site\"",
            "credential = \"cloudflare-deploy\"",
            "approved = { by = \"owner\", on = \"2026-12-17\", register = \"x\" }",
            "ring = \"direct\"",
        ] {
            let text = VALID.replace("program = \"site\"", &format!("program = \"site\"\n{line}"));
            let err = Declaration::parse(text.as_bytes()).unwrap_err().to_string();
            assert!(err.contains("unknown field"), "{line}: {err}");
        }

        let check = VALID.replace("expect = 200", "expect = 200\nsurprise = 1");
        assert!(Declaration::parse(check.as_bytes()).is_err());
    }

    #[test]
    fn refuses_http_url() {
        let text = VALID.replace("https://site.example.com/", "http://site.example.com/");
        let err = Declaration::parse(text.as_bytes()).unwrap_err().to_string();
        assert!(err.contains("https"), "{err}");
    }

    #[test]
    fn extracts_url_host() {
        assert_eq!(
            https_url_host("https://Site.Example.com:443/path").as_deref(),
            Some("site.example.com")
        );
        assert_eq!(https_url_host("http://site.example.com/"), None);
        assert_eq!(https_url_host("https://user@site.example.com/"), None);
    }

    #[test]
    fn refuses_no_checks() {
        let text = VALID.replace(
            "[[target.check]]\nurl = \"https://site.example.com/\"\nexpect = 200\ncontains = \"<title>\"\n",
            "",
        );
        let err = Declaration::parse(text.as_bytes()).unwrap_err().to_string();
        assert!(err.contains("at least one"), "{err}");
    }

    #[test]
    fn collecting_reports_every_problem() {
        let text = VALID
            .replace("identity = ", "identity_unused = ")
            .replace("https://site.example.com/", "http://site.example.com/")
            .replace("program = \"site\"", "program = \"Site\"");
        let text = text.replace("identity_unused = ", "identity = ");
        let (decl, problems) = Declaration::parse_collecting(text.as_bytes()).unwrap();
        assert_eq!(decl.targets.len(), 1);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(
            problems.iter().any(|p| p.contains("program")),
            "{problems:?}"
        );
        assert!(problems.iter().any(|p| p.contains("https")), "{problems:?}");
    }

    #[test]
    fn refuses_wrong_schema_and_bad_names() {
        let text = VALID.replace("schema = 1", "schema = 2");
        assert!(Declaration::parse(text.as_bytes()).is_err());
        let text = VALID.replace("name = \"site\"", "name = \"Site\"");
        assert!(Declaration::parse(text.as_bytes()).is_err());
    }
}
