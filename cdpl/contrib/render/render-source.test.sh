#!/usr/bin/env bash
# Self-test of render-source.sh (fake converged record, fake pointer revisions, a throwaway repository).
# Covers both ways of declaring the generated tree: a caller-supplied `generated_path`
# function, and `RENDER_GENERATED_PATTERNS`; and neither (fail closed).
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
. "$here/render-source.sh"
rmtree() { [ ! -e "$1" ] || find "$1" -delete; }
tmp=$(mktemp -d "${TMPDIR:-/tmp}/render-source-test.XXXXXX"); trap 'rmtree "$tmp"' EXIT
export GIT_CONFIG_GLOBAL=$tmp/gc GIT_CONFIG_NOSYSTEM=1
printf '[user]\n\tname = T\n\temail = t@e.invalid\n[init]\n\tdefaultBranch = main\n[commit]\n\tgpgsign = false\n' > "$GIT_CONFIG_GLOBAL"
fails=0; ok() { echo "ok    $1"; }; bad() { echo "FAIL  $1"; fails=$((fails + 1)); }
git init -q "$tmp/r"; c() { git -C "$tmp/r" commit -q --allow-empty -m "$1"; git -C "$tmp/r" rev-parse HEAD; }
A=$(c a); B=$(c b); C=$(c c)
git -C "$tmp/r" checkout -q -b side "$A"; D=$(c d)
# home: the landed revision, not the head
printf '{"sourceRevision":"%s"}\n' "$B" > "$tmp/conv.json"
[ "$(render_source_home "$tmp/conv.json")" = "$B" ] && ok "home: the landed revision (B), not main's head (C)" || bad "home: landed revision"
printf '{"sourceRevision":"nonsense"}\n' > "$tmp/conv.json"; render_source_home "$tmp/conv.json" >/dev/null && bad "home: a malformed record must give nothing" || ok "home: a malformed record gives nothing"
render_source_home "$tmp/missing.json" >/dev/null && bad "home: a missing record must give nothing" || ok "home: a missing record gives nothing"
# fra: the oldest revision the planes name
printf '%s\n%s\n' "$C" "$B" > "$tmp/l"; [ "$(render_source_fra "$tmp/r" "$tmp/l")" = "$B" ] && ok "fra: the oldest of two chained revisions (B)" || bad "fra: oldest"
printf '%s\n' "$C" > "$tmp/l"; [ "$(render_source_fra "$tmp/r" "$tmp/l")" = "$C" ] && ok "fra: a single revision" || bad "fra: single"
printf '%s\n%s\n' "$C" "$D" > "$tmp/l"; render_source_fra "$tmp/r" "$tmp/l" >/dev/null && bad "fra: diverged revisions must give nothing" || ok "fra: diverged revisions give nothing"
printf '%s\n' "$(printf 'f%.0s' $(seq 40))" > "$tmp/l"; render_source_fra "$tmp/r" "$tmp/l" >/dev/null && bad "fra: an unknown revision must give nothing" || ok "fra: an unknown revision gives nothing"
: > "$tmp/l"; render_source_fra "$tmp/r" "$tmp/l" >/dev/null && bad "fra: an empty pointer must give nothing" || ok "fra: an empty pointer gives nothing"
# home, main's own tree: a head that differs from the landed revision only in the generated tree (render-heal commits) is the same source; any other change is not
g=$tmp/g; git init -q "$g"; cg() { git -C "$g" add -A; git -C "$g" commit -q -m "$1"; git -C "$g" rev-parse HEAD; }
mkdir -p "$g/generated/env-a" "$g/manifests/group-a" "$g/src"
echo 1 > "$g/generated/env-a/a.yaml"; echo 1 > "$g/src/app.nix"; echo 1 > "$g/manifests/group-a/hand.txt"
L=$(cg landed)
echo 2 > "$g/generated/env-a/a.yaml"; mkdir -p "$g/generated/env-a/flux-system"; echo k > "$g/generated/env-a/flux-system/Kustomization-x.yaml"; H1=$(cg heal)
echo 2 > "$g/manifests/group-a/gen.yaml"; H2=$(cg "heal of the generators")
echo 2 > "$g/src/app.nix"; HS=$(cg "a source change after the heal")
git -C "$g" checkout -q -b hand "$H1"; echo 2 > "$g/manifests/group-a/hand.txt"; W=$(cg "a hand input")
git -C "$g" checkout -q -b other "$L"; echo 3 > "$g/src/other.nix"; O=$(cg "diverged"); git -C "$g" checkout -q "$H2"
generated_path() {
  case $1 in
    generated/*) return 0 ;;
    manifests/group-a/gen.yaml) return 0 ;;
    *) return 1 ;;
  esac
}
render_head_is_landed_source "$g" "$L" "$H1" && ok "own tree: a render-heal commit (generated only) is the landed source" || bad "own tree: a heal commit was refused"
render_head_is_landed_source "$g" "$L" "$H2" && ok "own tree: the generators' outputs are generated too" || bad "own tree: the generators' outputs were refused"
render_head_is_landed_source "$g" "$L" "$HS" && bad "own tree: a source change after the heal must not pass" || ok "own tree: a source change after the heal is not the landed source"
render_head_is_landed_source "$g" "$L" "$W" && bad "own tree: a hand input (hand.txt) must not pass" || ok "own tree: a hand input of the generators is not generated"
render_head_is_landed_source "$g" "$L" "$O" && bad "own tree: a diverged head must not pass" || ok "own tree: a head that does not descend from the landed revision is refused"
render_head_is_landed_source "$g" "$H1" "$L" && bad "own tree: a head behind the landed revision must not pass" || ok "own tree: a head behind the landed revision is refused"
render_head_is_landed_source "$g" "$L" "$(printf 'f%.0s' $(seq 40))" && bad "own tree: an unknown head must not pass" || ok "own tree: an unknown head is refused"
# The same tree judged by RENDER_GENERATED_PATTERNS instead of a caller function.
unset -f generated_path
RENDER_GENERATED_PATTERNS='generated/*
manifests/group-a/gen.yaml'
render_head_is_landed_source "$g" "$L" "$H1" && ok "patterns: a render-heal commit (generated only) is the landed source" || bad "patterns: a heal commit was refused"
render_head_is_landed_source "$g" "$L" "$H2" && ok "patterns: the generators' outputs are generated too" || bad "patterns: the generators' outputs were refused"
render_head_is_landed_source "$g" "$L" "$HS" && bad "patterns: a source change after the heal must not pass" || ok "patterns: a source change after the heal is not the landed source"
render_head_is_landed_source "$g" "$L" "$W" && bad "patterns: a hand input (hand.txt) must not pass" || ok "patterns: a hand input of the generators is not generated"
render_head_is_landed_source "$g" "$L" "$O" && bad "patterns: a diverged head must not pass" || ok "patterns: a head that does not descend from the landed revision is refused"
# Neither declaration: fail closed, even for a heal-only head.
unset RENDER_GENERATED_PATTERNS
render_head_is_landed_source "$g" "$L" "$H1" && bad "unconfigured: a heal-only head must not pass without a declaration" || ok "unconfigured: nothing is generated without a declaration (fail closed)"
[ "$fails" = 0 ] && echo "render-source: all tests passed" || { echo "render-source: $fails failed"; exit 1; }
