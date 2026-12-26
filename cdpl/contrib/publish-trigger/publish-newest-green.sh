#!/bin/sh
# Publication follows GREEN, not the head . With pushes every 30-60 s the head is never the commit whose ci has just finished; so the publication job resolves the
# NEWEST commit of main whose gating workflows (FLEET_CI_GATE_WORKFLOWS; ci-verdict AND render-fresh by default) are all success, and starts the publication units for that commit. The units re-read the gate themselves and refuse anything
# that is not newer than the signed pointer (the no-downgrade guard): "superseded" for publication means a newer GREEN commit is already published, never "a newer push exists".
#
#   env: FORGE_TOKEN (the job token: reads statuses and commits), GITHUB_EVENT_NAME, GITHUB_SERVER_URL, GITHUB_REPOSITORY; run in a checkout with `origin` = the repository.
#   From the deployer, all required: FLEET_POINTER_URL (the signed stable.json, e.g. https://rollout.example.org/nixdeploy/stable.json), FLEET_RENDERED_REPO (owner/name of the
#   repository the render is published into), FLEET_BUILD_INPUTS (see fleet-source-current.sh) and FLEET_RENDER_INPUTS (the paths whose change needs a new render).
#   Optional: SYSTEMCTL, the program that starts the units (default /run/current-system/sw/bin/systemctl). A test sets a stand-in: with the default it would start real units on a host that has it.
#   event push (the end of ci): publish only when a build input changed since the published revision (the list is FLEET_BUILD_INPUTS of fleet-source-current.sh), render only when a render
#   input did; schedule and workflow_dispatch: always ask the units (their own freshness logic decides), cron variants on schedule.
set -eu
: "${FLEET_POINTER_URL:?the address of the signed pointer is not set}" "${FLEET_RENDERED_REPO:?the rendered repository is not set}"
: "${FLEET_BUILD_INPUTS:?the build inputs are not set}" "${FLEET_RENDER_INPUTS:?the render inputs are not set}"
SYSTEMCTL=${SYSTEMCTL:-/run/current-system/sw/bin/systemctl}
script_dir=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
. "$script_dir/../publish-phases/fleet-source-current.sh"
api="$GITHUB_SERVER_URL/api/v1/repos/$GITHUB_REPOSITORY"
# The token goes to curl on stdin and to git in its environment: an argument is readable by every process of the machine.
authorized() { printf 'Authorization: token %s\n' "$FORGE_TOKEN" | curl -fsS --max-time 30 -H @- "$1"; }
get_repo() { authorized "$GITHUB_SERVER_URL/api/v1/repos/$1/$2"; }
get() { authorized "$api/$1"; }
# git with the token and without any other configured rewrite or header
fetch_from_forge() {
  GIT_CONFIG_SYSTEM=/dev/null GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=http.extraHeader GIT_CONFIG_VALUE_0="Authorization: token $FORGE_TOKEN" git fetch "$@"
}
event="${GITHUB_EVENT_NAME:-workflow_dispatch}"

ctx_state() { # <statuses json> <context>
  printf '%s' "$1" | jq -r --arg c "$2" '[.[] | select(.context == $c)] | sort_by(.id) | last | .status // "none"'
}
run_green() { # <sha> <workflow file>: an Actions run of that workflow on exactly this commit is success
  get "actions/runs?head_sha=$1&limit=50" | jq -e --arg w "$2" '[.workflow_runs[]? | select(.workflow_id == $w and .status == "success")] | length > 0' >/dev/null
}
# The gate: the workflows whose verdicts are all required (a workflow <w> is the file <w>.yml) and the status context each one posts on a push to main. These are the two variables the
# publication units read (FLEET_CI_GATE_WORKFLOWS, FLEET_CI_GATE_CONTEXT_MAP; whatever starts this script sets the same values). Unset, the
# hand pair ci and render-fresh: the runner jobs that run this script (the `publish` jobs of those two workflows) have no such environment.
gate_workflows=${FLEET_CI_GATE_WORKFLOWS:-ci render-fresh}
gate_map=${FLEET_CI_GATE_CONTEXT_MAP:-"ci=ci / ci-verdict (push);render-fresh=render-fresh / render-fresh (push)"}
context_of() { # <workflow>
  printf '%s\n' "$gate_map" | tr ';' '\n' | sed -n "s/^$1=//p" | head -n 1
}
newest_green() {
  for candidate in $(get "commits?sha=main&limit=40&stat=false&verification=false&files=false" | jq -r '.[].sha'); do
    statuses=$(get "statuses/$candidate?limit=50") || continue
    # the queue's batch verdict on this very commit is a DISPATCHED run, which posts no status: a green run of the workflow on the commit counts when the push status is not red
    all_green=1
    for workflow in $gate_workflows; do
      state=$(ctx_state "$statuses" "$(context_of "$workflow")")
      if [ "$state" = success ] || { [ "$state" != failure ] && run_green "$candidate" "$workflow.yml"; }; then :; else all_green=0; break; fi
    done
    if [ "$all_green" = 1 ]; then
      printf '%s\n' "$candidate"
      return 0
    fi
  done
  return 1
}
target=$(newest_green) || { echo "no commit among the last 40 of main has every gating workflow ($gate_workflows) green yet: nothing to publish"; exit 0; }
echo "newest green commit of main: $target"

