#!/usr/bin/env bash
# Test suite for cdpl/contrib/metrics/nixdeploy-metrics.sh.
# Usage: nixdeploy-metrics.test.sh [SCRIPT]
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
bin=${1:-"$here/nixdeploy-metrics.sh"}

fail() { echo "FAIL: $*" >&2; exit 1; }
rmtree() { [ ! -e "$1" ] || find "$1" -delete; }

tmp=$(mktemp -d)
trap 'rmtree "$tmp"' EXIT

# Deterministic stub date: fixed epoch for `date +%s`, delegating `-d ...` to real date.
real_date=$(command -v date)
stub_bin="$tmp/bin"
mkdir -p "$stub_bin"
cat > "$stub_bin/date" <<EOF
#!/usr/bin/env bash
if [ "\$#" -eq 1 ] && [ "\$1" = "+%s" ]; then
  printf '1700000500\n'
  exit 0
fi
exec "$real_date" "\$@"
EOF
chmod 0755 "$stub_bin/date"
export PATH="$stub_bin:$PATH"

offline_url="file:///nixdeploy-metrics-check-no-such-manifest.json"

fixture() {
  # $1 = directory to fill with var/lib/nixdeploy/converged-nixos.json
  mkdir -p "$1/var/lib/nixdeploy"
  printf '%s\n' '{"version":1,"plane":"nixos","target":"/nix/store/00000000000000000000000000000000-system","deploymentSetId":"sha256:aa","sourceRepository":"r","sourceRevision":"aabbcc","recordedAt":1700000000}' > "$1/var/lib/nixdeploy/converged-nixos.json"
}

run_writer() {
  # $1 = fixture root, $2 = optional MANIFEST_URL (defaults to offline_url)
  local root=$1
  local url=${2:-"$offline_url"}
  mkdir -p "$root/state"
  MANIFEST_URL="$url" "$bin" testhost "$root" nixos "$root/state/state.json" "$root/out.prom"
}

# 1. A record that names its receiver, under a unit that names a newer one (a watcher not restarted yet), + contract
# verdict with two notes.
w="$tmp/case1-versioned-notes"; fixture "$w"
mkdir -p "$w/etc/systemd/system"
printf '%s\n' '[Service]' 'ExecStart=/nix/store/65z2cqq3zdaxf6j5znmzcfk9ivg9f230-nixdeploy-0.4.0/bin/nixdeploy receive -config /nix/store/abc-nixdeploy-config.json' > "$w/etc/systemd/system/nixdeploy-receiver.service"
printf '%s\n' '{"version":1,"plane":"nixos","target":"/nix/store/00000000000000000000000000000000-system","deploymentSetId":"sha256:aa","recordedAt":1700000000,"receiverVersion":"0.3.2"}' > "$w/var/lib/nixdeploy/converged-nixos.json"
printf '%s\n' '{"version":1,"plane":"nixos","target":"/nix/store/65z2cqq3zdaxf6j5znmzcfk9ivg9f230-nixdeploy-0.2.0","recordedAt":1700000060,"fatal":[],"unavailable":[],"notes":["first","second"]}' > "$w/var/lib/nixdeploy/contract-nixos.json"
run_writer "$w"
grep -Fq 'nixdeploy_receiver_version_info{host="testhost",plane="nixos",version="0.3.2"} 1' "$w/out.prom" || fail "version_info does not name the receiver that ran"
grep -Fq 'nixdeploy_contract_notes{host="testhost",plane="nixos"} 2' "$w/out.prom" || fail "contract_notes 2 missing"
grep -Fq 'nixdeploy_receiver_recorded_timestamp_seconds{host="testhost",plane="nixos"} 1700000000' "$w/out.prom" || fail "the recorded reading changed"
grep -Fq 'nixdeploy_converged_timestamp_seconds{host="testhost",plane="nixos"} 1700000500' "$w/out.prom" || fail "converged timestamp did not use deterministic clock"
echo "ok: a record of 0.3.2 under a newer unit + two contract notes -> version_info 0.3.2, contract_notes 2"

# 2. A record without a receiver version + no contract verdict.
w="$tmp/case2-no-contract"; fixture "$w"
run_writer "$w"
grep -Fq 'nixdeploy_receiver_version_info{host="testhost",plane="nixos",version="unknown"} 1' "$w/out.prom" || fail "a record without a version should read unknown"
if grep -Fq 'nixdeploy_contract_notes' "$w/out.prom"; then fail "contract_notes appeared without a contract verdict"; fi
echo "ok: no contract verdict -> no contract_notes series, version_info unknown for an old record"

