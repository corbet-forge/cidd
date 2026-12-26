//! The plans of one run from the plan evaluation: the caller's `publication` list names each machine's planes, and this walks it.
//! Nothing here knows a machine or a place.

use super::plan::{installable, Plane, Plans};
use super::select::Selectors;
use serde::Deserialize;
use serde_json::Value;

/// One entry of the list. A field nobody here knows is an error, never ignored: it would be a rule that silently does not apply.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Record {
    /// What the selectors match.
    host_attr: String,
    /// The name the receiver looks itself up by.
    host: String,
    plane: String,
    backend: String,
    identity: Option<String>,
    boot: Option<String>,
    /// Realization ids: a plane's derivation is `planes.<id>`, else the NixOS toplevel `nixos.<hostAttr>`.
    target: String,
    rescue: Option<String>,
}

#[derive(Debug)]
pub struct Walked {
    pub plans: Plans,
    /// Targets built in this run.
    pub selected: usize,
    /// Of those, the ones with a publication record.
    pub published: usize,
    /// Hosts that fail alone: the run goes on and ends red.
    pub failed: Vec<String>,
}

/// The planes whose records come before the built-only hosts.
const FIRST_PLANE: &str = "nixos";

/// `planes` are the valid plane names; `built_only` is the plan's group of hosts that are built and cached but never published.
pub fn walk(
    plan: &Value,
    selectors: &Selectors,
    planes: &[&str],
    built_only: Option<&str>,
) -> Result<Walked, String> {
    let records: Vec<Record> = serde_json::from_value(plan["publication"].clone())
        .map_err(|e| format!("nixdeploy-build: the publication list of the plan: {e}"))?;
    if let Some(bad) = records.iter().find(|r| !planes.contains(&r.plane.as_str())) {
        return Err(format!(
            "nixdeploy-build: unknown plane '{}' in the publication record of {}",
            bad.plane, bad.host_attr
        ));
    }
    let extra: Vec<&String> = match built_only {
        Some(group) => plan[group]
            .as_object()
            .ok_or_else(|| format!("nixdeploy-build: the plan has no group {group}"))?
            .keys()
            .collect(),
        None => Vec::new(),
    };
    let mut hosts: Vec<&str> = records
        .iter()
        .map(|r| r.host_attr.as_str())
        .chain(extra.iter().map(|h| h.as_str()))
        .collect();
    hosts.sort_unstable();
    hosts.dedup();
    selectors.validate(&hosts, planes)?;

    let mut out = Walked {
        plans: Plans::default(),
        selected: 0,
        published: 0,
        failed: Vec::new(),
    };
    for record in records.iter().filter(|r| r.plane == FIRST_PLANE) {
        record_plans(plan, selectors, record, &mut out)?;
    }
    for host in extra {
        if selectors.selected(host, FIRST_PLANE) {
            let group = built_only.unwrap_or_default();
            out.plans.realization(
                &format!("{group}-{host}"),
                &format!("{host}/{group}"),
                &installable(plan, group, host)?,
            )?;
            out.selected += 1;
        }
    }
    for record in records.iter().filter(|r| r.plane != FIRST_PLANE) {
        record_plans(plan, selectors, record, &mut out)?;
    }
    Ok(out)
}

