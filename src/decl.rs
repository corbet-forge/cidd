//! The declaration `.ci/delivery.toml` read from the forge at the commit.

use crate::{Error, Result};
use serde::Deserialize;
use std::collections::HashSet;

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
    pub account: String,
    pub worker: String,
    pub credential: String,
    pub ring: Ring,
    pub approved: Option<Approved>,
    pub checks: Vec<Check>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ring {
    Direct,
    Gradual(u8),
}

impl Ring {
    pub fn gradual_percent(self) -> Option<u8> {
        match self {
            Ring::Direct => None,
            Ring::Gradual(p) => Some(p),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Approved {
    pub by: String,
    pub on: String,
    pub register: String,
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
    account: String,
    worker: String,
    credential: String,
    ring: RawRing,
    #[serde(default)]
    approved: Option<RawApproved>,
    #[serde(rename = "check", default)]
    checks: Vec<RawCheck>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawRing {
    Word(String),
    Gradual(RawGradual),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGradual {
    gradual: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawApproved {
    by: String,
    on: String,
    register: String,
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
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let (declaration, problems) = parse_document(bytes, true).map_err(Error::Declaration)?;
        if let Some(first) = problems.into_iter().next() {
            return Err(Error::Declaration(first));
        }
        Ok(declaration)
    }

    /// Parse and validate the declaration, collecting every problem found.
    ///
    /// A declaration with per-target problems is still returned alongside the
    /// problem lines so callers can keep checking its targets. Only a fatal
    /// error (not UTF-8, invalid TOML, unsupported schema) returns `Err`.
    pub fn parse_collecting(bytes: &[u8]) -> std::result::Result<(Self, Vec<String>), String> {
        parse_document(bytes, false)
    }

    pub fn target(&self, name: &str) -> Result<&Target> {
        self.targets
            .iter()
            .find(|t| t.name == name)
            .ok_or_else(|| Error::Declaration(format!("target {name:?} is not declared")))
    }
}

fn parse_document(
    bytes: &[u8],
    strict: bool,
) -> std::result::Result<(Declaration, Vec<String>), String> {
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
        if strict && !names.insert(target.name.clone()) {
            problems.push(format!("duplicate target name {:?}", target.name));
        }
        for (label, value) in [
            ("program", &target.program),
            ("worker", &target.worker),
            ("credential", &target.credential),
        ] {
            if !is_name(value) {
                problems.push(format!(
                    "target {}: {} {:?} must match [a-z0-9-]+",
                    target.name, label, value
                ));
            }
        }
        if !is_account(&target.account) {
            problems.push(format!(
                "target {}: account {:?} must be 32 hex characters",
                target.name, target.account
            ));
        }
        let ring = match &target.ring {
            RawRing::Word(word) => {
                if word == "direct" {
                    Ring::Direct
                } else {
                    problems.push(format!(
                        "target {}: ring {:?} must be \"direct\" or {{ gradual = 1..=99 }}",
                        target.name, word
                    ));
                    Ring::Direct
                }
            }
            RawRing::Gradual(g) => {
                if (1..=99).contains(&g.gradual) {
                    Ring::Gradual(g.gradual as u8)
                } else {
                    problems.push(format!(
                        "target {}: gradual percent {} must be between 1 and 99",
                        target.name, g.gradual
                    ));
                    Ring::Direct
                }
            }
        };
        let approved = match target.approved {
            Some(a) => {
                if strict
                    && (a.by.trim().is_empty()
                        || a.on.trim().is_empty()
                        || a.register.trim().is_empty())
                {
                    problems.push(format!(
                        "target {}: approved.by, approved.on and approved.register must not be empty",
                        target.name
                    ));
                }
                Some(Approved {
                    by: a.by,
                    on: a.on,
                    register: a.register,
                })
            }
            None => None,
        };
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
            account: target.account,
            worker: target.worker,
            credential: target.credential,
            ring,
            approved,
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

fn is_name(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn is_account(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_https_url(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    if rest.is_empty() || value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or("");
    !authority.is_empty() && !authority.contains('@')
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
account = "0123456789abcdef0123456789abcdef"
worker = "site"
credential = "cloudflare-deploy"
ring = "direct"
approved = { by = "owner", on = "2026-12-17", register = "decisions/2026-12-17.md#site" }

[[target.check]]
url = "https://site.example.com/"
expect = 200
contains = "<title>"
"#;

    #[test]
    fn parses_a_valid_declaration() {
        let decl = Declaration::parse(VALID.as_bytes()).unwrap();
        assert_eq!(decl.schema, 1);
        let t = decl.target("site").unwrap();
        assert_eq!(t.driver, "cloudflare-worker");
        assert_eq!(t.ring, Ring::Direct);
        assert!(t.approved.is_some());
        assert_eq!(t.checks.len(), 1);
        assert_eq!(t.checks[0].expect, 200);
    }

    #[test]
    fn parses_gradual_ring_and_missing_approval() {
        let text = VALID
            .replace("ring = \"direct\"", "ring = { gradual = 10 }")
            .replace(
                "approved = { by = \"owner\", on = \"2026-12-17\", register = \"decisions/2026-12-17.md#site\" }",
                "",
            );
        let decl = Declaration::parse(text.as_bytes()).unwrap();
        let t = decl.target("site").unwrap();
        assert_eq!(t.ring, Ring::Gradual(10));
        assert!(t.approved.is_none());
    }

    #[test]
    fn refuses_unknown_key() {
        let text = format!("{VALID}\nextra = true\n");
        let err = Declaration::parse(text.as_bytes()).unwrap_err().to_string();
        assert!(err.contains("unknown field"), "{err}");

        let inside = VALID.replace("worker = \"site\"", "worker = \"site\"\nunknown = 1");
        assert!(Declaration::parse(inside.as_bytes()).is_err());

        let check = VALID.replace("expect = 200", "expect = 200\nsurprise = 1");
        assert!(Declaration::parse(check.as_bytes()).is_err());
    }

    #[test]
    fn refuses_bad_account() {
        let text = VALID.replace("0123456789abcdef0123456789abcdef", "abc");
        let err = Declaration::parse(text.as_bytes()).unwrap_err().to_string();
        assert!(err.contains("32 hex"), "{err}");
    }

    #[test]
    fn refuses_http_url() {
        let text = VALID.replace("https://site.example.com/", "http://site.example.com/");
        let err = Declaration::parse(text.as_bytes()).unwrap_err().to_string();
        assert!(err.contains("https"), "{err}");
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
            .replace("0123456789abcdef0123456789abcdef", "abc")
            .replace("https://site.example.com/", "http://site.example.com/");
        let (decl, problems) = Declaration::parse_collecting(text.as_bytes()).unwrap();
        assert_eq!(decl.targets.len(), 1);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(
            problems.iter().any(|p| p.contains("32 hex")),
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
