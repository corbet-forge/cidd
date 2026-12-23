#!/bin/sh
# Exercise Git's actual URL resolver without contacting any remote.
set -eu
SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_COUNT=0
export GIT_CONFIG_NOSYSTEM GIT_CONFIG_GLOBAL GIT_CONFIG_COUNT
FLEET_SOURCE_FORGE=https://git.example.org
FLEET_SOURCE_REWRITES="old-a/tool:archive/tool-history old-b/tool:archive/tool-history old-a/lib:libre/lib"
. "$SCRIPT_DIR/fleet-package-sources.sh"
prepare_fleet_package_sources
check_url() {
  resolved=$(git ls-remote --get-url "$1")
  [ "$resolved" = "$2" ] || {
    echo "fleet package source resolved outside its expected identity" >&2
    exit 1
  }
}
for mapping in old-a/tool:archive/tool-history old-b/tool:archive/tool-history old-a/lib:libre/lib; do
  old=${mapping%%:*}
  for old_url in "https://github.com/$old.git" "ssh://git@github.com/$old.git" "git@github.com:$old.git"; do
    check_url "$old_url" "https://git.example.org/${mapping#*:}.git"
  done
done
# No broad host or namespace rewrite may capture an unrelated repository or a lookalike host.
for url in https://git.example.org/libre/tool.git \
  https://github.com/other/tool.git \
  https://github.com/old-a/other.git \
  https://github.com.example/old-a/tool.git \
  https://github.com:8443/old-a/tool.git; do
  check_url "$url" "$url"
done
# No table is an error, an empty one rewrites nothing.
if (unset FLEET_SOURCE_REWRITES; prepare_fleet_package_sources 2>/dev/null); then
  echo "fleet package sources: an unset table was accepted" >&2
  exit 1
fi
before=$GIT_CONFIG_COUNT
FLEET_SOURCE_REWRITES='' prepare_fleet_package_sources
[ "$GIT_CONFIG_COUNT" = "$before" ]
echo FLEET_PACKAGE_SOURCES_TEST_OK
