#!/usr/bin/env bash
# fleet-publish-guard: publish_coalesce and publish_guard. Three queued publish instances for c1 < c2 < c3 (a line of commits): only the newest one goes on to publish, the two older
# ones end as "superseded" (status 3, the unit exits 0). Instances of another kind, commits on another line, and the instance itself do not supersede.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
rmtree() { [ ! -e "$1" ] || find "$1" -delete; }
tmp=$(mktemp -d); trap 'rmtree "$tmp"' EXIT
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@invalid GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@invalid GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
git init -q "$tmp/r"; cd "$tmp/r"
git commit -q --allow-empty -m c1; c1=$(git rev-parse HEAD)
git commit -q --allow-empty -m c2; c2=$(git rev-parse HEAD)
git commit -q --allow-empty -m c3; c3=$(git rev-parse HEAD)
git checkout -q -b side "$c1"; git commit -q --allow-empty -m side; side=$(git rev-parse HEAD)
mkdir "$tmp/bin"
cat > "$tmp/bin/systemctl" <<'STUB'
#!/bin/sh
# a stub of `systemctl list-units --plain --no-legend ... PATTERN...`: the units of $STUB_UNITS (space separated) that match one of the glob patterns, with the columns systemctl prints
for u in $STUB_UNITS; do
  for pat in "$@"; do
    case $pat in *@*.service) case $u in $pat) printf '%s loaded activating start Some description\n' "$u"; break ;; esac ;; esac
  done
done
STUB
chmod +x "$tmp/bin/systemctl"
export PATH="$tmp/bin:$PATH"
. "$here/fleet-publish-guard.sh"
fail=0
check() { # check DESCRIPTION EXPECTED_STATUS SHA KIND UNITS
  local rc=0
  STUB_UNITS=$5 publish_coalesce "$3" "$4" 2>/dev/null || rc=$?
  if [ "$rc" = "$2" ]; then echo "  ok    $1"; else echo "  FAIL  $1 (status $rc, expected $2)"; fail=1; fi
}
q="fleet-publish@$c1.service fleet-publish@$c2.service fleet-publish@$c3.service"
check "three queued: the oldest is superseded" 3 "$c1" publish "$q"
check "three queued: the middle one is superseded" 3 "$c2" publish "$q"
check "three queued: the newest goes on" 0 "$c3" publish "$q"
check "a lone instance goes on" 0 "$c2" publish "fleet-publish@$c2.service"
check "a newer cron instance supersedes too" 3 "$c1" publish "fleet-publish@$c1.service fleet-publish-cron@$c3.service"
check "an instance on another line does not supersede" 0 "$c3" publish "fleet-publish@$c3.service fleet-publish@$side.service"
check "the side line's own older commit is not covered by c3 queued ahead of it" 0 "$side" publish "fleet-publish@$c3.service"
check "another kind's instance does not supersede" 0 "$c1" publish "fleet-render@$c3.service"
check "the render kind coalesces among its own" 3 "$c1" render "fleet-render@$c1.service fleet-render@$c3.service"
check "an unknown commit in the list is ignored" 0 "$c1" publish "fleet-publish@0000000000000000000000000000000000000001.service"
check "a malformed instance name is ignored" 0 "$c1" publish "fleet-publish@notasha.service"
check "no units listed" 0 "$c1" publish ""
# publish_guard: the published revision must be <sha> or an ancestor of it.
check_guard() { # check_guard DESCRIPTION EXPECTED_STATUS SHA PUBLISHED... (stderr prefix must match when refusing)
  local desc=$1 want=$2 sha=$3; shift 3
  local list="$tmp/published.txt" rc=0 err
  printf '%s\n' "$@" > "$list"
  err=$(publish_guard "$sha" "$list" 2>&1 >/dev/null) || rc=$?
  if [ "$rc" = "$want" ]; then
    case $want in
      3) case $err in "skipped: superseded by "*) echo "  ok    $desc" ;; *) echo "  FAIL  $desc (status $rc but stderr lacks the prefix: $err)"; fail=1 ;; esac ;;
      *) echo "  ok    $desc" ;;
    esac
  else echo "  FAIL  $desc (status $rc, expected $want)"; fail=1; fi
}
check_guard "guard: an ancestor published revision goes on" 0 "$c3" "$c1"
check_guard "guard: the equal published revision goes on" 0 "$c2" "$c2"
check_guard "guard: a newer published revision refuses" 3 "$c2" "$c3"
check_guard "guard: a diverged published revision refuses" 3 "$c3" "$side"
[ "$fail" = 0 ] && echo "fleet-publish coalescing: ok"
exit "$fail"
