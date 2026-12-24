//! `nixdeploy watch`: the subscriber side of the event channel.
//!
//! One long-lived process per machine holds an SSE subscription to the site's notifier and
//! runs the ordinary receiver pipeline whenever the signed channel changes. It is the same
//! `receive` code, not a second implementation: the event is a doorbell, and every decision
//! is still made against a freshly fetched and verified signed pointer (`receive.rs`).
//!
//! Two properties are load-bearing:
//!
//! 1. **The channel is not the floor.** A stream that cannot be held, or that ends, is
//!    followed by one recovery read of the signed pointer (the same `receive` run) and an
//!    exponential backoff before reconnecting. A node whose notifier is gone therefore still
//!    converges, at a bounded delay, with no timer configured anywhere. This is `design.md`'s
//!    "push is an accelerator, pull is the floor" with the accelerator made the normal path.
//! 2. **Nothing from the stream is trusted.** The event body is logged and otherwise ignored;
//!    the run that follows fetches the pointer itself and verifies the release signature. A
//!    notifier that lies cannot make this machine activate anything unsigned.
//!
//! A switch does not restart this process, which may be the one performing it. So after every
//! finished run it asks systemd what its unit starts today, and when that is no longer what it was
//! at the start (another binary, another config), it ends and systemd starts the new one.
//!
//! The read timeout is deliberately shorter than the notifier's heartbeat interval times
//! three: a silently dead TCP connection (no FIN, no RST) is indistinguishable from an idle
//! one without it, and "idle" is the normal state of this channel.

use std::io::{BufRead, BufReader};
use std::ops::ControlFlow;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use crate::receive;

/// Maximum bytes accepted for one event. The pointer is a few KiB; a broken or hostile
/// server must not be able to grow this process without bound.
const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;

/// The notifier's heartbeat is 15 s in the shipped deployment. Three missed beats is a dead
/// link, not a slow one.
pub const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Reconnect backoff: 1 s doubling to 60 s. A channel that is down for an hour costs one
/// head read per minute, which is the bounded price of having no timer at all.
pub const BACKOFF_START: Duration = Duration::from_secs(1);
pub const BACKOFF_MAX: Duration = Duration::from_secs(60);

/// A parsed SSE event: the assembled `data` lines. `event`/`id` are not used for decisions but
/// keep the parser honest about the protocol.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Event {
    pub event: String,
    pub id: String,
    pub data: String,
}

/// Feeds one SSE line into a partially built event. Returns `Some(event)` when a blank line
/// completes it; `None` while it is still being assembled or when the line is a comment.
///
/// This is a free function so the wire format can be tested without a socket, which is the
/// part that would otherwise only be exercised by a live notifier.
pub fn feed(line: &str, current: &mut Event) -> Option<Event> {
    if line.is_empty() {
        if current.data.is_empty() {
            // An event with no data is not an event (SSE ignores it). Heartbeats arrive as
            // comments and never reach here.
            *current = Event::default();
            return None;
        }
        let done = std::mem::take(current);
        return Some(done);
    }
    if line.starts_with(':') {
        // Comment, including `: keepalive`.
        return None;
    }
    let (field, value) = match line.split_once(':') {
        Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
        None => (line, ""),
    };
    match field {
        "data" => {
            if !current.data.is_empty() {
                current.data.push('\n');
            }
            current.data.push_str(value);
        }
        "event" => current.event = value.to_string(),
        "id" => current.id = value.to_string(),
        // `retry:` and unknown fields are deliberately ignored: the backoff is this file's
        // policy, not the server's.
        _ => {}
    }
    None
}

