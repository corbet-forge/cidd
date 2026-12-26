#!/usr/bin/env bash
# scripts/forgejo/publish-newest-green.test.sh: the publication's decision (a publication unit runs it after every landing) against a stubbed forge: the newest
# green commit already published ends at once; a commit that changes no build or render input publishes and renders nothing; a render-heal commit (it changes the generated tree only) publishes nothing
# and starts the render of workloads. With UNIT_PATH (the PATH the deployer's unit really has) the script runs with exactly that PATH behind the stub.
# The script starts units through $SYSTEMCTL: it is always a stand-in here that records its calls, and every case checks them exactly. Nothing of the host is started.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
tmp=$(mktemp -d); trap 'find "$tmp" -delete' EXIT
fail=0; no() { echo "FAIL: $*"; fail=1; }
# A systemctl called by a fixed path would pass the stand-in by and, on a runner that has that path, start real units: refuse before anything runs.
fixed=$(grep -v '^[[:space:]]*#' "$here/publish-newest-green.sh" | grep -F '/systemctl' | grep -vxF 'SYSTEMCTL=${SYSTEMCTL:-/run/current-system/sw/bin/systemctl}' || true)
[ -z "$fixed" ] || { printf 'FAIL: systemctl by a fixed path, not through SYSTEMCTL:\n%s\n' "$fixed"; exit 1; }
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@invalid GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@invalid GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
# the forge: main with A (published), B (green, a change of docs only) and H (a render-heal commit: the generated tree only); the checkout the unit runs in, with the forge as origin
git init -q --bare -b main "$tmp/forge.git"
git init -q -b main "$tmp/w"; mkdir -p "$tmp/w/scripts/forgejo" "$tmp/w/scripts/publish-phases" "$tmp/w/docs"
cp "$here/publish-newest-green.sh" "$tmp/w/scripts/forgejo/"; cp "$here/../publish-phases/fleet-source-current.sh" "$tmp/w/scripts/publish-phases/"
git -C "$tmp/w" add -A; git -C "$tmp/w" commit -q -m A; A=$(git -C "$tmp/w" rev-parse HEAD)
echo x > "$tmp/w/docs/x.md"; git -C "$tmp/w" add -A; git -C "$tmp/w" commit -q -m B; B=$(git -C "$tmp/w" rev-parse HEAD)
mkdir -p "$tmp/w/gitops/rendered/cluster-a"; echo y > "$tmp/w/gitops/rendered/cluster-a/c.yaml"; git -C "$tmp/w" add -A; git -C "$tmp/w" commit -q -m H; H=$(git -C "$tmp/w" rev-parse HEAD)
mkdir -p "$tmp/w/modules"; echo z > "$tmp/w/modules/x.nix"; git -C "$tmp/w" add -A; git -C "$tmp/w" commit -q -m C; C=$(git -C "$tmp/w" rev-parse HEAD)
git -C "$tmp/w" push -q "$tmp/forge.git" main; git -C "$tmp/w" remote add origin "file://$tmp/forge.git"
# curl: commits of main ($LIST, newest first: B and A unless a case says otherwise), statuses of $GREEN green, the signed pointer naming $PUBLISHED, workloads' last render marker $RENDERED
mkdir "$tmp/bin"
cat > "$tmp/bin/curl" <<EOF
#!/bin/sh
case "\$*" in *token-not-for-argv*) echo "\$*" >> "$tmp/leaked" ;; esac
for u; do :; done
case \$u in
  *org/workloads/commits*) printf '[{"commit":{"message":"render\\\\n\\\\nRendered-From: infra@%s"}}]' "\${RENDERED:-$A}" ;;
  *commits\?sha=main*) if [ -n "\${LIST:-}" ]; then printf '%s' "\$LIST"; else printf '[{"sha":"$B"},{"sha":"$A"}]'; fi ;;
  *statuses/\${GREEN:-$B}*) if [ -n "\${STATUSES:-}" ]; then printf '%s' "\$STATUSES"; else printf '[{"id":1,"context":"ci / ci-verdict (push)","status":"success"},{"id":2,"context":"render-fresh / render-fresh (push)","status":"success"}]'; fi ;;
  *statuses/*) printf '[]' ;;
  *stable.json) printf '{"payload":"%s"}' "\$(printf '{"deploymentSet":{"hosts":[{"planes":[{"artifact":{"provenance":{"source":{"revision":"%s"}}}}]}]}}' "\$PUBLISHED" | base64 -w0)" ;;
  *) echo "curl stub: unexpected \$u" >&2; exit 22 ;;
esac
EOF
chmod +x "$tmp/bin/curl"
# the stand-in records each call; a bare `systemctl` (found by PATH) lands in the same record, marked, so it fails the checks and reaches no real one
calls=$tmp/systemctl.calls; : > "$calls"
cat > "$tmp/bin/stand-in" <<EOF
#!/bin/sh
printf '%s\n' "\$*" >> "$calls"
EOF
cat > "$tmp/bin/systemctl" <<EOF
#!/bin/sh
printf 'by PATH, not through SYSTEMCTL: %s\n' "\$*" >> "$calls"
EOF
chmod +x "$tmp/bin/stand-in" "$tmp/bin/systemctl"
export SYSTEMCTL=$tmp/bin/stand-in
expect() { # expect CASE [CALL...]: since the last check systemctl was called with exactly these arguments, in this order; no CALL: nothing was started
  local what=$1 want got; shift
  want=$([ "$#" = 0 ] || printf '%s\n' "$@"); got=$(cat "$calls"); : > "$calls"
  [ "$got" = "$want" ] || no "$what: systemctl was called with [$got], expected [$want]"
}
export FLEET_POINTER_URL=https://rollout.example.org/nixdeploy/stable.json FLEET_RENDERED_REPO=org/workloads
export FLEET_BUILD_INPUTS="flake.nix flake.lock hosts modules" FLEET_RENDER_INPUTS="flake.nix flake.lock hosts modules gitops/rendered"
pub() { # pub PUBLISHED [EVENT]: the script in the checkout, as the unit starts it (sh, a push event unless named), its output
  (cd "$tmp/w" && env PATH="$tmp/bin:${UNIT_PATH:-$PATH}" PUBLISHED="$1" GITHUB_EVENT_NAME="${2:-push}" GITHUB_SERVER_URL=https://forge.example \
    GITHUB_REPOSITORY=org/infra FORGE_TOKEN=token-not-for-argv sh scripts/forgejo/publish-newest-green.sh 2>&1)
}
for v in FLEET_POINTER_URL FLEET_RENDERED_REPO FLEET_BUILD_INPUTS FLEET_RENDER_INPUTS; do
  if out=$(unset "$v"; pub "$B") || ! grep -q "$v" <<< "$out"; then no "a run without $v was not refused: $out"; fi
done
expect "refused runs"
out=$(pub "$B") || no "published already: exit $?: $out"
grep -q "the newest green commit is published already" <<< "$out" || no "published already: $out"
expect "published already"
out=$(pub "$A") || no "docs only: exit $?: $out"
if ! grep -q "newest green commit of main: $B" <<< "$out" || ! grep -q "no build input changed between the published revision and $B: not publishing" <<< "$out" \
  || grep -q "starting" <<< "$out"; then no "a docs-only commit: $out"; fi
! grep -q "command not found" <<< "$out" || no "a command is missing: $out"
expect "a docs-only commit"
# a render-heal commit (only gitops/rendered differs from the last render of workloads, B): nothing is published (no build input), the render IS started: workloads must follow the heal
# without waiting for the next unrelated merge.
list="[{\"sha\":\"$H\"},{\"sha\":\"$B\"},{\"sha\":\"$A\"}]"
out=$(LIST=$list GREEN=$H RENDERED=$B pub "$A") || no "a render-heal commit: exit $?: $out"
grep -q "newest green commit of main: $H" <<< "$out" || no "a render-heal commit: not the newest green: $out"
grep -q "no build input changed between the published revision and $H: not publishing" <<< "$out" || no "a render-heal commit must publish nothing: $out"
grep -q "starting fleet-render@$H.service" <<< "$out" || no "a render-heal commit must start the render of workloads: $out"
! grep -q "starting fleet-publish" <<< "$out" || no "a render-heal commit started a publication: $out"
expect "a render-heal commit" "start --no-block fleet-render@$H.service"
# the render of workloads has followed it already (its marker is H): nothing to start
out=$(LIST=$list GREEN=$H RENDERED=$H pub "$A") || no "a rendered heal commit: exit $?: $out"
grep -q "no render input changed: not rendering" <<< "$out" || no "a heal commit that is rendered already must start nothing: $out"
! grep -q "starting" <<< "$out" || no "a rendered heal commit started a unit: $out"
expect "a rendered heal commit"
# a change of a build input (C): after a push both units are only started; a dispatched or a scheduled run starts them and waits, the scheduled one the cron instances
list="[{\"sha\":\"$C\"},{\"sha\":\"$H\"},{\"sha\":\"$B\"},{\"sha\":\"$A\"}]"
out=$(LIST=$list GREEN=$C RENDERED=$B pub "$A") || no "a build input, push: exit $?: $out"
expect "a build input, push" "start --no-block fleet-publish@$C.service" "start --no-block fleet-render@$C.service"
out=$(LIST=$list GREEN=$C RENDERED=$B pub "$A" workflow_dispatch) || no "a build input, dispatched: exit $?: $out"
expect "a build input, dispatched" "start fleet-publish@$C.service" "start fleet-render@$C.service"
out=$(LIST=$list GREEN=$C RENDERED=$B pub "$A" schedule) || no "a build input, scheduled: exit $?: $out"
expect "a build input, scheduled" "start fleet-publish-cron@$C.service" "start fleet-render-cron@$C.service"
out=$(LIST=$list GREEN=$C pub "$C" schedule) || no "published already, scheduled: exit $?: $out"
expect "published already, scheduled"
: > "$tmp/w/scripts/forgejo/render-hold"
out=$(LIST=$list GREEN=$C RENDERED=$B pub "$A") || no "render hold: exit $?: $out"
expect "render hold" "start --no-block fleet-publish@$C.service"
rm "$tmp/w/scripts/forgejo/render-hold"
# the gate of the ccid CI (the publication units set FLEET_CI_GATE_WORKFLOWS and FLEET_CI_GATE_CONTEXT_MAP): verify, history and render each with their own status; the old pair's statuses do not stand in for them
ccid_env=(FLEET_CI_GATE_WORKFLOWS='verify history render' FLEET_CI_GATE_CONTEXT_MAP='verify=verify / verify (push);history=history / history (push);render=render / render (push)')
st() { printf '{"id":%s,"context":"%s / %s (push)","status":"%s"}' "$1" "$2" "$2" "$3"; }
out=$(env "${ccid_env[@]}" STATUSES="[$(st 1 verify success),$(st 2 history success),$(st 3 render success)]" bash -c "$(declare -f pub); tmp=$tmp; pub $A") || no "ccid gate green: exit $?: $out"
grep -q "newest green commit of main: $B" <<< "$out" || no "ccid gate green: $out"
expect "ccid gate green, docs only"
out=$(env "${ccid_env[@]}" STATUSES="[$(st 1 verify success),$(st 2 history failure),$(st 3 render success)]" bash -c "$(declare -f pub); tmp=$tmp; pub $A") || no "ccid gate, history red: exit $?: $out"
grep -q "has every gating workflow (verify history render) green yet: nothing to publish" <<< "$out" || no "a red history must stop the publication: $out"
expect "ccid gate, history red"
out=$(env "${ccid_env[@]}" bash -c "$(declare -f pub); tmp=$tmp; pub $A") || no "ccid gate, only the old pair is green: exit $?: $out"
grep -q "nothing to publish" <<< "$out" || no "the old pair's statuses must not stand in for the ccid gate: $out"
expect "ccid gate, only the old pair green"
[ ! -e "$tmp/leaked" ] || no "the token was given to curl as an argument"
[ "$fail" = 0 ] && echo "publish-newest-green: all tests passed"
exit "$fail"
