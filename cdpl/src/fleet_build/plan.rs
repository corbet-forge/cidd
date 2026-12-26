//! The three plans of one run, and the line formats the later phases read:
//! realization `id|label|installable`, publication `plane|host|plane|backend|identity|boot|target|rescue` and `package|name|-|-|-|-|target|-`,
//! retention `name|installable`. `-` stands for none.

/// Ids and root names become file names.
fn safe_name(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// A `|` or a line break inside a field would move every later field of the record.
fn field(value: &str) -> bool {
    !value.contains(['|', '\n'])
}

/// What one installable of the plan evaluation is: a derivation and the outputs `nix build` would build by default.
/// `<drv>^<outputs>` realizes exactly what the flake attribute did, without evaluating it again.
pub fn installable(plan: &serde_json::Value, group: &str, name: &str) -> Result<String, String> {
    let missing = || format!("nixdeploy-build: the plan has no derivation for {group}.{name}");
    let entry = &plan[group][name];
    let drv = entry["drv"]
        .as_str()
        .filter(|d| is_derivation(d))
        .ok_or_else(missing)?;
    let outputs: Vec<&str> = entry["outputs"]
        .as_array()
        .ok_or_else(missing)?
        .iter()
        .map(|o| o.as_str().filter(|o| safe_name(o)))
        .collect::<Option<_>>()
        .ok_or_else(missing)?;
    if outputs.is_empty() {
        return Err(missing());
    }
    Ok(format!("{drv}^{}", outputs.join(",")))
}

fn is_derivation(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/nix/store/") else {
        return false;
    };
    let Some((hash, name)) = rest.split_once('-') else {
        return false;
    };
    hash.len() == 32
        && hash
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && !name.contains('/')
        && name.len() > ".drv".len()
        && name.ends_with(".drv")
}

/// The retention roots are the plan's own group, never a list repeated by the caller: a name kept after its entry left the plan failed every
/// publication (2026-12-13). An empty group is valid; a missing group is not.
pub fn retention_names(plan: &serde_json::Value) -> Result<Vec<String>, String> {
    let group = plan["retention"]
        .as_object()
        .ok_or("nixdeploy-build: the plan has no retention group")?;
    Ok(group.keys().cloned().collect())
}

#[derive(Debug, Default)]
pub struct Plans {
    pub(super) realization: Vec<(String, String, String)>,
    publication: Vec<String>,
    pub(super) retention: Vec<(String, String)>,
}

/// One machine plane of the publication plan.
#[derive(Debug, Clone, Copy)]
pub struct Plane<'a> {
    pub host: &'a str,
    pub plane: &'a str,
    pub backend: &'a str,
    pub identity: Option<&'a str>,
    pub boot: &'a str,
    pub target: &'a str,
    pub rescue: Option<&'a str>,
}

impl Plans {
    pub fn realization(&mut self, id: &str, label: &str, installable: &str) -> Result<(), String> {
        if !safe_name(id) {
            return Err(format!("nixdeploy-build: unsafe realization ID: {id}"));
        }
        if !field(label) || !field(installable) {
            return Err("nixdeploy-build: realization fields may not contain |".into());
        }
        if self.realization.iter().any(|(known, _, _)| known == id) {
            return Err(format!("nixdeploy-build: duplicate realization ID: {id}"));
        }
        self.realization
            .push((id.into(), label.into(), installable.into()));
        Ok(())
    }

    pub fn plane(&mut self, p: Plane<'_>) -> Result<(), String> {
        let fields = [
            p.host,
            p.plane,
            p.backend,
            p.identity.unwrap_or("-"),
            p.boot,
            p.target,
            p.rescue.unwrap_or("-"),
        ];
        if !fields.iter().all(|f| !f.is_empty() && field(f)) {
            return Err(format!(
                "nixdeploy-build: invalid publication record for {}/{}",
                p.host, p.plane
            ));
        }
        self.publication.push(format!("plane|{}", fields.join("|")));
        Ok(())
    }

    pub fn package(&mut self, pin: &str, target: &str) -> Result<(), String> {
        if !safe_name(pin) || !safe_name(target) {
            return Err(format!("nixdeploy-build: invalid package record: {pin}"));
        }
        self.publication
            .push(format!("package|{pin}|-|-|-|-|{target}|-"));
        Ok(())
    }

    /// A host-store root that is never published: one current out-link per stable name.
    pub fn retention(&mut self, name: &str, installable: &str) -> Result<(), String> {
        if !safe_name(name) || name == "." || name == ".." {
            return Err(format!(
                "nixdeploy-build: unsafe retention root name: {name}"
            ));
        }
        if installable.is_empty() || !field(installable) {
            return Err(format!(
                "nixdeploy-build: invalid retention installable: {installable}"
            ));
        }
        if self.retention.iter().any(|(known, _)| known == name) {
            return Err(format!("nixdeploy-build: duplicate retention root: {name}"));
        }
        self.retention.push((name.into(), installable.into()));
        Ok(())
    }