/// Reads one subscription to its end, calling `on_event` for every complete event; `Break` from it
/// ends the subscription like a clean end of the stream.
///
/// Returns `(connected, result)`: whether a stream was established at all, and `Ok(())` on a
/// clean end of stream / an error for anything else. Both endings mean "reconnect"; the
/// `connected` flag is what tells the caller whether the backoff may start over. A channel
/// that accepts a connection and then drops it after a week must not resume at the ceiling a
/// previous outage left it at.
fn subscribe_once(
    url: &str,
    mut on_event: impl FnMut(&Event) -> ControlFlow<()>,
) -> (bool, Result<(), String>) {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(READ_TIMEOUT)
        .build();
    let response = match agent.get(url).set("accept", "text/event-stream").call() {
        Ok(response) => response,
        Err(error) => return (false, Err(format!("subscribing to {}: {}", url, error))),
    };
    if response.status() != 200 {
        return (
            false,
            Err(format!(
                "subscribing to {}: status {}",
                url,
                response.status()
            )),
        );
    }
    let mut reader = BufReader::new(response.into_reader());
    let mut current = Event::default();
    let mut line = String::new();
    loop {
        line.clear();
        let n = match reader.read_line(&mut line) {
            Ok(n) => n,
            Err(error) => return (true, Err(format!("reading {}: {}", url, error))),
        };
        if n == 0 {
            return (true, Ok(()));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if current.data.len() + trimmed.len() > MAX_EVENT_BYTES {
            return (
                true,
                Err(format!(
                    "event from {} exceeds {} bytes; reconnecting",
                    url, MAX_EVENT_BYTES
                )),
            );
        }
        if let Some(event) = feed(trimmed, &mut current) {
            if on_event(&event).is_break() {
                return (true, Ok(()));
            }
        }
    }
}

/// What the watcher does on the machine, apart from holding the subscription.
trait Host {
    /// Runs the receiver once, to its end.
    fn receive(&self, config_path: &Path);
    /// What this process's unit starts today. `Ok(None)` when no unit started this process.
    fn unit_command(&self) -> Result<Option<String>, String>;
}

struct RealHost;

impl Host for RealHost {
    /// Prints the outcome in the journal. The watcher does not interpret it: `receive` already
    /// reports, gates and rolls back by itself.
    fn receive(&self, config_path: &Path) {
        let outcome = receive::run(config_path);
        match serde_json::to_string(&outcome) {
            Ok(json) => println!("nixdeploy watch: {}", json),
            Err(_) => println!("nixdeploy watch: outcome {:?}", outcome),
        }
    }

    fn unit_command(&self) -> Result<Option<String>, String> {
        // systemd names the process it executed: a watcher started by hand inside some other
        // unit must not take that unit for its own.
        let own_pid = std::process::id().to_string();
        if std::env::var("SYSTEMD_EXEC_PID").ok().as_deref() != Some(own_pid.as_str()) {
            return Ok(None);
        }
        let cgroup = std::fs::read_to_string("/proc/self/cgroup")
            .map_err(|e| format!("reading /proc/self/cgroup: {}", e))?;
        let (unit, user) =
            own_unit(&cgroup).ok_or_else(|| format!("no service in {:?}", cgroup.trim()))?;
        let mut command = Command::new("systemctl");
        if user {
            command.arg("--user");
        }
        let output = command
            .args(["show", "--property=ExecStart", "--value", unit])
            .output()
            .map_err(|e| format!("systemctl show {}: {}", unit, e))?;
        let shown = String::from_utf8_lossy(&output.stdout);
        match started_command(&shown) {
            Some(command) if output.status.success() => Ok(Some(command.to_string())),
            _ => Err(format!(
                "systemctl show {}: {}, no command in {:?}",
                unit,
                output.status,
                shown.trim()
            )),
        }
    }
}

/// The service this process runs in, from `/proc/self/cgroup`, and whether it is a user's.
fn own_unit(cgroup: &str) -> Option<(&str, bool)> {
    let path = cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
    let unit = path.rsplit('/').next()?;
    unit.ends_with(".service")
        .then(|| (unit, path.contains("/user@")))
}

/// The program and its arguments from systemd's `ExecStart` value
/// (`{ path=… ; argv[]=… ; ignore_errors=no ; start_time=… }`), without what changes with every start.
fn started_command(shown: &str) -> Option<&str> {
    let (_, rest) = shown.split_once("argv[]=")?;
    let (command, _) = rest.split_once(" ; ")?;
    (!command.is_empty()).then_some(command)
}

/// Whether this process's unit still starts what it started when this process began.
struct Successor<'a> {
    host: &'a dyn Host,
    /// Its command at the start; `None` outside a unit, and until systemd has answered once.
    started_as: Option<String>,
}

