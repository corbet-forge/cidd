#!/bin/sh
set -eu
script_dir=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
. "$script_dir/fleet-eval-cache.sh"
test_root=$(mktemp -d)
trap 'find "$test_root" -delete 2>/dev/null || true' EXIT HUP INT TERM
export test_root
mkdir "$test_root/bin" "$test_root/roots"
cat > "$test_root/bin/nix" <<'SH'
#!/bin/sh
set -eu
[ "$1" = path-info ] || exit 2
[ ! -e "$test_root/collected" ]
SH
chmod +x "$test_root/bin/nix"
PATH="$test_root/bin:$PATH"
export PATH
NIXDEPLOY_SOURCE_REVISION=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
NIXDEPLOY_SOURCE_REPOSITORY=https://git.example/team/infra
NIXDEPLOY_SOURCE_LOCK_DIGEST=sha256:fixture
NIXDEPLOY_BUILDER_NIX_VERSION='nix (Nix) 2.30.0'
NIXDEPLOY_BUILDER_STORE_VERSION=2.30.0
NIXDEPLOY_ARTIFACT_SYSTEM=x86_64-linux
key=$(fleet_eval_cache_key)
cache="$test_root/cache"
results="$test_root/results"
publication="$test_root/publication"
retention="$test_root/retention"
target=/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-system
artifact=/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-artifacts
printf 'system|test/nixos|%s\n' "$target" > "$results"
printf 'plane|test|nixos|nixos|-|none|system|-\n' > "$publication"
printf 'cargo|%s\n' "$artifact" > "$retention"
ln -s "$artifact" "$test_root/roots/cargo"
owned=0
fleet_cache_lock_assert_owned() { [ "$owned" = 1 ]; }
if fleet_eval_cache_save "$cache" "$key" "$results" "$publication" "$retention" "$test_root/roots"; then
  echo 'evaluation receipt was written without the publisher lease' >&2; exit 1
fi
owned=1
fleet_eval_cache_save "$cache" "$key" "$results" "$publication" "$retention" "$test_root/roots"
restore() {
  fleet_eval_cache_restore "$cache" "$1" "$test_root/realized" "$test_root/published" "$test_root/retained"
}
restore "$key"
cmp "$results" "$test_root/realized"
cmp "$publication" "$test_root/published"
test "$(cat "$test_root/retained")" = "cargo|$artifact"

# Changed source, locks, runtime or scope cannot hit an earlier evaluation.
for variable in NIXDEPLOY_SOURCE_REVISION NIXDEPLOY_SOURCE_LOCK_DIGEST NIXDEPLOY_BUILDER_NIX_VERSION NIXDEPLOY_BUILDER_STORE_VERSION NIXDEPLOY_ARTIFACT_SYSTEM NIXDEPLOY_HOSTS NIXDEPLOY_PLANES NIXDEPLOY_EXCLUDE_TARGETS; do
  changed=$( (export "$variable=changed"; fleet_eval_cache_key) )
  [ "$changed" != "$key" ]
  if restore "$changed"; then echo "cache ignored changed $variable" >&2; exit 1; fi
done
touch "$test_root/collected"
if restore "$key"; then echo 'cache accepted garbage-collected paths' >&2; exit 1; fi
rm "$test_root/collected"
printf '{broken' > "$cache/$key.json"
if restore "$key"; then echo 'cache accepted damaged JSON' >&2; exit 1; fi
fleet_eval_cache_save "$cache" "$key" "$results" "$publication" "$retention" "$test_root/roots"
jq '.realization = "system|test/nixos|/tmp/not-a-store-path\n"' "$cache/$key.json" > "$test_root/bad"
mv "$test_root/bad" "$cache/$key.json"
if restore "$key"; then echo 'cache accepted a non-store target' >&2; exit 1; fi
printf 'immutable evaluation reuse: passed\n'

