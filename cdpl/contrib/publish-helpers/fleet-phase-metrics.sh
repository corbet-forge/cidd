#!/bin/sh
# Monotonic, best-effort phase timings. Missing telemetry never blocks a build.
fleet_clock_seconds() {
  read -r fleet_uptime _fleet_idle < /proc/uptime || return 1
  case "$fleet_uptime" in ''|*[!0-9.]* ) return 1 ;; esac
  printf '%s\n' "${fleet_uptime%%.*}"
}

fleet_phase_begin() {
  FLEET_PHASE_NAME=$1
  FLEET_PHASE_STARTED=$(fleet_clock_seconds) || FLEET_PHASE_STARTED=
}

fleet_phase_end() {
  [ -n "${FLEET_PHASE_NAME:-}" ] || return 0
  fleet_phase_now=$(fleet_clock_seconds) || fleet_phase_now=
  fleet_phase_elapsed=unavailable
  if [ -n "${FLEET_PHASE_STARTED:-}" ] && [ -n "$fleet_phase_now" ] \
    && [ "$fleet_phase_now" -ge "$FLEET_PHASE_STARTED" ]; then
    fleet_phase_elapsed=$((fleet_phase_now - FLEET_PHASE_STARTED))
  fi
  echo "FLEET_PHASE phase=$FLEET_PHASE_NAME seconds=$fleet_phase_elapsed status=$1"
  FLEET_PHASE_NAME=
}
