#!/bin/sh
# Shared, crash-recoverable lease for the fleet pipeline jobs.

fleet_cache_lock_has_recent_heartbeat() {
  heartbeat_lock=$1
  heartbeat_grace=$2
  case "$heartbeat_grace" in
    ''|*[!0-9]*) return 2 ;;
  esac
  [ -d "$heartbeat_lock" ] || return 1
  heartbeat_mtime=$(stat -c %Y "$heartbeat_lock" 2>/dev/null || true)
  case "$heartbeat_mtime" in
    ''|*[!0-9]*) return 1 ;;
  esac
  heartbeat_age=$(( $(date +%s) - heartbeat_mtime ))
  # A future mtime is conservative: clock skew must not let a contender steal
  # a lease whose owner may still be writing the shared cache.
  [ "$heartbeat_age" -le "$heartbeat_grace" ]
}

fleet_cache_lock_assert_owned() {
  asserted_lock="${FLEET_CACHE_LOCK:-/var/lib/nixdeploy/locks/fleet-lock}"
  [ -n "${lock_owner:-}" ] || {
    echo "fleet cache writer lease is not owned by this process" >&2
    return 1
  }
  [ -f "$asserted_lock/owner" ] || {
    echo "fleet cache writer lease owner record is absent" >&2
    return 1
  }
  [ "$(cat "$asserted_lock/owner")" = "$lock_owner" ] || {
    echo "fleet cache writer lease belongs to another process" >&2
    return 1
  }
}

acquire_fleet_cache_lock() {
  LOCK="${FLEET_CACHE_LOCK:-/var/lib/nixdeploy/locks/fleet-lock}"
  # The lease lives in the host's declared locks directory (tmpfiles, 0770), not
  # in the retired plain file cache. A fresh pod may not have it yet, so create
  # the parent with the same mode before the atomic mkdir; an existing directory
  # is left untouched.
  LOCK_PARENT=$(dirname -- "$LOCK")
  mkdir -p -m 0770 -- "$LOCK_PARENT" 2>/dev/null || true
  LOCK_WAIT_TIMEOUT="${FLEET_LOCK_WAIT_TIMEOUT:-600}"
  LOCK_ORPHAN_GRACE="${FLEET_LOCK_ORPHAN_GRACE:-300}"
  LOCK_HEARTBEAT_INTERVAL="${FLEET_LOCK_HEARTBEAT_INTERVAL:-60}"
  LOCK_RETRY_INTERVAL="${FLEET_LOCK_RETRY_INTERVAL:-5}"
  lock_start=$(cut -d ' ' -f22 "/proc/$$/stat" 2>/dev/null || true)
  case "$lock_start" in
    ''|*[!0-9]*) echo "cannot identify fleet cache lock owner" >&2; exit 1 ;;
  esac
  lock_owner="$$:$lock_start:$(date +%s)"
  lock_heartbeat_pid=

  fleet_cache_lock_owner_alive() {
    [ -f "$LOCK/owner" ] || return 1
    recorded_owner=$(cat "$LOCK/owner")
    recorded_pid=${recorded_owner%%:*}
    recorded_rest=${recorded_owner#*:}
    recorded_start=${recorded_rest%%:*}
    case "$recorded_pid" in ''|*[!0-9]*) return 1 ;; esac
    case "$recorded_start" in ''|*[!0-9]*) return 1 ;; esac
    [ -r "/proc/$recorded_pid/stat" ] || return 1
    [ "$(cut -d ' ' -f3 "/proc/$recorded_pid/stat")" != Z ] || return 1
    [ "$(cut -d ' ' -f22 "/proc/$recorded_pid/stat")" = "$recorded_start" ]
  }

  release_fleet_cache_lock() {
    if [ -n "$lock_heartbeat_pid" ]; then
      kill "$lock_heartbeat_pid" 2>/dev/null || true
      wait "$lock_heartbeat_pid" 2>/dev/null || true
      lock_heartbeat_pid=
    fi
    if [ -f "$LOCK/owner" ] && [ "$(cat "$LOCK/owner")" = "$lock_owner" ]; then
      rm -f "$LOCK/owner"
      rmdir "$LOCK" 2>/dev/null || true
    fi
  }

  start_fleet_cache_lock_heartbeat() {
    printf '%s\n' "$lock_owner" > "$LOCK/owner"
    (
      heartbeat_sleep_pid=
      stop_heartbeat_sleep() {
        if [ -n "$heartbeat_sleep_pid" ]; then
          kill "$heartbeat_sleep_pid" 2>/dev/null || true
          wait "$heartbeat_sleep_pid" 2>/dev/null || true
          heartbeat_sleep_pid=
        fi
      }
      # An asynchronous sleep lets the shell process TERM immediately. Reap
      # that owned child on exit so it cannot keep the job runner's output pipe open
      # for the remainder of the heartbeat interval after releasing a lease.
      trap stop_heartbeat_sleep EXIT
      trap 'exit 0' HUP INT TERM
      while :; do
        sleep "$LOCK_HEARTBEAT_INTERVAL" &
        heartbeat_sleep_pid=$!
        wait "$heartbeat_sleep_pid" || break
        heartbeat_sleep_pid=

        if ! fleet_cache_lock_owner_alive; then
          # Do not remove the lease immediately: an abruptly killed shell can
          # leave a foreground `nix copy` child writing the cache.  Stop the
          # heartbeat and let the next owner observe the orphan grace period.
          exit 0
        fi
        touch "$LOCK"
      done
    ) &
    lock_heartbeat_pid=$!
    trap release_fleet_cache_lock EXIT
    trap 'exit 129' HUP
    trap 'exit 130' INT
    trap 'exit 143' TERM
  }

  waited=0
  announced_wait=false
  while ! mkdir "$LOCK" 2>/dev/null; do
    # The directory may have disappeared between mkdir(2) and inspection. Retry
    # immediately rather than manufacturing a stale-lock decision from no lock.
    [ -d "$LOCK" ] || continue

    if fleet_cache_lock_owner_alive; then
      wait_reason="active fleet cache writer"
    else
      lock_mtime=$(stat -c %Y "$LOCK" 2>/dev/null || true)
      case "$lock_mtime" in
        ''|*[!0-9]*) continue ;;
      esac
      lock_age=$(( $(date +%s) - lock_mtime ))
      if [ "$lock_age" -gt "$LOCK_ORPHAN_GRACE" ]; then
        # Rename is the stale-lock claim: only one contender can move this exact
        # directory away, so a second contender cannot delete a new owner's file.
        stale_lock="${LOCK}.stale.$$"
        if mv -T "$LOCK" "$stale_lock" 2>/dev/null; then
          echo "stealing stale fleet cache lock"
          rm -f "$stale_lock/owner"
          rmdir "$stale_lock" 2>/dev/null || true
        fi
        continue
      fi
      wait_reason="cancelled fleet cache writer grace period"
    fi

    if [ "$waited" -ge "$LOCK_WAIT_TIMEOUT" ]; then
      echo "timed out after ${waited}s waiting for $wait_reason" >&2
      exit 75
    fi
    if [ "$announced_wait" = false ]; then
      echo "waiting for $wait_reason"
      announced_wait=true
    fi
    sleep "$LOCK_RETRY_INTERVAL"
    waited=$((waited + LOCK_RETRY_INTERVAL))
  done
  start_fleet_cache_lock_heartbeat
}