impl<'a> Successor<'a> {
    fn new(host: &'a dyn Host) -> Self {
        let mut this = Self {
            host,
            started_as: None,
        };
        this.started_as = this.ask();
        this
    }

    /// Not knowing is no reason to end: the watcher goes on, and says so.
    fn ask(&self) -> Option<String> {
        self.host.unit_command().unwrap_or_else(|detail| {
            eprintln!(
                "nixdeploy watch: what the unit starts today is unknown ({})",
                detail
            );
            None
        })
    }

    /// One receiver run, to its end; then `Break` when the unit starts something else by now.
    fn run(&mut self, config_path: &Path) -> ControlFlow<()> {
        if self.started_as.is_none() {
            self.started_as = self.ask();
        }
        self.host.receive(config_path);
        match (&self.started_as, self.ask()) {
            (Some(started_as), Some(today)) if *started_as != today => {
                println!(
                    "nixdeploy watch: the unit starts {} now; ending so that it is started",
                    today
                );
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        }
    }
}

/// The whole watcher. Returns only when its unit starts something else by now (`Successor`): a
/// config that cannot be read is retried, because a transient read error at boot must not leave the
/// machine without a trigger.
pub fn run(config_path: &Path) {
    run_with(config_path, &RealHost)
}

fn run_with(config_path: &Path, host: &dyn Host) {
    let mut successor = Successor::new(host);
    let mut announced = false;
    let mut backoff = BACKOFF_START;
    loop {
        let url = match receive::load_config(config_path) {
            Ok(cfg) => match cfg.notify.as_ref() {
                Some(notify) => notify.url.clone(),
                None => {
                    eprintln!(
                        "nixdeploy watch: {} has no notify.url; a watcher needs a channel to \
                         subscribe to (use `nixdeploy receive` for a timer-driven receiver)",
                        config_path.display()
                    );
                    std::process::exit(64);
                }
            },
            Err(detail) => {
                eprintln!(
                    "nixdeploy watch: reading {}: {}; retrying in {:?}",
                    config_path.display(),
                    detail,
                    backoff
                );
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(BACKOFF_MAX);
                continue;
            }
        };
        if !announced {
            println!("nixdeploy watch: subscribing to {}", url);
            announced = true;
        }
        let started = std::time::Instant::now();
        let mut replaced = false;
        let (connected, result) = subscribe_once(&url, |event| {
            // The body is evidence that something changed, never authority: the run below
            // re-reads and verifies the signed pointer. Its size is logged because a sudden
            // change there is the first symptom of a publisher writing the wrong file.
            println!(
                "nixdeploy watch: channel event ({} bytes) after {:?}; converging",
                event.data.len(),
                started.elapsed()
            );
            let next = successor.run(config_path);
            replaced = next.is_break();
            next
        });
        if replaced {
            return;
        }
        match result {
            Ok(()) => eprintln!("nixdeploy watch: the subscription ended; re-reading the head"),
            Err(detail) => eprintln!("nixdeploy watch: {}; re-reading the head", detail),
        }
        // The pull floor: one verified read after every lost subscription, before the wait.
        // When the notifier is up again its first event triggers a run anyway; this read is
        // what keeps a machine converging while it is not.
        if successor.run(config_path).is_break() {
            return;
        }
        // A stream that was actually established and held for a while resets the backoff: the
        // wait is for a channel that cannot be reached, not a penalty carried by a machine that
        // reconnects once a week. A server that accepts and immediately closes is NOT a healthy
        // channel, so that case keeps doubling (otherwise a broken notifier would be hit once a
        // second forever).
        let held = connected && started.elapsed() >= Duration::from_secs(30);
        backoff = if held {
            BACKOFF_START
        } else {
            (backoff * 2).min(BACKOFF_MAX)
        };
        std::thread::sleep(backoff);
    }
}

pub const USAGE: &str = "\
nixdeploy watch -config PATH