# complete history of main (local disk when a nearby copy answers), then the questions about the published pointer
unshallow=
[ "$(git rev-parse --is-shallow-repository)" != true ] || unshallow=--unshallow
# shellcheck disable=SC2086
git fetch --quiet $unshallow origin "+refs/heads/main:refs/remotes/origin/main" 2>/dev/null \
  || fetch_from_forge --quiet $unshallow origin "+refs/heads/main:refs/remotes/origin/main"
# The first fetch may read a nearby copy (a runner's GIT_CONFIG_SYSTEM can rewrite the forge URLs to it), a push mirror that can lag a landing: it succeeds with a stale main and lacks the commit
# the forge API just named (seen once: the job ran seconds after a landing, started no unit, and nothing ran after it). Ask the forge itself; when even it lacks the commit the
# run FAILS, because "the next run picks it up" is false when no other run is coming.
if ! git cat-file -e "$target^{commit}" 2>/dev/null; then
  echo "the green commit $target is not in the history fetched from the nearby copy (lagging mirror): asking the forge directly"
  fetch_from_forge --quiet origin "+refs/heads/main:refs/remotes/origin/main" || true
  git cat-file -e "$target^{commit}" 2>/dev/null || { echo "ERROR: the green commit $target is not on the forge's main either" >&2; exit 1; }
fi
published=$(curl -fsS --max-time 30 "$FLEET_POINTER_URL" | jq -r .payload | base64 -d \
  | jq -r '[.deploymentSet.hosts[].planes[].artifact.provenance.source.revision] | unique | .[]')
base=
all_equal=1
for revision in $published; do
  git cat-file -e "$revision^{commit}" 2>/dev/null || { echo "published revision $revision unknown here: asking the units"; all_equal=0; continue; }
  if ! git merge-base --is-ancestor "$revision" "$target"; then
    echo "a published revision ($revision) is not an ancestor of the newest green commit: something newer or diverged is published already; nothing to do"
    exit 0
  fi
  [ "$revision" = "$target" ] || all_equal=0
  base=$revision
done
if [ "$all_equal" = 1 ] && [ -n "$base" ]; then
  echo "the newest green commit is published already"
  exit 0
fi

changed=
[ -z "$base" ] || changed=$(git diff --name-only "$base" "$target")
matches() { # <globs...>: success when a changed path is under one of them
  for path in $changed; do
    for glob in "$@"; do
      case "$path" in "$glob"|"$glob"/*) return 0 ;; esac
    done
  done
  return 1
}
do_publish=1
do_render=1
if [ "$event" = push ] && [ -n "$base" ]; then
  # shellcheck disable=SC2086
  matches $FLEET_BUILD_INPUTS || do_publish=0
  # "a render input changed" is judged against the last SUCCESSFULLY rendered revision (the Rendered-From trailer of the newest workloads commit that has one: hand commits like removals carry none), never against the published one: otherwise
  # a failed render is not retried by the next publication. Unreadable marker: fall back to the published base.
  rendered=$(get_repo "$FLEET_RENDERED_REPO" "commits?sha=main&limit=30&stat=false&verification=false&files=false" 2>/dev/null \
    | jq -r '.[].commit.message' | sed -n 's/^Rendered-From: infra@\([0-9a-f]\{40\}\).*/\1/p' | head -1) || rendered=
  render_changed=$changed
  if [ -n "$rendered" ] && git cat-file -e "$rendered^{commit}" 2>/dev/null; then
    echo "last rendered revision (workloads): $rendered"
    render_changed=$(git diff --name-only "$rendered" "$target")
  else
    echo "last rendered revision unknown (marker unreadable or not in the history): judging against the published base"
  fi
  changed_publish=$changed; changed=$render_changed
  # gitops/rendered: a render-heal commit changes only it. It is no build input (nothing is published for it), but the render of workloads must follow it: fleet-render takes main's own tree when
  # it differs from the landed revision only in the generated tree (render-source.sh). Without it the heal waited for the next unrelated merge.
  # shellcheck disable=SC2086
  matches $FLEET_RENDER_INPUTS || do_render=0
  changed=$changed_publish
fi
suffix=
[ "$event" != schedule ] || suffix=-cron
rc=0
if [ "$do_publish" = 1 ]; then
  instance="fleet-publish$suffix@$target.service"
  echo "== starting $instance =="
  if [ "$event" = push ]; then
    # the end of ci only STARTS the unit: a ci run never holds the queue during a publication (the unit reports in its log and in stable.json)
    "$SYSTEMCTL" start --no-block "$instance" || exit $?
  else
    "$SYSTEMCTL" start "$instance" || rc=$?
    tail -n 400 "/var/lib/fleet-publish/logs/$instance.log" || true
    [ "$rc" = 0 ] || exit "$rc"
  fi
else
  echo "no build input changed between the published revision and $target: not publishing"
fi
if [ "$do_render" = 1 ] && [ -e "$script_dir/render-hold" ]; then
  echo "render hold ($script_dir/render-hold exists): not rendering"
  do_render=0
fi
if [ "$do_render" = 1 ]; then
  instance="fleet-render$suffix@$target.service"
  echo "== starting $instance =="
  if [ "$event" = push ]; then
    "$SYSTEMCTL" start --no-block "$instance" || echo "WARNING: could not start $instance"
    exit 0
  fi
  "$SYSTEMCTL" start "$instance" || rc=$?
  tail -n 400 "/var/lib/fleet-publish/logs/$instance.log" || true
  # the render is its own result (render-fresh reports it); it must not fail the publication job
  [ "$rc" = 0 ] || echo "WARNING: $instance exited $rc (not failing the publication job)"
  exit 0
fi
echo "no render input changed: not rendering"
