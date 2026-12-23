#!/bin/sh
# Return success only when remote main contains build-relevant tree changes
# beyond the exact CI checkout. Network/history ambiguity returns false: this
# is an availability optimization, never permission to discard the only build.

# The build inputs: every path whose change can change a delivered closure or the render. The list is the
# deployer's, in FLEET_BUILD_INPUTS: pathspecs without spaces, separated by white space, e.g.
# "flake.nix flake.lock hosts modules". The same list must drive the push trigger of the publication workflow,
# and a check of the deployer should keep it complete: a build input that is missing publishes nothing until an
# unrelated push. Without a list every question below answers as if the checkout were lagging: the run builds.
FLEET_BUILD_INPUTS=${FLEET_BUILD_INPUTS-}

fleet_source_has_newer_build_input() {
  local fleet_source_repo fleet_source_revision fleet_source_remote
  local fleet_source_latest fleet_source_rc
  fleet_source_repo=$1
  fleet_source_revision=$2
  fleet_source_remote=$3
  [ -n "$FLEET_BUILD_INPUTS" ] || return 1

  case "$fleet_source_revision" in
    ''|*[!0-9a-f]*) return 1 ;;
  esac
  [ "${#fleet_source_revision}" -eq 40 ] || return 1
  git -C "$fleet_source_repo" cat-file -e "$fleet_source_revision^{commit}" 2>/dev/null \
    || return 1

  # One tip tree is enough: `git diff A B` does not need the intervening
  # history. Explicit HTTPS avoids exposing or depending on workflow secrets.
  if ! git -C "$fleet_source_repo" fetch --quiet --no-tags --depth=1 \
    "$fleet_source_remote" refs/heads/main 2>/dev/null; then
    echo "fleet source freshness lookup failed; building current checkout" >&2
    return 1
  fi
  fleet_source_latest=$(git -C "$fleet_source_repo" rev-parse FETCH_HEAD 2>/dev/null) \
    || return 1
  [ "$fleet_source_latest" != "$fleet_source_revision" ] || return 1

  # Generated renders, docs, and unrelated controller edits do not supersede a release build.
  # shellcheck disable=SC2086 # FLEET_BUILD_INPUTS is a list of pathspecs without spaces
  if git -C "$fleet_source_repo" diff --quiet \
    "$fleet_source_revision" "$fleet_source_latest" -- $FLEET_BUILD_INPUTS; then
    return 1
  else
    fleet_source_rc=$?
  fi
  [ "$fleet_source_rc" -eq 1 ] || return 1
  FLEET_SOURCE_LATEST=$fleet_source_latest
  export FLEET_SOURCE_LATEST
  return 0
}

# --- freshness of the last full build (the 15-minute cron, fleet-cron-slot.sh) ---
#
# A build that fails (the clone of a pipeline during a restart of the forge, a builder hiccup) leaves no trace in the published set, and a later push that touches no build input
# starts no fleet-build: until the next full cron the delivery would lag. fleet-build therefore records the source revision of every successful FULL build (all hosts, all planes,
# no package action) in a marker beside its evaluation receipts, and the freshness runs of the cron build only when the build inputs of main differ from that revision's.
# Any doubt (no marker, a malformed one, the fetch of the recorded revision failing, git failing) means "lagging": the run builds. The marker is written after the publication is
# queued, never by a coalesced, deferred or failed run.
FLEET_BUILD_MARKER_DEFAULT=/var/lib/nixdeploy/fleet-build-last-ok

fleet_build_record_success() {
  fleet_marker=$1
  fleet_marker_revision=$2
  case "$fleet_marker_revision" in
    ''|*[!0-9a-f]*) return 1 ;;
  esac
  [ "${#fleet_marker_revision}" -eq 40 ] || return 1
  mkdir -p "$(dirname "$fleet_marker")" || return 1
  fleet_marker_tmp=$(mktemp "$fleet_marker.XXXXXX") || return 1
  printf '%s %s\n' "$fleet_marker_revision" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" > "$fleet_marker_tmp" \
    && mv -f "$fleet_marker_tmp" "$fleet_marker" || { rm -f "$fleet_marker_tmp"; return 1; }
}

# fleet_build_is_current <repo> <head revision> <marker file> <remote>: success only when the last full build is recorded and the build inputs of <head> are those of its revision.
fleet_build_is_current() {
  fleet_current_repo=$1
  fleet_current_head=$2
  fleet_current_marker=$3
  fleet_current_remote=$4
  [ -n "$FLEET_BUILD_INPUTS" ] || return 1
  [ -r "$fleet_current_marker" ] || return 1
  fleet_current_last=$(sed -n '1s/ .*//p' "$fleet_current_marker")
  for fleet_current_rev in "$fleet_current_last" "$fleet_current_head"; do
    case "$fleet_current_rev" in
      ''|*[!0-9a-f]*) return 1 ;;
    esac
    [ "${#fleet_current_rev}" -eq 40 ] || return 1
  done
  [ "$fleet_current_last" != "$fleet_current_head" ] || return 0
  if ! git -C "$fleet_current_repo" cat-file -e "$fleet_current_last^{commit}" 2>/dev/null; then
    git -C "$fleet_current_repo" fetch --quiet --no-tags --depth=1 "$fleet_current_remote" "$fleet_current_last" 2>/dev/null || return 1
    git -C "$fleet_current_repo" cat-file -e "$fleet_current_last^{commit}" 2>/dev/null || return 1
  fi
  # shellcheck disable=SC2086 # FLEET_BUILD_INPUTS is a list of pathspecs without spaces
  if git -C "$fleet_current_repo" diff --quiet "$fleet_current_last" "$fleet_current_head" -- $FLEET_BUILD_INPUTS; then
    return 0
  else
    fleet_current_rc=$?
  fi
  # 1 = the inputs differ (lagging); anything else is an error and counts as lagging too
  return 1
}
