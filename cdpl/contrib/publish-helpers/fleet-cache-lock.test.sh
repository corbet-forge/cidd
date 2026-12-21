#!/bin/sh
set -eu

script_dir=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
test_root=$(mktemp -d "${TMPDIR:-/tmp}/fleet-cache-lock-test.XXXXXX")
lock="$test_root/lock"
independent_lock="$test_root/independent-lock"
stale_lock="$test_root/stale-lock"
owner_ready="$test_root/owner-ready"
owner_release="$test_root/owner-release"
owner_pid=

cleanup() {
  if [ -n "$owner_pid" ]; then
    kill "$owner_pid" 2>/dev/null || true
    wait "$owner_pid" 2>/dev/null || true
  fi
  rm -f "$lock/owner" "$independent_lock/owner" "$stale_lock/owner" "$owner_ready" \
    "$owner_release" "$test_root/contender.log" \
    "$test_root/heartbeat-lifecycle.sh" "$test_root/heartbeat.log"
  rmdir "$lock" 2>/dev/null || true
  rmdir "$independent_lock" 2>/dev/null || true
  rmdir "$stale_lock" 2>/dev/null || true
  rmdir "$test_root" 2>/dev/null || true
}
trap cleanup EXIT INT TERM

. "$script_dir/fleet-cache-lock.sh"
mkdir "$lock"
fleet_cache_lock_has_recent_heartbeat "$lock" 300
old_mtime=$(( $(date +%s) - 301 ))
touch -d "@$old_mtime" "$lock"
if fleet_cache_lock_has_recent_heartbeat "$lock" 300; then
  echo "fleet cache lock test: stale heartbeat reported fresh" >&2
  exit 1
fi
rmdir "$lock"

(
  . "$script_dir/fleet-cache-lock.sh"
  FLEET_CACHE_LOCK="$lock"
  FLEET_LOCK_WAIT_TIMEOUT=10
  FLEET_LOCK_HEARTBEAT_INTERVAL=1
  FLEET_LOCK_RETRY_INTERVAL=1
  acquire_fleet_cache_lock
  : > "$owner_ready"
  owner_wait=0
  while [ ! -f "$owner_release" ] && [ "$owner_wait" -lt 300 ]; do
    sleep 0.1
    owner_wait=$((owner_wait + 1))
  done
) &
owner_pid=$!

i=0
while [ ! -f "$owner_ready" ] && [ "$i" -lt 20 ]; do
  sleep 1
  i=$((i + 1))
done
[ -f "$owner_ready" ]

# The realization and cache-writer leases use the same proven primitive but
# intentionally different paths. A short cache handoff can therefore proceed
# while the one compute-heavy realizer remains single-flight.
(
  . "$script_dir/fleet-cache-lock.sh"
  FLEET_CACHE_LOCK="$independent_lock"
  FLEET_LOCK_WAIT_TIMEOUT=1
  FLEET_LOCK_HEARTBEAT_INTERVAL=1
  FLEET_LOCK_RETRY_INTERVAL=1
  acquire_fleet_cache_lock
  fleet_cache_lock_assert_owned
  release_fleet_cache_lock
)

set +e
(
  . "$script_dir/fleet-cache-lock.sh"
  FLEET_CACHE_LOCK="$lock"
  FLEET_LOCK_WAIT_TIMEOUT=1
  FLEET_LOCK_HEARTBEAT_INTERVAL=1
  FLEET_LOCK_RETRY_INTERVAL=1
  acquire_fleet_cache_lock
) > "$test_root/contender.log" 2>&1
contender_status=$?
set -e
[ "$contender_status" -eq 75 ]
grep -q 'timed out.*active fleet cache writer' "$test_root/contender.log"

: > "$owner_release"
wait "$owner_pid"
owner_pid=

(
  . "$script_dir/fleet-cache-lock.sh"
  FLEET_CACHE_LOCK="$lock"
  FLEET_LOCK_WAIT_TIMEOUT=1
  FLEET_LOCK_HEARTBEAT_INTERVAL=1
  FLEET_LOCK_RETRY_INTERVAL=1
  acquire_fleet_cache_lock
  [ -f "$lock/owner" ]
)

# A released heartbeat must reap its sleep child and close inherited output
# pipes immediately. The job runner otherwise waits for the default 60-second sleep
# even after every contract check has reported its result.
cat > "$test_root/heartbeat-lifecycle.sh" <<'EOF'
#!/bin/sh
set -eu
. "$1"
FLEET_CACHE_LOCK=$2
FLEET_LOCK_HEARTBEAT_INTERVAL=60
acquire_fleet_cache_lock
heartbeat_pid=$lock_heartbeat_pid
heartbeat_sleep=
attempt=0
while [ "$attempt" -lt 100 ]; do
  heartbeat_sleep=$(cat "/proc/$heartbeat_pid/task/$heartbeat_pid/children")
  [ -z "$heartbeat_sleep" ] || break
  sleep 0.01
  attempt=$((attempt + 1))
done
set -- $heartbeat_sleep
[ "$#" -eq 1 ]
sleep_pid=$1
release_fleet_cache_lock
[ ! -e "/proc/$heartbeat_pid" ]
[ ! -e "/proc/$sleep_pid" ]
printf 'heartbeat child reaped and output closed\n'
EOF
if ! timeout 5 sh -c 'sh "$1" "$2" "$3" | cat' sh \
  "$test_root/heartbeat-lifecycle.sh" "$script_dir/fleet-cache-lock.sh" "$independent_lock" \
  > "$test_root/heartbeat.log"; then
  echo "fleet cache lock test: released heartbeat held the output pipe open" >&2
  exit 1
fi
grep -Fq 'heartbeat child reaped and output closed' "$test_root/heartbeat.log"

# A stale lock whose recorded owner is dead is reclaimed once its mtime is
# older than the orphan grace period.
mkdir "$stale_lock"
printf '999999999:1:%s\n' "$(date +%s)" > "$stale_lock/owner"
stale_mtime=$(( $(date +%s) - 5 ))
touch -d "@$stale_mtime" "$stale_lock"
(
  . "$script_dir/fleet-cache-lock.sh"
  FLEET_CACHE_LOCK="$stale_lock"
  FLEET_LOCK_WAIT_TIMEOUT=5
  FLEET_LOCK_ORPHAN_GRACE=1
  FLEET_LOCK_HEARTBEAT_INTERVAL=1
  FLEET_LOCK_RETRY_INTERVAL=1
  acquire_fleet_cache_lock
  fleet_cache_lock_assert_owned
  release_fleet_cache_lock
) > "$test_root/stale.log" 2>&1
grep -Fq 'stealing stale fleet cache lock' "$test_root/stale.log"

printf 'fleet cache lock contention: passed\n'
