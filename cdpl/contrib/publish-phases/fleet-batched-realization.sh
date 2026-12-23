#!/bin/sh
# Evaluate host targets and retained Cargo artifacts in one Nix invocation.
# Per-run roots protect every output until the stable retention roots and the
# existing publication transaction have acquired their own references.

fleet_realize_with_retention() (
  batch_host_plan=$1
  batch_retention_plan=$2
  batch_host_results=$3
  batch_retention_results=$4
  batch_root_prefix=$5
  batch_retention_roots=$6
  batch_plan="${batch_host_results}.combined-plan"
  batch_results="${batch_host_results}.combined-results"

  fleet_cache_lock_assert_owned || return 1
  cp --reflink=never "$batch_host_plan" "$batch_plan" || return 1
  while IFS='|' read -r batch_name batch_attr; do
    fleet_plan_realization "$batch_plan" "retention-$batch_name" \
      "retention/$batch_name" "$batch_attr" || return 1
  done < "$batch_retention_plan"

  # Kernels are never compiled here: fail before anything is built.
  fleet_plan_no_kernel_compile "$batch_plan" || return 1

  fleet_realize_plan "$batch_plan" "$batch_results" "$batch_root_prefix" || {
    # the failed labels travel with the host results (per-host release, fleet-build.sh)
    [ ! -f "${batch_results}.failed" ] || cp "${batch_results}.failed" "${batch_host_results}.failed" || true
    return 1
  }

  # Only host/package outputs enter the signed-cache and publication path.
  # Retained Cargo intermediates stay in the host store, as before batching.
  : > "$batch_host_results"
  while IFS='|' read -r batch_id batch_label _batch_attr; do
    batch_target=$(fleet_realized_path "$batch_results" "$batch_id") || return 1
    printf '%s|%s|%s\n' "$batch_id" "$batch_label" "$batch_target" \
      >> "$batch_host_results" || return 1
  done < "$batch_host_plan"
  : > "$batch_retention_results"
  while IFS='|' read -r batch_name _batch_attr; do
    batch_target=$(fleet_realized_path "$batch_results" "retention-$batch_name") || return 1
    printf '%s|%s\n' "$batch_name" "$batch_target" \
      >> "$batch_retention_results" || return 1
  done < "$batch_retention_plan"

  # These are already realized store paths: creating the stable, host-visible
  # roots does not start another flake evaluator. Keep previous roots until the
  # entire batch succeeds; failure leaves the run's own roots for diagnosis.
  fleet_refresh_retention_roots "$batch_retention_results" "$batch_retention_roots"
)
