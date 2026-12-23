#!/bin/sh
# Pinned sources whose repository has moved keep their exact commits: Git's insteadOf maps the old GitHub
# address of each onto the place that holds those commits now. The table is the deployer's:
#   FLEET_SOURCE_REWRITES  required, may be empty: words "<old owner/repo>:<new owner/repo>", e.g.
#                          "old-org/tool:new-org/tool old-org/lib:archive/lib"
#   FLEET_SOURCE_FORGE     required when there is a rewrite: the base address of the new place,
#                          e.g. https://git.example.org
prepare_fleet_package_sources() {
  [ -n "${FLEET_SOURCE_REWRITES+set}" ] || {
    echo "nixdeploy-build: FLEET_SOURCE_REWRITES is not set (empty: nothing to rewrite)" >&2
    return 1
  }
  GIT_CONFIG_COUNT=${GIT_CONFIG_COUNT:-0}
  case "$GIT_CONFIG_COUNT" in ''|*[!0-9]*) return 1 ;; esac
  for fleet_source_mapping in $FLEET_SOURCE_REWRITES; do
    [ -n "${FLEET_SOURCE_FORGE:-}" ] || {
      echo "nixdeploy-build: FLEET_SOURCE_FORGE is not set" >&2
      return 1
    }
    fleet_source_old=${fleet_source_mapping%%:*}
    fleet_source_new=${fleet_source_mapping#*:}
    for fleet_source_url in \
      "https://github.com/$fleet_source_old.git" \
      "ssh://git@github.com/$fleet_source_old.git" \
      "git@github.com:$fleet_source_old.git"; do
      export "GIT_CONFIG_KEY_$GIT_CONFIG_COUNT=url.$FLEET_SOURCE_FORGE/$fleet_source_new.git.insteadOf"
      export "GIT_CONFIG_VALUE_$GIT_CONFIG_COUNT=$fleet_source_url"
      GIT_CONFIG_COUNT=$((GIT_CONFIG_COUNT + 1))
    done
  done
  export GIT_CONFIG_COUNT
}
