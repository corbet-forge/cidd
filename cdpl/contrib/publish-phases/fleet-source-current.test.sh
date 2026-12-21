#!/bin/sh
set -eu

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
. "$SCRIPT_DIR/fleet-source-current.sh"

test_dir=$(mktemp -d "$PWD/.fleet-source-current-test.XXXXXX")
trap 'find "$test_dir" -delete' EXIT
remote="$test_dir/remote.git"
repo="$test_dir/repo"
writer="$test_dir/writer"
git init --bare -q "$remote"
git --git-dir="$remote" symbolic-ref HEAD refs/heads/main
git init -q "$repo"
git -C "$repo" config user.name test
git -C "$repo" config user.email test@example.invalid
mkdir -p "$repo/modules" "$repo/gitops/rendered"
printf '%s\n' base > "$repo/modules/source.nix"
printf '%s\n' render > "$repo/gitops/rendered/value"
git -C "$repo" add .
git -C "$repo" commit -qm base
git -C "$repo" branch -M main
git -C "$repo" remote add origin "$remote"
git -C "$repo" push -qu origin main
base=$(git -C "$repo" rev-parse HEAD)

# Same tip never supersedes itself.
if fleet_source_has_newer_build_input "$repo" "$base" "$remote"; then
  echo "fleet source test: identical tip reported newer" >&2
  exit 1
fi

git clone -q "$remote" "$writer"
git -C "$writer" config user.name writer
git -C "$writer" config user.email writer@example.invalid
printf '%s\n' render-2 > "$writer/gitops/rendered/value"
git -C "$writer" add gitops/rendered/value
git -C "$writer" commit -qm 'generated render only'
git -C "$writer" push -q origin main
if fleet_source_has_newer_build_input "$repo" "$base" "$remote"; then
  echo "fleet source test: generated render superseded a source build" >&2
  exit 1
fi

printf '%s\n' source-2 > "$writer/modules/source.nix"
git -C "$writer" add modules/source.nix
git -C "$writer" commit -qm 'new build input'
git -C "$writer" push -q origin main
fleet_source_has_newer_build_input "$repo" "$base" "$remote"
[ "$FLEET_SOURCE_LATEST" = "$(git --git-dir="$remote" rev-parse main)" ]

# A switch file under nix/ is a build input too.
build_input=$(git --git-dir="$remote" rev-parse main)
mkdir -p "$writer/nix"
printf '%s\n' switch > "$writer/nix/switch.nix"
git -C "$writer" add nix/switch.nix
git -C "$writer" commit -qm 'switch file only'
git -C "$writer" push -q origin main
fleet_source_has_newer_build_input "$repo" "$build_input" "$remote"
[ "$FLEET_SOURCE_LATEST" = "$(git --git-dir="$remote" rev-parse main)" ]

# The Frankfurt train's own scripts are a build input too: archlxc's conductor is a copy of tools/fra-train made by its home-manager
# generation, so a conductor-only change must publish (pinchain, 2026-11-11).
build_input=$(git --git-dir="$remote" rev-parse main)
mkdir -p "$writer/tools/fra-train"
printf '%s\n' conductor > "$writer/tools/fra-train/conductor"
git -C "$writer" add tools/fra-train/conductor
git -C "$writer" commit -qm 'conductor only'
git -C "$writer" push -q origin main
fleet_source_has_newer_build_input "$repo" "$build_input" "$remote"
[ "$FLEET_SOURCE_LATEST" = "$(git --git-dir="$remote" rev-parse main)" ]

# Egress failure cannot manufacture a successful coalesce.
if fleet_source_has_newer_build_input "$repo" "$base" "$test_dir/missing.git"; then
  echo "fleet source test: fetch failure discarded a build" >&2
  exit 1
fi

echo "FLEET_SOURCE_CURRENT_TEST_OK"
