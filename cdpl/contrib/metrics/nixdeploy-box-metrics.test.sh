#!/usr/bin/env bash
# Fixture tests for cdpl/contrib/metrics/nixdeploy-box-metrics.sh.
# Usage: nixdeploy-box-metrics.test.sh [SCRIPT]

set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
script=${1:-$here/nixdeploy-box-metrics.sh}

rmtree() { [ ! -e "$1" ] || find "$1" -delete; }

tmp=$(mktemp -d)
trap 'rmtree "$tmp"' EXIT

mkdir -p "$tmp/bin" "$tmp/work"

cat > "$tmp/bin/systemctl" <<'EOF'
#!/usr/bin/env bash
case "${1:-}" in
  cat)
    [ $# -eq 2 ] || exit 2
    [ "${WATCH_DECLARED:-0}" = "1" ]
    ;;
  is-active)
    [ $# -eq 3 ] && [ "${2:-}" = "--quiet" ] || exit 2
    [ "${WATCH_ACTIVE:-0}" = "1" ]
    ;;
  *)
    exit 2
    ;;
esac
EOF
chmod 0755 "$tmp/bin/systemctl"

export PATH="$tmp/bin:$PATH"

fail() {
  echo "nixdeploy-box-metrics.test: $*" >&2
  exit 1
}

assert_prom() {
  local name=$1
  local actual=$2
  local expected=$3
  [ -f "$actual" ] || fail "$name: output file missing: $actual"
  [ ! -e "$actual.new" ] || fail "$name: leftover temp file: $actual.new"
  if ! cmp -s "$expected" "$actual"; then
    echo "nixdeploy-box-metrics.test: $name: output mismatch:" >&2
    diff -u "$expected" "$actual" >&2 || true
    exit 1
  fi
}

# Case 1: fractional recordedAt floored + watch unit declared & active (1)
printf '{"recordedAt":1700000123.75}\n' > "$tmp/work/case1.json"
cat > "$tmp/work/case1.expected" <<'EOF'
# TYPE corbet_nixdeploy_converged_recorded_timestamp_seconds gauge
corbet_nixdeploy_converged_recorded_timestamp_seconds 1700000123
# TYPE corbet_nixdeploy_watch_active gauge
corbet_nixdeploy_watch_active 1
EOF
WATCH_DECLARED=1 WATCH_ACTIVE=1 "$script" "$tmp/work/case1.prom" "$tmp/work/case1.json"
assert_prom "case1-active-fractional" "$tmp/work/case1.prom" "$tmp/work/case1.expected"

# Case 2: integer recordedAt + watch unit declared & inactive (0)
printf '{"recordedAt":1700000200}\n' > "$tmp/work/case2.json"
cat > "$tmp/work/case2.expected" <<'EOF'
# TYPE corbet_nixdeploy_converged_recorded_timestamp_seconds gauge
corbet_nixdeploy_converged_recorded_timestamp_seconds 1700000200
# TYPE corbet_nixdeploy_watch_active gauge
corbet_nixdeploy_watch_active 0
EOF
WATCH_DECLARED=1 WATCH_ACTIVE=0 "$script" "$tmp/work/case2.prom" "$tmp/work/case2.json" "custom-watch.service"
assert_prom "case2-inactive-integer" "$tmp/work/case2.prom" "$tmp/work/case2.expected"

# Case 3: converged JSON without recordedAt ({} -> 0) + watch unit absent
printf '{}\n' > "$tmp/work/case3.json"
cat > "$tmp/work/case3.expected" <<'EOF'
# TYPE corbet_nixdeploy_converged_recorded_timestamp_seconds gauge
corbet_nixdeploy_converged_recorded_timestamp_seconds 0
EOF
WATCH_DECLARED=0 WATCH_ACTIVE=0 "$script" "$tmp/work/case3.prom" "$tmp/work/case3.json"
assert_prom "case3-absent-unit-missing-field" "$tmp/work/case3.prom" "$tmp/work/case3.expected"

# Case 4: converged file absent + watch unit declared & active -> only watch_active 1
cat > "$tmp/work/case4.expected" <<'EOF'
# TYPE corbet_nixdeploy_watch_active gauge
corbet_nixdeploy_watch_active 1
EOF
WATCH_DECLARED=1 WATCH_ACTIVE=1 "$script" "$tmp/work/case4.prom" "$tmp/work/does-not-exist.json"
assert_prom "case4-missing-converged-active" "$tmp/work/case4.prom" "$tmp/work/case4.expected"

# Case 5: converged file empty (0 bytes) + watch unit absent -> empty .prom atomically, no .new
: > "$tmp/work/case5.json"
: > "$tmp/work/case5.expected"
WATCH_DECLARED=0 WATCH_ACTIVE=0 "$script" "$tmp/work/case5.prom" "$tmp/work/case5.json"
assert_prom "case5-empty-all" "$tmp/work/case5.prom" "$tmp/work/case5.expected"
[ ! -s "$tmp/work/case5.prom" ] || fail "case5-empty-all: expected 0-byte .prom"

# Case 6: usage error (0 args or 4 args -> exit 2 with usage: on stderr)
set +e
"$script" >"$tmp/work/err0.out" 2>"$tmp/work/err0.err"
rc0=$?
"$script" a b c d >"$tmp/work/err4.out" 2>"$tmp/work/err4.err"
rc4=$?
set -e

[ "$rc0" -eq 2 ] || fail "case6-0-args: expected exit 2, got $rc0"
grep -q 'usage:' "$tmp/work/err0.err" || fail "case6-0-args: expected 'usage:' on stderr"
[ ! -s "$tmp/work/err0.out" ] || fail "case6-0-args: expected empty stdout"

[ "$rc4" -eq 2 ] || fail "case6-4-args: expected exit 2, got $rc4"
grep -q 'usage:' "$tmp/work/err4.err" || fail "case6-4-args: expected 'usage:' on stderr"
[ ! -s "$tmp/work/err4.out" ] || fail "case6-4-args: expected empty stdout"

echo "nixdeploy-box-metrics: all 6 cases passed"