fn record_plans(
    plan: &Value,
    selectors: &Selectors,
    r: &Record,
    out: &mut Walked,
) -> Result<(), String> {
    if !selectors.selected(&r.host_attr, &r.plane) {
        return Ok(());
    }
    out.selected += 1;
    out.published += 1;
    let derivation = |id: &str| {
        if plan["planes"][id].is_null() {
            installable(plan, FIRST_PLANE, &r.host_attr)
        } else {
            installable(plan, "planes", id)
        }
    };
    out.plans.realization(
        &r.target,
        &format!("{}/{}", r.host_attr, r.plane),
        &derivation(&r.target)?,
    )?;
    // The receiver indexes the signed manifest by this name: an odd one fails its host, not the run.
    if r.host.is_empty()
        || !r
            .host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-".contains(c))
    {
        eprintln!(
            "nixdeploy-build: cannot determine runtime hostname for {}/{}",
            r.host_attr, r.plane
        );
        out.failed.push(r.host_attr.clone());
        return Ok(());
    }
    if let Some(rescue) = &r.rescue {
        out.plans.realization(
            rescue,
            &format!("{}/nixrescue", r.host_attr),
            &installable(plan, "planes", rescue)?,
        )?;
    }
    out.plans.plane(Plane {
        host: &r.host,
        plane: &r.plane,
        backend: &r.backend,
        identity: r.identity.as_deref(),
        boot: r.boot.as_deref().unwrap_or("-"),
        target: &r.target,
        rescue: r.rescue.as_deref(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PLANES: &[&str] = &["nixos", "system-manager"];

    fn drv(name: &str) -> Value {
        json!({"drv": format!("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-{name}.drv"), "outputs": ["out"]})
    }

    fn record(host: &str, plane: &str, target: &str, rescue: Option<&str>) -> Value {
        json!({"hostAttr": host, "host": format!("rt-{host}"), "plane": plane, "backend": plane, "identity": null,
               "boot": if rescue.is_some() { "managed" } else { "none" }, "target": target, "rescue": rescue})
    }

    fn plan() -> Value {
        json!({
            "nixos": {"alpha": drv("alpha")},
            "far": {"gamma": drv("gamma")},
            "planes": {"beta-system": drv("beta"), "alpha-rescue": drv("rescue")},
            "publication": [record("alpha", "nixos", "nixos-alpha", Some("alpha-rescue")), record("beta", "system-manager", "beta-system", None)],
        })
    }

    fn lines(text: &str) -> Vec<String> {
        text.lines()
            .map(|l| l.split('|').take(2).collect::<Vec<_>>().join("|"))
            .collect()
    }

    #[test]
    fn the_nixos_records_come_first_then_the_built_only_hosts() {
        let w = walk(&plan(), &Selectors::default(), PLANES, Some("far")).unwrap();
        assert_eq!(
            lines(&w.plans.realization_lines()),
            [
                "nixos-alpha|alpha/nixos",
                "alpha-rescue|alpha/nixrescue",
                "far-gamma|gamma/far",
                "beta-system|beta/system-manager"
            ]
        );
        assert_eq!(
            w.plans.publication_lines(),
            "plane|rt-alpha|nixos|nixos|-|managed|nixos-alpha|alpha-rescue\nplane|rt-beta|system-manager|system-manager|-|none|beta-system|-\n"
        );
        assert_eq!((w.selected, w.published, w.failed.len()), (3, 2, 0));
    }

    #[test]
    fn selectors_apply_to_every_host_and_an_unknown_one_stops() {
        let w = walk(
            &plan(),
            &Selectors::new("gamma", "", ""),
            PLANES,
            Some("far"),
        )
        .unwrap();
        assert_eq!((w.selected, w.published), (1, 0));
        assert!(walk(
            &plan(),
            &Selectors::new("delta", "", ""),
            PLANES,
            Some("far")
        )
        .unwrap_err()
        .contains("unknown host"));
    }

    #[test]
    fn an_unknown_field_or_plane_is_an_error_never_skipped() {
        let mut p = plan();
        p["publication"][1]["hold"] = json!(true);
        assert!(walk(&p, &Selectors::default(), PLANES, None)
            .unwrap_err()
            .contains("hold"));
        let mut p = plan();
        p["publication"][1]["plane"] = json!("docker");
        assert!(walk(&p, &Selectors::default(), PLANES, None)
            .unwrap_err()
            .contains("unknown plane 'docker'"));
        assert!(walk(&json!({}), &Selectors::default(), PLANES, None).is_err());
    }

    #[test]
    fn an_odd_runtime_name_fails_its_host_and_the_rest_goes_on() {
        let mut p = plan();
        p["publication"][0]["host"] = json!("a b");
        let w = walk(&p, &Selectors::default(), PLANES, None).unwrap();
        assert_eq!(w.failed, ["alpha"]);
        assert_eq!(lines(&w.plans.publication_lines()), ["plane|rt-beta"]);
    }
}
