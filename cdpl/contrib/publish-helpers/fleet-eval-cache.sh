#!/bin/sh
# Reuse a completed immutable host evaluation, not a deployment verdict.
# Cron still realizes/roots the paths, audits/repairs the signed cache, and
# queues publication. Manual builds always evaluate. Packages use moving input
# refs and are deliberately ineligible.

fleet_eval_cache_key() {
  jq -cnS \
    --arg source "$NIXDEPLOY_SOURCE_REVISION" \
    --arg repository "$NIXDEPLOY_SOURCE_REPOSITORY" \
    --arg lock "$NIXDEPLOY_SOURCE_LOCK_DIGEST" \
    --arg client "$NIXDEPLOY_BUILDER_NIX_VERSION" \
    --arg daemon "$NIXDEPLOY_BUILDER_STORE_VERSION" \
    --arg system "$NIXDEPLOY_ARTIFACT_SYSTEM" \
    --arg hosts "${NIXDEPLOY_HOSTS:-}" \
    --arg planes "${NIXDEPLOY_PLANES:-}" \
    --arg exclude "${NIXDEPLOY_EXCLUDE_TARGETS:-}" \
    '{schema:1,source:$source,repository:$repository,lock:$lock,client:$client,
      daemon:$daemon,system:$system,hosts:$hosts,planes:$planes,exclude:$exclude}' |
    sha256sum | awk '{print $1}'
}

fleet_eval_cache_restore() (
  cache=$1 key=$2 realization=$3 publication=$4 retention=$5
  receipt="$cache/$key.json"
  [ -f "$receipt" ] || return 1
  # Validate all rows before touching this run's plans. A missing or invalid
  # receipt is a cache miss and takes the normal evaluation/recovery path.
  jq -e --arg key "$key" '
    .schema == 1 and .key == $key and
    (.realization | type == "string" and length > 0) and
    (.publication | type == "string" and length > 0) and
    (.retention | type == "string") and
    ([.realization | split("\n")[] | select(length > 0) | split("|") |
      length == 3 and (.[0] | test("^[A-Za-z0-9._-]+$")) and
      (.[2] | test("^/nix/store/[a-z0-9]{32}-[^/[:space:]]+$"))] | all) and
    ([.retention | split("\n")[] | select(length > 0) | split("|") |
      length == 2 and (.[0] | test("^[A-Za-z0-9._-]+$")) and
      (.[1] | test("^/nix/store/[a-z0-9]{32}-[^/[:space:]]+$"))] | all) and
    ([.publication | split("\n")[] | select(length > 0) | split("|") |
      length == 8 and .[0] == "plane"] | all)
  ' "$receipt" >/dev/null 2>&1 || return 1
  paths=$(jq -r '[
    (.realization | split("\n")[] | select(length > 0) | split("|")[2]),
    (.retention | split("\n")[] | select(length > 0) | split("|")[1])
  ] | unique[]' "$receipt") || return 1
  [ -n "$paths" ] || return 1
  set --
  for path in $paths; do set -- "$@" "$path"; done
  nix path-info "$@" >/dev/null 2>&1 || return 1
  jq -rj '.realization' "$receipt" > "$realization" || return 1
  jq -rj '.publication' "$receipt" > "$publication" || return 1
  jq -rj '.retention' "$receipt" > "$retention" || return 1
  echo "FLEET_EVALUATION_REUSED key=$key; realization, cache audit and publication still required"
)

fleet_eval_cache_save() (
  cache=$1 key=$2 results=$3 publication=$4 retained=$5
  fleet_cache_lock_assert_owned || return 1
  case "$cache" in /*) ;; *) return 2 ;; esac
  mkdir -p -m0750 "$cache" || return 1
  temporary=$(mktemp "$cache/.receipt.XXXXXXXX") || return 1
  trap 'rm -f -- "$temporary"' EXIT HUP INT TERM
  jq -cn --arg key "$key" --rawfile realization "$results" \
    --rawfile publication "$publication" --rawfile retention "$retained" \
    '{schema:1,key:$key,realization:$realization,publication:$publication,retention:$retention}' \
    > "$temporary" || return 1
  chmod 0600 "$temporary" || return 1
  mv -f "$temporary" "$cache/$key.json" || return 1
)
