#!/bin/sh
# Historical CareerVector gitlinks retain their exact commits. The private
# Sporewright pin is isolated in its private archive, not the fresh public repo.
prepare_fleet_package_sources() {
  GIT_CONFIG_COUNT=${GIT_CONFIG_COUNT:-0}
  case "$GIT_CONFIG_COUNT" in ''|*[!0-9]*) return 1 ;; esac
  for fleet_source_mapping in \
    corbet-labs/sporewright:corbet-archv/corbet-foss--sporewright-private-history \
    corbet-foss/sporewright:corbet-archv/corbet-foss--sporewright-private-history \
    corbet-labs/typst-compile:corbet-libre/typst-compile \
    corbet-libs/typst-compile:corbet-libre/typst-compile; do
    fleet_source_old=${fleet_source_mapping%%:*}
    fleet_source_new=${fleet_source_mapping#*:}
    for fleet_source_url in \
      "https://github.com/$fleet_source_old.git" \
      "ssh://git@github.com/$fleet_source_old.git" \
      "git@github.com:$fleet_source_old.git"; do
      export "GIT_CONFIG_KEY_$GIT_CONFIG_COUNT=url.https://git.corbet.ch/$fleet_source_new.git.insteadOf"
      export "GIT_CONFIG_VALUE_$GIT_CONFIG_COUNT=$fleet_source_url"
      GIT_CONFIG_COUNT=$((GIT_CONFIG_COUNT + 1))
    done
  done
  export GIT_CONFIG_COUNT
}
