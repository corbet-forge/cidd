#!/bin/sh
set -eu

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
. "$SCRIPT_DIR/fleet-cron-slot.sh"

at() { # epoch of 2026-11-04 00:<minute>:30 UTC
  date -u -d "2026-11-04 00:$1:30" +%s
}
expect_full() {
  CI_PIPELINE_CREATED=$(at "$1") fleet_cron_slot_is_full || { echo "fleet cron slot test: minute $1 should be the full slot" >&2; exit 1; }
}
expect_fresh() {
  if CI_PIPELINE_CREATED=$(at "$1") fleet_cron_slot_is_full; then
    echo "fleet cron slot test: minute $1 should be a freshness slot" >&2; exit 1
  fi
}
for m in 02 03 14; do expect_fresh $m; done
for m in 15 17 20 29; do expect_full $m; done
for m in 30 32 47 59; do expect_fresh $m; done
# no timestamp (a manual or odd environment): the clock decides, never a failure
unset CI_PIPELINE_CREATED
fleet_cron_slot_is_full || true
# a non-numeric timestamp falls back to the clock the same way, never a failure
CI_PIPELINE_CREATED=not-a-number fleet_cron_slot_is_full || true
printf 'fleet cron slot test: ok\n'
