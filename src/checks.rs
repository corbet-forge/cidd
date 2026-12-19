//! HTTP checks of the live target and the identity wait, both over `cidf`'s injectable `Http` trait.

use crate::decl::Check;
use cidf::http::{Http, Method, Request};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const OVERRIDE_HEADER: &str = "Cloudflare-Workers-Version-Overrides";

/// The longest one checks request may take. `cidf::http::Request` has no per-request timeout, so the
/// binary builds its checks client with this timeout; a wait can therefore overrun the deadline by at
/// most one request.
pub const CHECK_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The intervals between attempts: 1, 2, 4, 8, 15, 15, ... seconds.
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

fn is_interrupted(interrupt: Option<&AtomicBool>) -> bool {
    interrupt.is_some_and(|flag| flag.load(Ordering::SeqCst))
}

fn sleep_interruptible(
    total: Duration,
    wait: &dyn Fn(Duration),
    clock: &dyn Fn() -> Duration,
    start: Duration,
    deadline: Duration,
    interrupt: Option<&AtomicBool>,
) -> std::result::Result<(), ()> {
    let mut left = total;
    while !left.is_zero() {
        if is_interrupted(interrupt) {
            return Err(());
        }
        let slice = left.min(Duration::from_secs(1));
        wait(slice);
        left -= slice;
        if is_interrupted(interrupt) {
            return Err(());
        }
        if clock().saturating_sub(start) >= deadline {
            return Err(());
        }
    }
    if is_interrupted(interrupt) {
        return Err(());
    }
    Ok(())
}