    /// The boot authority of one NixOS host is explicit and fail-closed. `rescue` (id and installable) is given only for a host whose rescue
    /// bundle and actuator are both declared: its NixOS plane stays the host's own toplevel and the bundle is only its boot role.
    /// Every other host is unmanaged.
    pub fn nixos_boot_plane(
        &mut self,
        host: &str,
        attr: &str,
        target: &str,
        rescue: Option<(&str, &str)>,
    ) -> Result<(), String> {
        let (boot, rescue_id) = match rescue {
            Some((id, installable)) => {
                self.realization(id, &format!("{attr}/nixrescue"), installable)?;
                ("managed", Some(id))
            }
            None => ("none", None),
        };
        self.plane(Plane {
            host,
            plane: "nixos",
            backend: "nixos",
            identity: None,
            boot,
            target,
            rescue: rescue_id,
        })
    }

    pub fn realization_lines(&self) -> String {
        self.realization
            .iter()
            .map(|(a, b, c)| format!("{a}|{b}|{c}\n"))
            .collect()
    }

    pub fn publication_lines(&self) -> String {
        self.publication.iter().map(|l| format!("{l}\n")).collect()
    }

    pub fn retention_lines(&self) -> String {
        self.retention
            .iter()
            .map(|(a, b)| format!("{a}|{b}\n"))
            .collect()
    }

    pub fn installables(&self) -> impl Iterator<Item = &str> {
        self.realization.iter().map(|(_, _, i)| i.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DRV: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-system.drv";

    #[test]
    fn an_installable_names_the_default_outputs() {
        let plan = json!({"nixos": {"a": {"drv": DRV, "outputs": ["out", "man"]}}});
        assert_eq!(
            installable(&plan, "nixos", "a").unwrap(),
            format!("{DRV}^out,man")
        );
    }

    /// A name without a derivation fails: no package becomes a fake pin.
    #[test]
    fn a_missing_or_odd_derivation_is_refused() {
        let plan = json!({"g": {"no_drv": {"outputs": ["out"]}, "no_out": {"drv": DRV, "outputs": []},
            "path": {"drv": "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-system", "outputs": ["out"]},
            "deep": {"drv": format!("{DRV}/x.drv"), "outputs": ["out"]}, "bad_out": {"drv": DRV, "outputs": ["o|t"]}}});
        for name in ["no_drv", "no_out", "path", "deep", "bad_out", "absent"] {
            assert!(
                installable(&plan, "g", name)
                    .unwrap_err()
                    .contains(&format!("g.{name}")),
                "{name}"
            );
        }
    }

    #[test]
    fn retention_names_come_from_the_plan_and_an_empty_group_is_valid() {
        assert_eq!(
            retention_names(&json!({"retention": {}})).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            retention_names(&json!({"retention": {"b": 1, "a": 2}})).unwrap(),
            ["a", "b"]
        );
        assert!(retention_names(&json!({})).is_err());
    }

    #[test]
    fn ids_and_names_are_single_and_safe() {
        let mut p = Plans::default();
        p.realization("a", "label a", "x#a").unwrap();
        assert!(p
            .realization("a", "other", "x#b")
            .unwrap_err()
            .contains("duplicate"));
        assert!(p
            .realization("../a", "l", "x")
            .unwrap_err()
            .contains("unsafe"));
        assert!(p.realization("b", "l|m", "x").is_err());
        p.retention("root", "x#c").unwrap();
        assert!(p
            .retention("root", "x#d")
            .unwrap_err()
            .contains("duplicate"));
        for name in ["../escape", "..", ""] {
            assert!(p.retention(name, "x").is_err(), "{name}");
        }
        assert!(p.retention("other", "a|b").is_err());
        assert_eq!(p.realization_lines(), "a|label a|x#a\n");
        assert_eq!(p.retention_lines(), "root|x#c\n");
    }

    /// A planner once overwrote its caller's ids, and the rescue release was published as the NixOS system: the plane's target is the
    /// host's own toplevel, the rescue bundle only its boot role.
    #[test]
    fn a_managed_host_keeps_its_own_toplevel_as_the_plane() {
        let mut p = Plans::default();
        p.nixos_boot_plane(
            "alpha",
            "box",
            "nixos-box",
            Some(("box-rescue", "x#rescue")),
        )
        .unwrap();
        p.nixos_boot_plane("beta", "beta", "nixos-beta", None)
            .unwrap();
        p.package("celler", "package-celler").unwrap();
        assert_eq!(
            p.publication_lines(),
            "plane|alpha|nixos|nixos|-|managed|nixos-box|box-rescue\nplane|beta|nixos|nixos|-|none|nixos-beta|-\npackage|celler|-|-|-|-|package-celler|-\n"
        );
        assert_eq!(p.realization_lines(), "box-rescue|box/nixrescue|x#rescue\n");
    }
}
