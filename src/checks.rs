//! HTTP checks of the live target, sent through `cidf`'s `Http` trait.

use crate::decl::Check;
use cidf::http::{Http, Method, Request};
use std::time::Duration;

const OVERRIDE_HEADER: &str = "Cloudflare-Workers-Version-Overrides";

/// The number of attempts for one check during propagation.
pub const ATTEMPTS: u32 = 5;

/// The delay between attempts.
pub const DELAY: Duration = Duration::from_secs(3);

/// Verify every check once, retrying a failing check up to `attempts` times with `wait` between attempts.
///
/// When `version_override` is `Some(new_version)`, every request carries
/// `Cloudflare-Workers-Version-Overrides: <worker>="<new_version>"`.
pub fn verify_checks(
    http: &dyn Http,
    checks: &[Check],
    worker: &str,
    version_override: Option<&str>,
    attempts: u32,
    wait: &dyn Fn(Duration),
) -> crate::Result<()> {
    for check in checks {
        let mut last = String::new();
        let mut passed = false;
        for attempt in 1..=attempts.max(1) {
            match check_once(http, check, worker, version_override) {
                Ok(()) => {
                    passed = true;
                    break;
                }
                Err(message) => {
                    last = message;
                    if attempt < attempts.max(1) {
                        wait(DELAY);
                    }
                }
            }
        }
        if !passed {
            return Err(crate::Error::Check(format!(
                "{} failed after {} attempt(s): {}",
                check.url,
                attempts.max(1),
                last
            )));
        }
    }
    Ok(())
}

/// Verify every check `rounds` times without the version override header, once per check per round.
pub fn verify_rounds(
    http: &dyn Http,
    checks: &[Check],
    worker: &str,
    rounds: u32,
    wait: &dyn Fn(Duration),
) -> crate::Result<()> {
    for round in 1..=rounds.max(1) {
        verify_checks(http, checks, worker, None, 1, wait)
            .map_err(|e| crate::Error::Check(format!("round {round}: {e}")))?;
        if round < rounds.max(1) {
            wait(DELAY);
        }
    }
    Ok(())
}

fn check_once(
    http: &dyn Http,
    check: &Check,
    worker: &str,
    version_override: Option<&str>,
) -> std::result::Result<(), String> {
    let mut request = Request::new(Method::Get, check.url.clone());
    if let Some(version) = version_override {
        request = request.header(OVERRIDE_HEADER, format!("{worker}=\"{version}\""));
    }
    let response = http
        .send(&request)
        .map_err(|e| format!("request failed: {e}"))?;
    if response.status != check.expect {
        return Err(format!(
            "expected status {}, got {}",
            check.expect, response.status
        ));
    }
    if let Some(needle) = &check.contains {
        let body = String::from_utf8_lossy(&response.body);
        if !body.contains(needle.as_str()) {
            return Err(format!("body does not contain {needle:?}"));
        }
    }
    Ok(())
}