  Holds a subscription to the signed-head event channel named by `notify.url` in
  the receiver config and runs the ordinary receive pipeline on every event.

  No timer is required. A subscription that cannot be held, or that ends, is
  followed by one verified read of the signed pointer and an exponential backoff
  (1 s .. 60 s) before reconnecting.

  Started by systemd, it ends with 0 after a run when its unit starts another
  binary or config by then; Restart=always in the unit starts the new one.";

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::io::Write;
    use std::net::TcpListener;

    const OLD: &str = "/nix/store/a-nixdeploy-1/bin/nixdeploy watch -config /nix/store/a.json";
    const NEW: &str = "/nix/store/b-nixdeploy-2/bin/nixdeploy watch -config /nix/store/a.json";

    /// A machine whose unit command after the n-th run is `after_run[n]` (the last one from then
    /// on). It counts the runs that reached their end.
    struct FakeHost {
        after_run: Vec<Result<Option<String>, String>>,
        finished: RefCell<usize>,
    }

    impl FakeHost {
        fn new(after_run: &[Result<Option<&str>, &str>]) -> Self {
            Self {
                after_run: after_run
                    .iter()
                    .map(|answer| match answer {
                        Ok(command) => Ok(command.map(str::to_string)),
                        Err(detail) => Err(detail.to_string()),
                    })
                    .collect(),
                finished: RefCell::new(0),
            }
        }
    }

    impl Host for FakeHost {
        fn receive(&self, _: &Path) {
            *self.finished.borrow_mut() += 1;
        }

        fn unit_command(&self) -> Result<Option<String>, String> {
            let finished = *self.finished.borrow();
            self.after_run[finished.min(self.after_run.len() - 1)].clone()
        }
    }

