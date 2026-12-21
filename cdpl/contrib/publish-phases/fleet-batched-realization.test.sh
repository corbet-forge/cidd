#!/bin/sh
set -eu
script_dir=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
. "$script_dir/fleet-build-phases.sh"
. "$script_dir/fleet-batched-realization.sh"
. "$script_dir/../publish-helpers/fleet-phase-metrics.sh"

test_root=$(mktemp -d "$PWD/.fleet-batch-test.XXXXXX")
trap 'find "$test_root" -delete' EXIT HUP INT TERM
store="$test_root/store"
roots="$test_root/retained"
log="$test_root/commands"
mkdir -p "$store/host-a" "$store/host-b" "$store/cargo-a" "$store/cargo-b" "$roots"
: > "$log"
NIXDEPLOY_STORE_ROOT=$store
export NIXDEPLOY_STORE_ROOT
nocompile_check() { return 0; }  # the guard has its own test
fleet_cache_lock_assert_owned() { [ "${TEST_LEASE:-0}" = 1 ]; }

nix() (
  mock_command=$1; shift
  case "$mock_command" in
    build)
      mock_out=
      while [ "$#" -gt 0 ]; do
        case "$1" in
          --keep-going) shift ;;
          --out-link) mock_out=$2; shift 2 ;;
          *) break ;;
        esac
      done
      printf 'build|%s\n' "$*" >> "$log"
      mock_index=0
      for mock_attr in "$@"; do
        case "$mock_attr" in
          flake#*) mock_target="$store/${mock_attr#flake#}" ;;
          "$store"/*) mock_target=$mock_attr ;;
          *) return 2 ;;
        esac
        mock_link=$mock_out
        [ "$mock_index" -eq 0 ] || mock_link="$mock_out-$mock_index"
        if [ "${TEST_BATCH_FAILURE:-}" = "$mock_attr" ]; then
          return 1
        fi
        ln -sfn "$mock_target" "$mock_link"
        mock_index=$((mock_index + 1))
      done
      ;;
    eval)
      [ "$1" = --raw ]; shift
      [ "${TEST_BATCH_FAILURE:-}" != "$1" ] || return 1
      printf '%s\n' "$store/${1#flake#}"
      ;;
    path-info) [ -d "$1" ] ;;
    *) return 2 ;;
  esac
)

fleet_plan_realization "$test_root/hosts" host-a host/a 'flake#host-a'
fleet_plan_realization "$test_root/hosts" host-b host/b 'flake#host-b'
fleet_plan_retention_root "$test_root/cargo" cbar 'flake#cargo-a'
fleet_plan_retention_root "$test_root/cargo" cfetch 'flake#cargo-b'
mkdir "$test_root/run-good"
if fleet_realize_with_retention "$test_root/hosts" "$test_root/cargo" \
  "$test_root/host-results" "$test_root/cargo-results" "$test_root/run-good/result" "$roots"; then
  echo 'batch accepted without realizer ownership' >&2; exit 1
fi
[ ! -s "$log" ]
TEST_LEASE=1
fleet_realize_with_retention "$test_root/hosts" "$test_root/cargo" \
  "$test_root/host-results" "$test_root/cargo-results" "$test_root/run-good/result" "$roots"
[ "$(grep -c '^build|flake#' "$log")" -eq 1 ]
grep -Fx 'build|flake#host-a flake#host-b flake#cargo-a flake#cargo-b' "$log"
[ "$(wc -l < "$test_root/host-results")" -eq 2 ]
! grep -q 'cargo-' "$test_root/host-results"
[ "$(wc -l < "$test_root/cargo-results")" -eq 2 ]
[ "$(readlink -f "$roots/cbar")" = "$store/cargo-a" ]
[ "$(readlink -f "$roots/cfetch")" = "$store/cargo-b" ]
[ "$(readlink -f "$test_root/run-good/result-3")" = "$store/cargo-b" ]

# Partial realization cannot replace stable retention roots or enter publication.
for failure in host-b cargo-b; do
  mkdir "$test_root/run-$failure"
  TEST_BATCH_FAILURE="flake#$failure"
  if fleet_realize_with_retention "$test_root/hosts" "$test_root/cargo" \
    "$test_root/failed-$failure-hosts" "$test_root/failed-$failure-cargo" \
    "$test_root/run-$failure/result" "$roots"; then
    echo 'partial batch was accepted' >&2; exit 1
  fi
  [ ! -e "$test_root/failed-$failure-hosts" ]
  [ ! -e "$test_root/failed-$failure-cargo" ]
  [ -L "$test_root/run-$failure/result" ]
  [ "$(readlink -f "$roots/cbar")" = "$store/cargo-a" ]
  [ "$(readlink -f "$roots/cfetch")" = "$store/cargo-b" ]
done
unset TEST_BATCH_FAILURE

# A target cannot collide with the internal retention namespace.
fleet_plan_realization "$test_root/collision" retention-cbar collision 'flake#host-a'
before=$(wc -l < "$log")
if fleet_realize_with_retention "$test_root/collision" "$test_root/cargo" \
  "$test_root/collision-hosts" "$test_root/collision-cargo" "$test_root/collision-result" "$roots"; then
  echo 'retention ID collision was accepted' >&2; exit 1
fi
[ "$(wc -l < "$log")" -eq "$before" ]

# Package-only plans remain valid without retention inputs.
: > "$test_root/empty-cargo"
mkdir "$test_root/run-empty"
fleet_realize_with_retention "$test_root/hosts" "$test_root/empty-cargo" \
  "$test_root/empty-host-results" "$test_root/empty-cargo-results" "$test_root/run-empty/result" "$roots"
[ ! -s "$test_root/empty-cargo-results" ]
[ "$(wc -l < "$test_root/empty-host-results")" -eq 2 ]

# Timings use a monotonic clock, retain failure status and fail open without it.
fleet_clock_seconds() { [ "$TEST_CLOCK" != missing ] && printf '%s\n' "$TEST_CLOCK"; }
TEST_CLOCK=100
fleet_phase_begin realization
TEST_CLOCK=107
fleet_phase_end 75 > "$test_root/metrics"
grep -Fx 'FLEET_PHASE phase=realization seconds=7 status=75' "$test_root/metrics"
[ -z "$FLEET_PHASE_NAME" ]
TEST_CLOCK=missing
fleet_phase_begin planning
fleet_phase_end 0 > "$test_root/metrics"
grep -Fx 'FLEET_PHASE phase=planning seconds=unavailable status=0' "$test_root/metrics"
printf 'fleet batch and phase metric contracts passed\n'
