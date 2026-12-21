#!/bin/sh
# Pure orchestration helpers for fleet-build's two-phase transaction.
#
# Phase A batches every selected installable through the concurrency-safe host
# Nix daemon and leaves per-run out-links as GC roots. Phase B is called only
# after fleet-build owns the shared cache-writer lease; it audits the union of
# those closures once, repairs/publishes the signed cache once, and records the
# exact target or package pin plan.

fleet_create_realization_roots() (
  root_base=${1:-/solid/apps/cache/nixdeploy/realization-roots}
  case "$root_base" in
    /|/nix|/nix/store|*/../*|*/..)
      echo "nixdeploy-build: unsafe realization root directory" >&2; return 2 ;;
    /*) ;;
    *) echo "nixdeploy-build: realization root directory must be absolute" >&2; return 2 ;;
  esac
  # The default is mounted at this identical path in the host daemon's and
  # Crow's namespaces. An override must preserve that same-path contract.
  mkdir -p -m0750 "$root_base" || return 1
  mktemp -d "$root_base/run.XXXXXXXXXX"
)

fleet_release_realization_roots() (
  run_roots=$1
  case "$run_roots" in
    /*/run.*) ;;
    *) echo "nixdeploy-build: invalid owned realization directory" >&2; return 2 ;;
  esac
  # Only remove this run's out-links. Never recursively clean a cache directory
  # or follow a link into the store; unexpected contents keep the directory.
  for run_link in "$run_roots/result" "$run_roots"/result-*; do
    [ -L "$run_link" ] || continue
    rm -f -- "$run_link" || return 1
  done
  rmdir "$run_roots"
)

fleet_finish_realization_roots() {
  finished_roots=$1
  finished_status=$2
  interrupted=$3
  [ -n "$finished_roots" ] || return 0
  if [ "$finished_status" -ne 0 ] || [ "$interrupted" = 1 ]; then
    # Failed work stays available for review. A signaled local-backend step can
    # also have live Nix children, so its shell exit cannot prove root disposal.
    echo "NIXDEPLOY_ROOTS_RETAINED directory=$finished_roots" >&2
    return 0
  fi
  fleet_release_realization_roots "$finished_roots"
}

fleet_add_rooted_targets() (
  targets_file=$1
  targets_root=$2
  [ -f "$targets_file" ] || return 1
  [ ! -e "$targets_root" ] && [ ! -L "$targets_root" ] || return 1
  # Nix accepts a store path value as a build installable. builtins.path copies
  # this one regular file with the same flat hash/name as store add-file; no
  # derivation runs. The out-link is created before this Nix connection exits,
  # closing the add-file/next-command GC window during publisher handoff.
  # Keep the expression a direct path value: --argstr auto-applies lambdas only
  # in Nix's legacy derivation path, which rejects a resulting plain store path.
  NIXDEPLOY_TARGETS_FILE="$targets_file" nix build --impure \
    --expr 'builtins.path { path = builtins.getEnv "NIXDEPLOY_TARGETS_FILE"; name = "nixdeploy-targets.json"; recursive = false; }' \
    --out-link "$targets_root" || return 1
  [ -L "$targets_root" ] || return 1
  readlink -f "$targets_root"
)

# These planners run in a subshell on purpose: a plain function would overwrite the caller's
# realization_id/plane variables (fleet-build.sh reuses them after the call), and 54c9d042 published
# the srv nixos plane as the rescue release because of exactly that.
fleet_plan_realization() (
  realization_plan=$1
  realization_id=$2
  realization_label=$3
  realization_attr=$4

  case "$realization_id" in
    ''|*[!A-Za-z0-9._-]*)
      echo "nixdeploy-build: unsafe realization ID: $realization_id" >&2
      return 2
      ;;
  esac
  case "$realization_label$realization_attr" in
    *'|'*)
      echo "nixdeploy-build: realization fields may not contain |" >&2
      return 2
      ;;
  esac
  if [ -f "$realization_plan" ]; then
    while IFS='|' read -r existing_id _existing_label _existing_attr; do
      [ "$existing_id" != "$realization_id" ] || {
        echo "nixdeploy-build: duplicate realization ID: $realization_id" >&2
        return 2
      }
    done < "$realization_plan"
  fi
  printf '%s|%s|%s\n' "$realization_id" "$realization_label" "$realization_attr" \
    >> "$realization_plan"
)