/// Verify every declared check, in order, retrying a failed check within `deadline` on the same
/// interval schedule as the identity wait.
///
/// When `version_override` is `Some(new_version)`, every request carries
/// `Cloudflare-Workers-Version-Overrides: <worker>="<new_version>"`.
#[allow(clippy::too_many_arguments)]
pub fn verify_checks(
    http: &dyn Http,
    checks: &[Check],
    worker: &str,
    version_override: Option<&str>,
    deadline: Duration,
    wait: &dyn Fn(Duration),
    clock: &dyn Fn() -> Duration,
    interrupt: Option<&AtomicBool>,
) -> crate::Result<()> {
    let start = clock();
    for check in checks {
        verify_check_retrying(
            http,
            check,
            worker,
            version_override,
            deadline,
            wait,
            clock,
            start,
            interrupt,
        )
        .map_err(|message| crate::Error::Check(format!("{} failed: {}", check.url, message)))?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn verify_check_retrying(
    http: &dyn Http,
    check: &Check,
    worker: &str,
    version_override: Option<&str>,
    deadline: Duration,
    wait: &dyn Fn(Duration),
    clock: &dyn Fn() -> Duration,
    start: Duration,
    interrupt: Option<&AtomicBool>,
) -> std::result::Result<(), String> {
    let mut attempt = 0usize;
    let mut last_error = String::new();
    loop {
        if attempt > 0 {
            if is_interrupted(interrupt) {
                return Err("interrupted by SIGTERM/SIGINT".into());
            }
            if clock().saturating_sub(start) >= deadline {
                return Err(last_error);
            }
        } else if is_interrupted(interrupt) {
            return Err("interrupted by SIGTERM/SIGINT".into());
        }
        match check_once(http, check, worker, version_override) {
            Ok(()) => return Ok(()),
            Err(message) => {
                last_error = message;
                let elapsed = clock().saturating_sub(start);
                if elapsed >= deadline {
                    return Err(last_error);
                }
                let delay = identity_interval(attempt).min(deadline.saturating_sub(elapsed));
                attempt += 1;
                if delay.is_zero() {
                    return Err(last_error);
                }
                if sleep_interruptible(delay, wait, clock, start, deadline, interrupt).is_err() {
                    if is_interrupted(interrupt) {
                        return Err("interrupted by SIGTERM/SIGINT".into());
                    }
                    return Err(last_error);
                }
            }
        }
    }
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
/// version id. Waits through `wait` for the injected durations, bounded by `deadline` measured through
/// `clock`, and sleeps in slices of at most one second checking `interrupt`. Redirects are not followed
/// and count as a failed attempt. On the deadline the error is the reason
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
    clock: &dyn Fn() -> Duration,
    interrupt: Option<&AtomicBool>,
) -> std::result::Result<(), String> {
    let start = clock();
    let timeout_message = || {
        format!(
            "the new version did not answer within {} s",
            deadline.as_secs()
        )
    };
    let mut attempt = 0usize;
    loop {
        if is_interrupted(interrupt) {
            return Err("interrupted by SIGTERM/SIGINT".into());
        }
        if clock().saturating_sub(start) >= deadline {
            return Err(timeout_message());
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
        if is_interrupted(interrupt) {
            return Err("interrupted by SIGTERM/SIGINT".into());
        }
        let elapsed = clock().saturating_sub(start);
        if elapsed >= deadline {
            return Err(timeout_message());
        }
        let delay = identity_interval(attempt).min(deadline.saturating_sub(elapsed));
        attempt += 1;
        if delay.is_zero() {
            return Err(timeout_message());
        }
        if sleep_interruptible(delay, wait, clock, start, deadline, interrupt).is_err() {
            if is_interrupted(interrupt) {
                return Err("interrupted by SIGTERM/SIGINT".into());
            }
            return Err(timeout_message());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// Virtual time shared by the fake HTTP client and the wait closure.
    struct VirtualClock {
        millis: std::sync::atomic::AtomicU64,
    }

    impl VirtualClock {
        fn new() -> Self {
            Self {
                millis: std::sync::atomic::AtomicU64::new(0),
            }
        }

        fn advance(&self, duration: Duration) {
            self.millis.fetch_add(
                duration.as_millis() as u64,
                std::sync::atomic::Ordering::SeqCst,
            );
        }

        fn elapsed(&self) -> Duration {
            Duration::from_millis(self.millis.load(std::sync::atomic::Ordering::SeqCst))
        }

        fn clock(&self) -> impl Fn() -> Duration + '_ {
            || self.elapsed()
        }

        fn wait(&self) -> impl Fn(Duration) + '_ {
            |duration| self.advance(duration)
        }
    }

    /// Every request hangs for ten seconds and then fails; virtual time moves with each request.
    struct HangingHttp<'a> {
        clock: &'a VirtualClock,
        calls: std::sync::atomic::AtomicU64,
    }

    /// A test double may be asked this often before the test is declared runaway: the tests end only
    /// because the code under test stops by its own deadline, and a broken wait loop (a mutant of it)
    /// would otherwise run for ever, and a double that records what it sees would fill the memory.
    const RUNAWAY_LIMIT: u64 = 2_000;

    impl Http for HangingHttp<'_> {
        fn send(&self, _request: &Request) -> cidf::Result<cidf::http::Response> {
            self.clock.advance(CHECK_REQUEST_TIMEOUT);
            let calls = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            assert!(
                calls < RUNAWAY_LIMIT,
                "runaway: {RUNAWAY_LIMIT} requests without reaching the deadline"
            );
            Err(cidf::Error::Transport {
                kind: cidf::TransportKind::Timeout,
                detail: "timed out".into(),
            })
        }
    }

    #[test]
    fn identity_wait_counts_request_time_toward_the_deadline() {
        let clock = VirtualClock::new();
        let http = HangingHttp {
            clock: &clock,
            calls: std::sync::atomic::AtomicU64::new(0),
        };
        let deadline = Duration::from_secs(120);
        let result = wait_for_identity(
            &http,
            "https://site.example.com/__release.txt",
            "site",
            Some("new"),
            &["0123456789abcdef0123456789abcdef01234567"],
            deadline,
            &clock.wait(),
            &clock.clock(),
            None,
        );
        let total = clock.elapsed();
        assert!(result.is_err());
        assert!(
            total <= deadline + CHECK_REQUEST_TIMEOUT,
            "the wait took {total:?} for a {deadline:?} deadline"
        );
    }

    /// Always answers with the old version, so only a deadline or an interrupt ends the wait. It fails
    /// the test once it is asked more often than any deadline allows.
    #[derive(Default)]
    struct Never {
        calls: std::sync::atomic::AtomicU64,
    }

    impl Http for Never {
        fn send(&self, request: &Request) -> cidf::Result<cidf::http::Response> {
            let calls = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            assert!(
                calls <= RUNAWAY_LIMIT,
                "runaway: {RUNAWAY_LIMIT} requests without a deadline or an interrupt"
            );
            Ok(cidf::http::Response {
                status: 200,
                headers: Vec::new(),
                body: b"old".to_vec(),
                url: request.url.clone(),
            })
        }
    }

    fn wait_on_a_frozen_clock(
        never: &Never,
        interrupt: Option<&AtomicBool>,
        wait: &dyn Fn(Duration),
    ) {
        let clock = || Duration::ZERO;
        // the sleep between two requests is a loop of waits of its own: count those too
        let waits = std::sync::atomic::AtomicU64::new(0);
        let counted = |delay: Duration| {
            assert!(
                waits.fetch_add(1, Ordering::SeqCst) < RUNAWAY_LIMIT,
                "runaway: {RUNAWAY_LIMIT} waits without a deadline or an interrupt"
            );
            wait(delay);
        };
        let result = wait_for_identity(
            never,
            "https://site.example.com/__release.txt",
            "site",
            Some("new"),
            &["0123456789abcdef0123456789abcdef01234567"],
            Duration::from_secs(120),
            &counted,
            &clock,
            interrupt,
        );
        assert!(result.is_err());
    }

    /// With a clock that never moves and no interrupt the wait has nothing that ends it: the double
    /// must stop the test, not let it run (and, for a double that records, grow) for ever.
    #[test]
    #[should_panic(expected = "runaway")]
    fn a_wait_that_nothing_ends_is_stopped_by_the_request_limit() {
        wait_on_a_frozen_clock(&Never::default(), None, &|_d: Duration| {});
    }

    #[test]
    fn interrupt_is_observed_inside_the_wait() {
        let flag = AtomicBool::new(false);
        let waits_after_signal = Cell::new(0u32);
        let wait = |_d: Duration| {
            if flag.swap(true, Ordering::SeqCst) {
                waits_after_signal.set(waits_after_signal.get() + 1);
            }
        };
        wait_on_a_frozen_clock(&Never::default(), Some(&flag), &wait);
        assert_eq!(
            waits_after_signal.get(),
            0,
            "the wait keeps sleeping after SIGTERM"
        );
    }
}