    /// A config whose channel sends `events` events on one connection and then ends the stream.
    fn channel(tag: &str, events: usize) -> std::path::PathBuf {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/events", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut request = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while request.read_line(&mut line).unwrap_or(0) > 2 {
                    line.clear();
                }
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n");
                for _ in 0..events {
                    let _ = stream.write_all(b"data: head\n\n");
                }
            }
        });
        let path = std::env::temp_dir().join(format!(
            "nixdeploy-watch-{}-{}.json",
            tag,
            std::process::id()
        ));
        let config = serde_json::json!({
            "manifest": { "url": "https://example.org/manifest.json", "publicKey": "k:AAAA" },
            "stateDirectory": "/var/lib/nixdeploy",
            "maxInplaceDeltaBytes": 1,
            "nixBinary": "/run/current-system/sw/bin/nix",
            "plane": { "name": "nixos", "backend": "nixos" },
            "activation": { "activate": "a", "currentPath": "c", "rollback": "r" },
            "notify": { "url": url }
        });
        std::fs::write(&path, config.to_string()).unwrap();
        path
    }

    #[test]
    fn a_changed_unit_ends_the_watcher_after_the_run_that_changed_it() {
        let host = FakeHost::new(&[Ok(Some(OLD)), Ok(Some(NEW))]);
        let config = channel("changed", 3);
        run_with(&config, &host);
        std::fs::remove_file(&config).unwrap();
        // The run was finished, and the two events behind it are left to the new process.
        assert_eq!(*host.finished.borrow(), 1);
    }

    #[test]
    fn an_unchanged_unit_keeps_the_watcher() {
        let host = FakeHost::new(&[Ok(Some(OLD)), Ok(Some(OLD)), Ok(Some(OLD)), Ok(Some(NEW))]);
        let config = channel("unchanged", 5);
        run_with(&config, &host);
        std::fs::remove_file(&config).unwrap();
        assert_eq!(*host.finished.borrow(), 3);
    }

    #[test]
    fn the_read_after_a_lost_subscription_ends_it_too() {
        let host = FakeHost::new(&[Ok(Some(OLD)), Ok(Some(NEW))]);
        let config = channel("lost", 0);
        run_with(&config, &host);
        std::fs::remove_file(&config).unwrap();
        assert_eq!(*host.finished.borrow(), 1);
    }

    #[test]
    fn an_unknown_unit_command_never_ends_the_watcher() {
        // Unknown at the start: the first answer is what later ones are compared with.
        let host = FakeHost::new(&[
            Err("no bus"),
            Ok(Some(NEW)),
            Err("no bus"),
            Ok(None),
            Ok(Some(NEW)),
            Ok(Some(OLD)),
        ]);
        let config = channel("unknown", 9);
        run_with(&config, &host);
        std::fs::remove_file(&config).unwrap();
        assert_eq!(*host.finished.borrow(), 5);
    }

    #[test]
    fn the_own_unit_comes_from_the_cgroup() {
        assert_eq!(
            own_unit("0::/system.slice/nixdeploy-receiver-watch.service\n"),
            Some(("nixdeploy-receiver-watch.service", false))
        );
        assert_eq!(
            own_unit("0::/user.slice/user-1000.slice/user@1000.service/app.slice/w.service\n"),
            Some(("w.service", true))
        );
        assert_eq!(own_unit("0::/user.slice/session-3.scope\n"), None);
        assert_eq!(own_unit("1:cpu:/a.service\n"), None);
    }

    #[test]
    fn the_command_is_read_without_what_changes_with_every_start() {
        let shown = format!(
            "{{ path=/nix/store/a-nixdeploy-1/bin/nixdeploy ; argv[]={} ; ignore_errors=no ; \
             start_time=[Thu 2026-12-24 20:00:00 UTC] ; stop_time=[n/a] ; pid=7 ; code=(null) ; \
             status=0/0 }}\n",
            OLD
        );
        assert_eq!(started_command(&shown), Some(OLD));
        assert_eq!(started_command("\n"), None);
    }

    fn collect(stream: &str) -> Vec<Event> {
        let mut events = Vec::new();
        let mut current = Event::default();
        for line in stream.split('\n') {
            if let Some(event) = feed(line, &mut current) {
                events.push(event);
            }
        }
        events
    }

    #[test]
    fn a_multiline_data_block_is_one_event() {
        let events = collect("event: head\nid: 7\ndata: {\"a\":\ndata: 1}\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "head");
        assert_eq!(events[0].id, "7");
        assert_eq!(events[0].data, "{\"a\":\n1}");
    }

    #[test]
    fn heartbeats_and_comments_do_not_complete_an_event() {
        let events = collect(": keepalive\n\n: keepalive\n\n");
        assert!(events.is_empty());
    }

    #[test]
    fn a_blank_line_without_data_is_ignored() {
        let events = collect("\n\nevent: head\n\n");
        assert!(events.is_empty());
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let mut backoff = BACKOFF_START;
        let mut seen = Vec::new();
        for _ in 0..10 {
            seen.push(backoff.as_secs());
            backoff = (backoff * 2).min(BACKOFF_MAX);
        }
        assert_eq!(seen[0], 1);
        assert_eq!(seen[1], 2);
        assert_eq!(seen[2], 4);
        assert_eq!(*seen.last().unwrap(), BACKOFF_MAX.as_secs());
    }
}
