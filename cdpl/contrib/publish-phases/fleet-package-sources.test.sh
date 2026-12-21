#!/bin/sh
# Exercise Git's actual URL resolver without contacting any remote.
set -eu
SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_COUNT=0
export GIT_CONFIG_NOSYSTEM GIT_CONFIG_GLOBAL GIT_CONFIG_COUNT
. "$SCRIPT_DIR/fleet-package-sources.sh"
prepare_fleet_package_sources
check_url() {
  resolved=$(git ls-remote --get-url "$1")
  [ "$resolved" = "$2" ] || {
    echo "fleet package source resolved outside its expected identity" >&2
    exit 1
  }
}
for old_owner in corbet-labs corbet-foss; do
  for old_url in "https://github.com/$old_owner/sporewright.git" \
    "ssh://git@github.com/$old_owner/sporewright.git" \
    "git@github.com:$old_owner/sporewright.git"; do
    check_url "$old_url" https://git.corbet.ch/corbet-archv/corbet-foss--sporewright-private-history.git
  done
done
for old_owner in corbet-labs corbet-libs; do
  for old_url in "https://github.com/$old_owner/typst-compile.git" \
    "ssh://git@github.com/$old_owner/typst-compile.git" \
    "git@github.com:$old_owner/typst-compile.git"; do
    check_url "$old_url" https://git.corbet.ch/corbet-libre/typst-compile.git
  done
done
# Fresh public Sporewright keeps its independent identity. No broad host or
# namespace rewrite may capture it, an unrelated upstream, or a lookalike host.
for url in https://git.corbet.ch/corbet-libre/sporewright.git \
  https://github.com/typst/typst.git \
  https://github.com/corbet-labs/other.git \
  https://github.com.example/corbet-labs/sporewright.git \
  https://github.com:8443/corbet-labs/sporewright.git; do
  check_url "$url" "$url"
done
echo FLEET_PACKAGE_SOURCES_TEST_OK