fleet_plan_plane() (
  publication_plan=$1
  runtime_host=$2
  plane=$3
  backend=$4
  identity=${5:--}
  boot_mode=$6
  target_id=$7
  rescue_id=${8:--}
  printf 'plane|%s|%s|%s|%s|%s|%s|%s\n' \
    "$runtime_host" "$plane" "$backend" "$identity" "$boot_mode" "$target_id" "$rescue_id" \
    >> "$publication_plan"
)

# The boot-authority leaf of one NixOS host's publication plan. corbet-server (flake attribute
# nixnas) is managed: its nixos plane stays the host's own toplevel and the rescue bundle is only
# the nixrescue boot role. Every other NixOS host is unmanaged. Arguments: publication plan,
# realization plan, flake host attribute, runtime hostname, the host's realization ID.
fleet_plan_nixos_boot_plane() {
  _fpn_publication=$1
  _fpn_realization=$2
  _fpn_host=$3
  _fpn_runtime=$4
  _fpn_id=$5
  if [ "$_fpn_host" = nixnas ]; then
    _fpn_rescue=$(fleet_plan_installable planes srv-nixrescue) || return 1
    fleet_plan_realization "$_fpn_realization" srv-nixrescue "$_fpn_host/nixrescue" "$_fpn_rescue" \
      || return $?
    fleet_plan_plane "$_fpn_publication" "$_fpn_runtime" nixos nixos - managed "$_fpn_id" srv-nixrescue
  else
    fleet_plan_plane "$_fpn_publication" "$_fpn_runtime" nixos nixos - none "$_fpn_id" -
  fi
}

fleet_plan_package() (
  publication_plan=$1
  pin_name=$2
  target_id=$3
  printf 'package|%s|-|-|-|-|%s|-\n' "$pin_name" "$target_id" >> "$publication_plan"
)

fleet_plan_retention_root() {
  retention_plan_file=$1
  retention_name=$2
  retention_attr=$3

  case "$retention_name" in
    ''|*[!A-Za-z0-9._-]*)
      echo "nixdeploy-build: unsafe retention root name: $retention_name" >&2
      return 2
      ;;
  esac
  case "$retention_attr" in
    ''|*'|'*)
      echo "nixdeploy-build: invalid retention installable: $retention_attr" >&2
      return 2
      ;;
  esac
  if [ -f "$retention_plan_file" ]; then
    while IFS='|' read -r existing_name _existing_attr; do
      [ "$existing_name" != "$retention_name" ] || {
        echo "nixdeploy-build: duplicate retention root: $retention_name" >&2
        return 2
      }
    done < "$retention_plan_file"
  fi
  printf '%s|%s\n' "$retention_name" "$retention_attr" >> "$retention_plan_file"
}

