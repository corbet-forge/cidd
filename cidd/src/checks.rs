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

/// The most attempts a wait of `deadline` can make. Every attempt but the last is followed by a sleep of
/// at least one second (the intervals start at 1 s; only the last may be cut short by the deadline), so
/// `deadline` seconds, plus the first attempt, plus the cut one, is more than any clock that moves can
/// reach. It exists for a clock that does not move (a sleep that returns at once, a stuck timer): the
/// wait then ends with the deadline's own result instead of asking for ever.
fn attempt_limit(deadline: Duration) -> usize {
    usize::try_from(deadline.as_secs())
        .unwrap_or(usize::MAX - 3)
        .saturating_add(3)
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
    // one slice per second of `total`, plus the cut one: more slices than that means the wait does not
    // spend the time it is given, and the sleep ends as if the deadline had passed
    let mut slices_left = total.as_secs().saturating_add(2);
    while !left.is_zero() {
        if is_interrupted(interrupt) {
            return Err(());
        }
        if slices_left == 0 {
            return Err(());
        }
        slices_left -= 1;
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
                if delay.is_zero() || attempt >= attempt_limit(deadline) {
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
        if delay.is_zero() || attempt >= attempt_limit(deadline) {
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
    ) -> std::result::Result<(), String> {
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
        wait_for_identity(
            never,
            "https://site.example.com/__release.txt",
            "site",
            Some("new"),
            &["0123456789abcdef0123456789abcdef01234567"],
            Duration::from_secs(120),
            &counted,
            &clock,
            interrupt,
        )
    }

    /// A sleep that returns at once and a clock that never moves: nothing but the count of attempts ends
    /// the wait. It ends with the deadline's own message after the bounded number of attempts, and keeps
    /// nothing of the attempts it made.
    #[test]
    fn an_identity_wait_on_a_frozen_clock_ends_after_the_bounded_number_of_attempts() {
        let never = Never::default();
        let result = wait_on_a_frozen_clock(&never, None, &|_d: Duration| {});
        assert_eq!(
            result,
            Err("the new version did not answer within 120 s".to_owned())
        );
        let limit = attempt_limit(Duration::from_secs(120));
        assert_eq!(limit, 123);
        assert_eq!(never.calls.load(Ordering::SeqCst), limit as u64);
    }

    #[test]
    fn a_check_retry_on_a_frozen_clock_ends_after_the_bounded_number_of_attempts() {
        struct Failing(std::sync::atomic::AtomicU64);
        impl Http for Failing {
            fn send(&self, request: &Request) -> cidf::Result<cidf::http::Response> {
                let calls = self.0.fetch_add(1, Ordering::SeqCst) + 1;
                assert!(calls <= RUNAWAY_LIMIT, "runaway: {calls} requests");
                Ok(cidf::http::Response {
                    status: 503,
                    headers: Vec::new(),
                    body: Vec::new(),
                    url: request.url.clone(),
                })
            }
        }
        let http = Failing(std::sync::atomic::AtomicU64::new(0));
        let check = Check {
            url: "https://site.example.com/".to_owned(),
            expect: 200,
            contains: None,
        };
        let waits = std::sync::atomic::AtomicU64::new(0);
        let wait = |_d: Duration| {
            assert!(
                waits.fetch_add(1, Ordering::SeqCst) < RUNAWAY_LIMIT,
                "runaway"
            );
        };
        let result = verify_checks(
            &http,
            &[check],
            "site",
            None,
            Duration::from_secs(120),
            &wait,
            &|| Duration::ZERO,
            None,
        );
        // the last attempt's own message, as when the deadline passes
        assert_eq!(
            result.unwrap_err().to_string(),
            "check: https://site.example.com/ failed: expected status 200, got 503"
        );
        assert_eq!(
            http.0.load(Ordering::SeqCst),
            attempt_limit(Duration::from_secs(120)) as u64
        );
    }

    #[test]
    fn a_sleep_spends_every_slice_of_its_delay_within_the_slice_bound() {
        // the whole delay is slept in slices of one second; the bound on the slices is never reached
        let slept = std::sync::atomic::AtomicU64::new(0);
        let wait = |d: Duration| {
            slept.fetch_add(d.as_millis() as u64, Ordering::SeqCst);
        };
        let result = sleep_interruptible(
            Duration::from_secs(15),
            &wait,
            &|| Duration::ZERO,
            Duration::ZERO,
            Duration::from_secs(1000),
            None,
        );
        assert_eq!(result, Ok(()));
        assert_eq!(slept.load(Ordering::SeqCst), 15_000);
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
        assert!(wait_on_a_frozen_clock(&Never::default(), Some(&flag), &wait).is_err());
        assert_eq!(
            waits_after_signal.get(),
            0,
            "the wait keeps sleeping after SIGTERM"
        );
    }
}
