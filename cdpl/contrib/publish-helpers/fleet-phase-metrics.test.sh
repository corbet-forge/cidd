#!/bin/sh
set -eu

script_dir=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
. "$script_dir/fleet-phase-metrics.sh"

# fleet_clock_seconds prints a non-negative integer line.
clock=$(fleet_clock_seconds)
case "$clock" in
  ''|*[!0-9]*)
    echo "fleet phase metrics test: clock is not a non-negative integer: '$clock'" >&2
    exit 1
    ;;
esac

test_root=$(mktemp -d "${TMPDIR:-/tmp}/fleet-phase-metrics-test.XXXXXX")
trap 'find "$test_root" -delete 2>/dev/null || true' EXIT HUP INT TERM
capture="$test_root/out"

# The end with no phase active is a silent no-op (exit 0, empty stdout). The
# capture goes through a file so the function's state clearing stays in this
# shell rather than in a command-substitution subshell.
FLEET_PHASE_NAME=
fleet_phase_end ok > "$capture"
[ ! -s "$capture" ] || { echo "fleet phase metrics test: end with no active phase printed output" >&2; exit 1; }

# A begin/end cycle emits the phase line with status ok.
fleet_phase_begin testphase
fleet_phase_end ok > "$capture"
out=$(cat "$capture")
case "$out" in
  "FLEET_PHASE phase=testphase seconds="*" status=ok") ;;
  *)
    echo "fleet phase metrics test: unexpected phase line: '$out'" >&2
    exit 1
    ;;
esac
seconds=${out#FLEET_PHASE phase=testphase seconds=}
seconds=${seconds% status=ok}
case "$seconds" in
  ''|*[!0-9]*)
    echo "fleet phase metrics test: seconds is not a non-negative integer: '$seconds'" >&2
    exit 1
    ;;
esac

# A second end after completion is also a silent no-op.
fleet_phase_end ok > "$capture"
[ ! -s "$capture" ] || { echo "fleet phase metrics test: second end printed output" >&2; exit 1; }

# A failing status is reported verbatim.
fleet_phase_begin failingphase
fleet_phase_end fail > "$capture"
out=$(cat "$capture")
case "$out" in
  "FLEET_PHASE phase=failingphase seconds="*" status=fail") ;;
  *)
    echo "fleet phase metrics test: unexpected failing phase line: '$out'" >&2
    exit 1
    ;;
esac

printf 'fleet phase metrics test: ok\n'