fleet_refresh_retention_roots() {
  retention_plan_file=$1
  retention_root_dir=$2

  fleet_cache_lock_assert_owned || return 1
  case "$retention_root_dir" in
    /*) ;;
    *) echo "nixdeploy-build: retention root directory must be absolute" >&2; return 2 ;;
  esac
  case "$retention_root_dir" in
    /|/nix|/nix/store)
      echo "nixdeploy-build: unsafe retention root directory: $retention_root_dir" >&2
      return 2
      ;;
  esac
  [ -s "$retention_plan_file" ] || return 0
  install -m0750 -d "$retention_root_dir" || return 1

  while IFS='|' read -r retention_name retention_attr; do
    retention_link="$retention_root_dir/$retention_name"
    # Use the final, host-visible path as Nix's out-link. The daemon records an
    # indirect GC root to this exact name, so a successful rebuild replaces the
    # one current generation and a failed build leaves the previous one intact.
    nix build --out-link "$retention_link" "$retention_attr" || {
      echo "nixdeploy-build: cannot refresh retention root $retention_name" >&2
      return 1
    }
    [ -L "$retention_link" ] || {
      echo "nixdeploy-build: retention build produced no out-link: $retention_name" >&2
      return 1
    }
    retention_target=$(readlink -f "$retention_link") || return 1
    case "$retention_target" in
      "${NIXDEPLOY_STORE_ROOT:-/nix/store}"/*) ;;
      *)
        echo "nixdeploy-build: retention root returned non-store target: $retention_target" >&2
        return 1
        ;;
    esac
    echo "NIXDEPLOY_CRANE_ROOT name=$retention_name target=$retention_target"
  done < "$retention_plan_file"
}

# Dry-run every planned installable; fails with KERNEL_WOULD_COMPILE when a
# kernel would be built locally (see no-kernel-compile-guard.sh).
fleet_plan_no_kernel_compile() {
  guard_plan=$1
  set --
  while IFS='|' read -r _id _label attr; do
    set -- "$@" "$attr"
  done < "$guard_plan"
  nocompile_check fleet-build "$@"
}

fleet_realize_plan() {
  realization_plan=$1
  realization_results=$2
  out_link_prefix=$3

  [ -s "$realization_plan" ] || {
    echo "nixdeploy-build: realization plan is empty" >&2
    return 2
  }
  [ ! -e "$out_link_prefix" ] && [ ! -L "$out_link_prefix" ] || {
    echo "nixdeploy-build: realization out-link already exists: $out_link_prefix" >&2
    return 1
  }

  set --
  while IFS='|' read -r _id _label attr; do
    set -- "$@" "$attr"
  done < "$realization_plan"

  echo "== realize ${#} selected targets in one Nix transaction ==" >&2
  if ! nix build --keep-going --out-link "$out_link_prefix" "$@"; then
    echo "nixdeploy-build: batched realization failed; per-target results follow" >&2
    # The labels of the targets that did not build, one per line, for the per-host release (fleet-build.sh excludes exactly these and publishes the rest)
    : > "${realization_results}.failed"
    while IFS='|' read -r _id label attr; do
      # A failed multi-installable command may compact its successful out-link
      # indices. Resolve each derivation's expected default output instead of
      # attributing a positional link to the wrong label. A planned derivation
      # (<drv>^<outputs>, fleet-build's plan) needs no evaluation for that.
      case "$attr" in
        /nix/store/*.drv^*) target=$(nix path-info "$attr" 2>/dev/null || true) ;;
        *)
          target=$(nix eval --raw "$attr" 2>/dev/null || true)
          if [ -n "$target" ] && ! nix path-info "$target" >/dev/null 2>&1; then target=; fi
          ;;
      esac
      if [ -n "$target" ]; then
        echo "  $label: REALIZED $target" >&2
      else
        echo "  $label: BUILD FAILED for $attr" >&2
        printf '%s\n' "$label" >> "${realization_results}.failed"
      fi
    done < "$realization_plan"
    return 1
  fi

  : > "$realization_results"
  index=0
  while IFS='|' read -r id label _attr; do
    link=$out_link_prefix
    [ "$index" -eq 0 ] || link="${out_link_prefix}-${index}"
    [ -L "$link" ] || {
      echo "nixdeploy-build: realization produced no default output for $label" >&2
      return 1
    }
    target=$(readlink -f "$link") || return 1
    case "$target" in
      "${NIXDEPLOY_STORE_ROOT:-/nix/store}"/*) ;;
      *)
        echo "nixdeploy-build: realization returned non-store target for $label: $target" >&2
        return 1
        ;;
    esac
    printf '%s|%s|%s\n' "$id" "$label" "$target" >> "$realization_results"
    index=$((index + 1))
  done < "$realization_plan"
}

fleet_realized_path() {
  realization_results=$1
  wanted_id=$2
  while IFS='|' read -r id _label target; do
    if [ "$id" = "$wanted_id" ]; then
      printf '%s\n' "$target"
      return 0
    fi
  done < "$realization_results"
  echo "nixdeploy-build: no realized target for $wanted_id" >&2
  return 1
}

# The fleet cache (NX1, 2026-11-05): the Celler `fleet` on srv (lib/nix-cache-endpoints.nix `fleet`). The same
# union of every selected closure is pushed there under the writer lease and read back the way a consumer reads
# it, BEFORE anything is queued, so the signed pointer never names a path the Celler lacks. Celler deduplicates
# and compresses on its side; a path it already holds costs one query. The push token is named by file in a
# run-private client configuration and never appears on a command line. $4 is the celler client (fleet_celler_client).
fleet_celler_realized() {
  realization_results=$1
  celler_url=$2
  celler_token_file=$3
  celler_client=$4

  fleet_cache_lock_assert_owned || return 1
  case "$celler_token_file" in
    /*) ;;
    *) echo "nixdeploy-build: the Celler token path must be absolute" >&2; return 2 ;;
  esac
  [ -r "$celler_token_file" ] || {
    echo "nixdeploy-build: no Celler push token: $celler_token_file" >&2
    return 2
  }
  [ -s "$realization_results" ] || {
    echo "nixdeploy-build: no realization results to cache" >&2
    return 2
  }
  [ -x "$celler_client" ] || {
    echo "nixdeploy-build: no celler client: $celler_client" >&2
    return 2
  }

  set --
  while IFS='|' read -r _id _label target; do
    set -- "$@" "$target"
  done < "$realization_results"

  celler_config=$(mktemp -d "${TMPDIR:-/tmp}/celler-config.XXXXXX") || return 1
  celler_push_rc=0
  {
    mkdir "$celler_config/celler" \
      && printf '[servers.srv]\nendpoint = "%s"\ntoken-file = "%s"\n' "$celler_url" "$celler_token_file" \
        > "$celler_config/celler/config.toml" \
      && XDG_CONFIG_HOME="$celler_config" "$celler_client" push -j 3 --ignore-upstream-cache-filter srv:fleet "$@"
  } || celler_push_rc=$?
  rm -f "$celler_config/celler/config.toml"
  rmdir "$celler_config/celler" "$celler_config" 2>/dev/null || true
  [ "$celler_push_rc" -eq 0 ] || {
    echo "nixdeploy-build: the Celler push failed" >&2
    return 1
  }

  nix path-info --store "$celler_url/fleet" -r "$@" >/dev/null || {
    echo "nixdeploy-build: Celler consumer verification failed" >&2
    return 1
  }
}

# The Frankfurt mirror (NX1; Julian 2026-11-05: the hosts outside the home get their closures from Frankfurt, not from srv over
# 5G) is REQUESTED here and never awaited (ds-pubmirror, 2026-11-10). The selected NixOS targets of the mirrored hosts
# (lib/nix-cache-endpoints.nix fleet.mirrorHosts minus mirrorDeferred, given as the remaining arguments) and the Frankfurt
# nodes' `fra` targets are written to the request file $2/request (atomically, latest wins), under the writer lease. The
# systemd path unit celler-fleet-mirror-request on srv (hosts/srv/celler-sync.nix) starts celler-fleet-mirror on that
# change; the job pushes what Frankfurt lacks in the background, small paths first, every big path on its own with retries.
# Why not push here, as until 2026-11-10: srv's uplink is a cellular 5G line (~0.3-1.2 MiB/s per stream, 150-280 ms RTT, resets
# and 502s), Celler deduplicates only on the server so a path always crosses the line whole, and two image tarballs
# (docker-image-ci-node, forge-tools; 96% of all bytes) are 180-510 MiB each: 340 publications spent 24,407 of 68,158 phase
# seconds (35.8%) in this step, 30 of them failed (28 connection errors, 2 timeouts of the 1800 s bound) and a failed
# upload keeps nothing, while the lease and every queued publication waited behind it. The mirrored hosts list the srv
# Celler right behind Frankfurt, so a path that is not mirrored yet is fetched from srv: slower, never wrong.
# Returns 0 whatever happens to the request itself (a note), 1 only without writer ownership, 2 for bad arguments.
fleet_celler_mirror_request() {
  realization_results=$1
  mirror_spool=$2
  mirror_revision=$3
  shift 3
  mirror_hosts=" $* "

  fleet_cache_lock_assert_owned || return 1
  case "$mirror_spool" in
    /*) ;;
    *) echo "nixdeploy-build: the mirror spool path must be absolute" >&2; return 2 ;;
  esac
  case "$mirror_revision" in
    ''|*[!0-9a-f]*) echo "nixdeploy-build: the mirror request needs a revision" >&2; return 2 ;;
  esac
  [ -s "$realization_results" ] || {
    echo "nixdeploy-build: no realization results to mirror" >&2
    return 2
  }

  set --
  while IFS='|' read -r mirror_id _label target; do
    case "$mirror_id" in
      nixos-*) case "$mirror_hosts" in *" ${mirror_id#nixos-} "*) set -- "$@" "$target" ;; esac ;;
      # the Frankfurt nodes (plan group `fra`, realized but never published): their toplevel, kernel and module tree included,
      # so a train's node substitutes its closure from its own site instead of receiving every NAR from archlxc over 5G (O3)
      fra-*) case "$mirror_hosts" in *" ${mirror_id#fra-} "*) set -- "$@" "$target" ;; esac ;;
    esac
  done < "$realization_results"
  if [ "$#" -eq 0 ]; then
    echo "NIXDEPLOY_MIRROR_SKIPPED no mirrored host in this publication"
    return 0
  fi

  mirror_tmp=
  if mkdir -p "$mirror_spool" && mirror_tmp=$(mktemp "$mirror_spool/.request.XXXXXX") \
    && { printf 'revision %s\n' "$mirror_revision"; printf '%s\n' "$@"; } > "$mirror_tmp" \
    && chmod 0644 "$mirror_tmp" && mv -f "$mirror_tmp" "$mirror_spool/request"; then
    echo "NIXDEPLOY_MIRROR_QUEUED targets=$# revision=$mirror_revision request=$mirror_spool/request"
    return 0
  fi
  [ -z "$mirror_tmp" ] || rm -f "$mirror_tmp"
  echo "note: NIXDEPLOY_MIRROR_FAILED the mirror request could not be written to $mirror_spool; the next publication or the 30-minute celler-fleet-mirror run completes the Frankfurt mirror" >&2
  return 0
}

fleet_apply_publication_plan() {
  publication_plan=$1
  realization_results=$2
  targets_file=$3
  apply_result=0

  fleet_cache_lock_assert_owned || return 1
  while IFS='|' read -r kind field1 plane backend identity boot_mode target_id rescue_id; do
    target=$(fleet_realized_path "$realization_results" "$target_id") || {
      apply_result=1
      continue
    }
    case "$kind" in
      plane)
        [ "$identity" != - ] || identity=
        [ "$boot_mode" != - ] || boot_mode=
        rescue_target=
        if [ "$rescue_id" != - ]; then
          rescue_target=$(fleet_realized_path "$realization_results" "$rescue_id") || {
            apply_result=1
            continue
          }
        fi
        nixdeploy_record_target "$targets_file" "$field1" "$plane" "$backend" \
          "$target" "$identity" "$boot_mode" "$rescue_target" || apply_result=1
        ;;
      package)
        pin_cache_artifact "$field1" "$target" || apply_result=1
        ;;
      *)
        echo "nixdeploy-build: unknown publication plan kind: $kind" >&2
        apply_result=1
        ;;
    esac
  done < "$publication_plan"
  return "$apply_result"
}
