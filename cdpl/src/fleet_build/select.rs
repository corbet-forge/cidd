//! Which targets a run builds: the allow-lists `NIXDEPLOY_HOSTS` and `NIXDEPLOY_PLANES` and the deny-list `NIXDEPLOY_EXCLUDE_TARGETS`
//! (`host/plane`), each whitespace-separated. An unset or empty allow-list means all.

/// The three lists, as the environment carries them.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Selectors {
    pub hosts: Vec<String>,
    pub planes: Vec<String>,
    pub excluded: Vec<String>,
}

fn words(value: &str) -> Vec<String> {
    value.split_ascii_whitespace().map(str::to_owned).collect()
}

fn token(kind: &str, value: &str) -> Result<(), String> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || "._@-".contains(c);
    if value.is_empty() || !value.chars().all(allowed) {
        return Err(format!("nixdeploy: invalid {kind} '{value}'"));
    }
    Ok(())
}

fn known(kind: &str, what: &str, value: &str, valid: &[&str]) -> Result<(), String> {
    token(kind, value)?;
    if !valid.contains(&value) {
        return Err(format!(
            "nixdeploy: unknown {what} '{value}' (expected one of: {})",
            valid.join(" ")
        ));
    }
    Ok(())
}

impl Selectors {
    pub fn new(hosts: &str, planes: &str, excluded: &str) -> Self {
        Self {
            hosts: words(hosts),
            planes: words(planes),
            excluded: words(excluded),
        }
    }

    /// A name nobody declared is an error, never an empty selection: a typo must not end a run that publishes nothing and reports success.
    pub fn validate(&self, hosts: &[&str], planes: &[&str]) -> Result<(), String> {
        for host in &self.hosts {
            known("host", "host", host, hosts)?;
        }
        for plane in &self.planes {
            known("plane", "plane", plane, planes)?;
        }
        for target in &self.excluded {
            let Some((host, plane)) = target.split_once('/') else {
                return Err(format!(
                    "nixdeploy: invalid excluded target '{target}' (expected host/plane)"
                ));
            };
            known("host", "excluded host", host, hosts)?;
            known("plane", "excluded plane", plane, planes)?;
        }
        Ok(())
    }

    /// Both allow-lists must match (their intersection); the deny-list is read last.
    pub fn selected(&self, host: &str, plane: &str) -> bool {
        let allows =
            |list: &[String], value: &str| list.is_empty() || list.iter().any(|v| v == value);
        allows(&self.hosts, host)
            && allows(&self.planes, plane)
            && !self
                .excluded
                .iter()
                .any(|t| t.split_once('/') == Some((host, plane)))
    }
}

/// The packages a run names (`NIXDEPLOY_PACKAGES`), each one of the declared ones.
pub fn validate_named(kind: &str, selected: &str, valid: &[&str]) -> Result<(), String> {
    words(selected)
        .iter()
        .try_for_each(|value| known(kind, kind, value, valid))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOSTS: &[&str] = &["alpha", "beta", "user@beta"];
    const PLANES: &[&str] = &["nixos", "system-manager"];

    #[test]
    fn unset_lists_mean_everything() {
        assert!(Selectors::new("", "  ", "").selected("alpha", "nixos"));
    }

    /// Host and plane are independently steerable: with both set, only their intersection builds.
    #[test]
    fn both_allow_lists_must_match() {
        let s = Selectors::new("alpha", "system-manager", "");
        assert!(s.selected("alpha", "system-manager"));
        assert!(!s.selected("alpha", "nixos"));
        assert!(!s.selected("beta", "system-manager"));
    }

    /// A rollout hold cannot be defeated by a broad allow-list.
    #[test]
    fn an_exclusion_beats_the_allow_lists() {
        let s = Selectors::new("alpha beta", "", "beta/nixos");
        assert!(!s.selected("beta", "nixos"));
        assert!(s.selected("beta", "system-manager"));
    }

    #[test]
    fn a_name_nobody_declared_stops_the_run() {
        let bad = |s: Selectors| s.validate(HOSTS, PLANES).unwrap_err();
        assert_eq!(
            bad(Selectors::new("gamma", "", "")),
            "nixdeploy: unknown host 'gamma' (expected one of: alpha beta user@beta)"
        );
        assert!(bad(Selectors::new("", "docker", "")).contains("unknown plane 'docker'"));
        assert!(bad(Selectors::new("", "", "alpha")).contains("expected host/plane"));
        assert!(bad(Selectors::new("", "", "gamma/nixos")).contains("unknown excluded host"));
        assert!(bad(Selectors::new("", "", "alpha/docker")).contains("unknown excluded plane"));
        assert!(bad(Selectors::new("a;b", "", "")).contains("invalid host"));
        assert_eq!(
            Selectors::new("user@beta", "nixos", "alpha/nixos").validate(HOSTS, PLANES),
            Ok(())
        );
        assert!(validate_named("package", "one two", &["one"])
            .unwrap_err()
            .contains("unknown package 'two'"));
    }
}