# 3. Clean contract verdict (notes: []).
w="$tmp/case3-clean-contract"; fixture "$w"
printf '%s\n' '{"version":1,"plane":"nixos","recordedAt":1700000060,"fatal":[],"unavailable":[],"notes":[]}' > "$w/var/lib/nixdeploy/contract-nixos.json"
run_writer "$w"
grep -Fq 'nixdeploy_contract_notes{host="testhost",plane="nixos"} 0' "$w/out.prom" || fail "clean contract should read contract_notes 0"
echo "ok: clean contract verdict -> contract_notes 0"

# 4. A version that is no label value.
w="$tmp/case4-bad-version"; fixture "$w"
printf '%s\n' '{"version":1,"plane":"nixos","target":"/nix/store/00000000000000000000000000000000-system","recordedAt":1700000000,"receiverVersion":"0.3\"}"}' > "$w/var/lib/nixdeploy/converged-nixos.json"
run_writer "$w"
if grep -Fq 'nixdeploy_receiver_version_info' "$w/out.prom"; then fail "version_info appeared for a bad version"; fi
grep -Fq 'nixdeploy_converged_current{host="testhost",plane="nixos"} 0' "$w/out.prom" || fail "the converged readings vanished"
echo "ok: a version that is no label value -> no version_info, writer still succeeds"

# 5. Unreadable contract verdict (not json).
w="$tmp/case5-bad-contract"; fixture "$w"
printf '%s\n' 'not json' > "$w/var/lib/nixdeploy/contract-nixos.json"
run_writer "$w"
if grep -Fq 'nixdeploy_contract_notes' "$w/out.prom"; then fail "contract_notes appeared for an unreadable verdict"; fi
echo "ok: unreadable contract verdict -> no contract_notes series"

# 6. Missing converged-<plane>.json: prints notice and exits 0 without creating output.
w="$tmp/case6-missing-converged"
mkdir -p "$w/var/lib/nixdeploy"
notice=$(run_writer "$w")
case "$notice" in
  *"does not exist yet"*) ;;
  *) fail "expected missing-converged notice, got: $notice" ;;
esac
[ ! -e "$w/out.prom" ] || fail "out.prom should not be created when converged record is missing"
[ ! -e "$w/state/state.json" ] || fail "state.json should not be created when converged record is missing"
echo "ok: missing converged record -> notice printed, exit 0, no output created"

# 7. Live file:// manifest fetch matching converged set.
w="$tmp/case7-manifest-fetch"; fixture "$w"
payload_b64=$(printf '%s' '{"deploymentSetId":"sha256:aa","publishedAt":"2023-11-14T22:13:20Z"}' | base64 | tr -d '\n')
printf '{"payload":"%s"}\n' "$payload_b64" > "$w/manifest.json"
run_writer "$w" "file://$w/manifest.json"
grep -Fq 'nixdeploy_converged_current{host="testhost",plane="nixos"} 1' "$w/out.prom" || fail "converged_current should be 1 on matching manifest"
grep -Fq 'nixdeploy_converged_published_timestamp_seconds{host="testhost",plane="nixos"} 1700000000' "$w/out.prom" || fail "converged_published_timestamp_seconds mismatch"
grep -Fq 'nixdeploy_latest_published_timestamp_seconds{host="testhost"} 1700000000' "$w/out.prom" || fail "latest_published_timestamp_seconds mismatch"
[ -s "$w/state/state.json" ] || fail "state.json was not persisted"
jq -e '
  .id == "sha256:aa"
  and .latestId == "sha256:aa"
  and .since == 1700000500
  and .fetched == 1700000500
  and .convergedPublished > 0
  and .convergedPublished == .latestPublished
' "$w/state/state.json" >/dev/null || fail "state.json contents unexpected: $(cat "$w/state/state.json")"
echo "ok: live file:// manifest fetch -> current=1, published timestamps match, state persisted"

# 8. Rejected target present -> nixdeploy_rejected_target 1.
w="$tmp/case8-rejected-target"; fixture "$w"
printf '%s\n' '{"version":1,"plane":"nixos","target":"/nix/store/11111111111111111111111111111111-system","recordedAt":1700000200}' > "$w/var/lib/nixdeploy/rejected-target-nixos.json"
run_writer "$w"
grep -Fq 'nixdeploy_rejected_target{host="testhost",plane="nixos"} 1' "$w/out.prom" || fail "rejected_target 1 missing"
echo "ok: rejected-target present -> nixdeploy_rejected_target 1"

echo "nixdeploy-metrics: all 8 tests passed"
