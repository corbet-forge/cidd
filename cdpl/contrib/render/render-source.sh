#!/usr/bin/env bash
# shellcheck shell=bash
# The commit a cluster's workloads are rendered from. Sourced; no side effects.
#
#   home: a host's own landed revision, `sourceRevision` of its converged record. Cluster state never runs ahead of host state.
#   fra:  the revision of the signed pointer (published, so green), never main's HEAD. When the planes name several revisions it is the OLDEST of them,
#         the one every plane has reached.
#
# Both print one full commit id and return 0, or print nothing and return 1 (unreadable, or the revisions are not a chain): the caller then publishes nothing.
#
# Which paths count as generated is the caller's declaration, consulted through
# `_render_is_generated_path` below: a caller-provided `generated_path` function wins,
# otherwise the newline-separated glob patterns in `RENDER_GENERATED_PATTERNS`, otherwise
# nothing counts as generated (fail closed).

# The path the render unit reads: a service in the host namespace copies the record's
# sourceRevision to `landed-revision.json` inside the bound directory; that copy is read here.
render_source_home() { # [record with .sourceRevision]
  local f=${1:-/var/lib/nixdeploy/landed-revision.json} rev
  rev=$(jq -r '.sourceRevision // empty' "$f" 2>/dev/null) || return 1
  [[ $rev =~ ^[0-9a-f]{40}$ ]] || return 1
  printf '%s\n' "$rev"
}

# Is PATH (repository-relative) in the generated tree? A caller-defined `generated_path`
# (from the caller's own generated-tree declaration) is used when present, so a caller
# sourcing its own declaration keeps identical behaviour; otherwise each non-empty
# newline-separated pattern in `RENDER_GENERATED_PATTERNS` is matched against the path;
# otherwise nothing is generated.
_render_is_generated_path() { # <path>
  local path=$1 pat
  if declare -F generated_path >/dev/null 2>&1; then
    generated_path "$path"
    return $?
  fi
  if [ -n "${RENDER_GENERATED_PATTERNS:-}" ]; then
    while IFS= read -r pat; do
      [ -n "$pat" ] || continue
      case "$path" in $pat) return 0 ;; esac
    done <<EOF
$RENDER_GENERATED_PATTERNS
EOF
  fi
  return 1
}

# home, the tree to publish: is main's own tree the landed revision's source? Success when <head> descends from <landed> and every path that differs between them lies in the generated tree,
# which is what a generator (render-heal commits) changes and nothing else. Such a head carries the same host inputs as the landed revision, so a render of it runs ahead of no host, and its committed
# tree is the healed one; the landed revision's own tree lacks the heal (the heal commit comes after the merge it heals, and changes no build input, so no publication ever lands it).
render_head_is_landed_source() { # <repo> <landed> <head>
  local repo=$1 landed=$2 head=$3 path
  git -C "$repo" merge-base --is-ancestor "$landed" "$head" 2>/dev/null || return 1
  while IFS= read -r path; do
    _render_is_generated_path "$path" || return 1
  done < <(git -C "$repo" diff --name-only --no-renames "$landed" "$head" -- 2>/dev/null || echo "?")
}

render_source_fra() { # <git dir with the revisions> <pointer-revisions file, one id per line>
  local repo=$1 list=$2 oldest="" rev
  [ -s "$list" ] || return 1
  while read -r rev; do
    [[ $rev =~ ^[0-9a-f]{40}$ ]] || return 1
    git -C "$repo" cat-file -e "$rev^{commit}" 2>/dev/null || return 1
    if [ -z "$oldest" ] || git -C "$repo" merge-base --is-ancestor "$rev" "$oldest" 2>/dev/null; then
      oldest=$rev
    elif ! git -C "$repo" merge-base --is-ancestor "$oldest" "$rev" 2>/dev/null; then
      return 1 # diverged: there is no revision every plane has reached
    fi
  done < "$list"
  [ -n "$oldest" ] && printf '%s\n' "$oldest"
}
