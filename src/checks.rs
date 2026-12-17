//! HTTP checks of the live target and the identity wait, both over `cidf`'s injectable `Http` trait.

use crate::decl::Check;
use cidf::http::{Http, Method, Request};
use std::time::Duration;

const OVERRIDE_HEADER: &str = "Cloudflare-Workers-Version-Overrides";

/// The intervals between identity attempts: 1, 2, 4, 8, 15, 15, ... seconds.
pub fn identity_interval(attempt: usize) -> Duration {
    let seconds = match attempt {
        0 => 1,
        1 => 2,
        2 => 4,
        3 => 8,
        _ => 15,
    };
    Duration::from_secs(seconds)
}

/// Verify every declared check once, in order.
///
/// When `version_override` is `Some(new_version)`, every request carries
/// `Cloudflare-Workers-Version-Overrides: <worker>="<new_version>"`.
pub fn verify_checks(
    http: &dyn Http,
    checks: &[Check],
    worker: &str,
    version_override: Option<&str>,
) -> crate::Result<()> {
    for check in checks {
        check_once(http, check, worker, version_override)
            .map_err(|message| crate::Error::Check(format!("{} failed: {}", check.url, message)))?;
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
    if (300..400).contains(&response.status) {
        return Err(format!("redirect {} is not followed", response.status));
    }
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

/// Wait until the identity URL answers with a body naming one of `needles`: the full commit or the expected
/// version id. Waits through `wait` for the injected durations, bounded by `deadline`. Redirects are not
/// followed and count as a failed attempt. On the deadline the error is the reason
/// `the new version did not answer within <n> s`.
#[allow(clippy::too_many_arguments)]
pub fn wait_for_identity(
    http: &dyn Http,
    url: &str,
    worker: &str,
    version_override: Option<&str>,
    needles: &[&str],
    deadline: Duration,
    wait: &dyn Fn(Duration),
) -> std::result::Result<(), String> {
    let mut elapsed = Duration::ZERO;
    let mut attempt = 0usize;
    loop {
        if elapsed >= deadline && attempt > 0 {
            return Err(format!(
                "the new version did not answer within {} s",
                deadline.as_secs()
            ));
        }
        let mut request = Request::new(Method::Get, url.to_owned());
        if let Some(version) = version_override {
            request = request.header(OVERRIDE_HEADER, format!("{worker}=\"{version}\""));
        }
        let answered = match http.send(&request) {
            Ok(response) if (200..300).contains(&response.status) => {
                let body = String::from_utf8_lossy(&response.body);
                needles.iter().any(|needle| body.contains(needle))
            }
            _ => false,
        };
        if answered {
            return Ok(());
        }
        if elapsed >= deadline {
            return Err(format!(
                "the new version did not answer within {} s",
                deadline.as_secs()
            ));
        }
        let full = identity_interval(attempt);
        attempt += 1;
        let remaining = deadline.saturating_sub(elapsed);
        let delay = full.min(remaining);
        if !delay.is_zero() {
            wait(delay);
            elapsed += delay;
        }
        if delay.is_zero() {
            return Err(format!(
                "the new version did not answer within {} s",
                deadline.as_secs()
            ));
        }
    }
}
