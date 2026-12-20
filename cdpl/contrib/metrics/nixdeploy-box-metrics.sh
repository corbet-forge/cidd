#!/usr/bin/env bash
# nixdeploy-box-metrics.sh — write Prometheus textfile metrics for a host's
# last recorded convergence timestamp and its receiver-watch systemd unit.
#
# Usage:
#   nixdeploy-box-metrics.sh OUTPUT_FILE [CONVERGED_FILE] [WATCH_UNIT]
#
# Arguments:
#   OUTPUT_FILE     Destination .prom file (written atomically via OUTPUT_FILE.new).
#   CONVERGED_FILE  Path to converged-nixos.json
#                   (default: /var/lib/nixdeploy/converged-nixos.json).
#   WATCH_UNIT      Systemd unit to probe with systemctl
#                   (default: nixdeploy-receiver-watch.service).
#
# Dependencies (resolved via PATH): jq, systemctl, mv.
#
# Metrics emitted (when applicable):
#   corbet_nixdeploy_converged_recorded_timestamp_seconds (gauge)
#     Emitted when CONVERGED_FILE exists and is non-empty; floors .recordedAt // 0.
#   corbet_nixdeploy_watch_active (gauge)
#     Emitted only when WATCH_UNIT is declared (`systemctl cat` succeeds);
#     1 if `systemctl is-active --quiet` succeeds, else 0.

set -euo pipefail

[ $# -ge 1 ] && [ $# -le 3 ] || { echo "usage: nixdeploy-box-metrics.sh OUTPUT_FILE [CONVERGED_FILE] [WATCH_UNIT]" >&2; exit 2; }

out=$1
f=${2:-/var/lib/nixdeploy/converged-nixos.json}
watch_unit=${3:-nixdeploy-receiver-watch.service}

{
  if [ -s "$f" ]; then
    printf '# TYPE corbet_nixdeploy_converged_recorded_timestamp_seconds gauge\ncorbet_nixdeploy_converged_recorded_timestamp_seconds %s\n' "$(jq -r '.recordedAt // 0 | floor' "$f")"
  fi
  # only once the unit is declared (a box still on the timer has no such series)
  if systemctl cat "$watch_unit" >/dev/null 2>&1; then
    if systemctl is-active --quiet "$watch_unit"; then a=1; else a=0; fi
    printf '# TYPE corbet_nixdeploy_watch_active gauge\ncorbet_nixdeploy_watch_active %s\n' "$a"
  fi
} > "$out.new"
mv -f "$out.new" "$out"
