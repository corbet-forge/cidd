#!/bin/sh
# Shared selector semantics for delivery actions.
#
# NIXDEPLOY_HOSTS and NIXDEPLOY_PLANES are whitespace-separated allow-lists.
# An unset axis means "all".  When both are set a target must match both: the
# intersection is what makes host and plane independently steerable.
# NIXDEPLOY_EXCLUDE_TARGETS is a whitespace-separated host/plane deny-list.
# It is evaluated last, so a rollout hold cannot be defeated by a broad
# automatic allow-list.

nixdeploy_validate_token() (
  kind="$1"
  value="$2"
  case "$value" in
    ""|*[!A-Za-z0-9._@-]*)
      echo "nixdeploy: invalid $kind '$value'" >&2
      exit 2
      ;;
  esac
)

nixdeploy_contains_word() (
  needle="$1"
  haystack="$2"
  set -f
  for word in $haystack; do
    [ "$word" = "$needle" ] && exit 0
  done
  exit 1
)

nixdeploy_selected() (
  host="$1"
  plane="$2"
  [ -z "${NIXDEPLOY_HOSTS:-}" ] || nixdeploy_contains_word "$host" "$NIXDEPLOY_HOSTS" || exit 1
  [ -z "${NIXDEPLOY_PLANES:-}" ] || nixdeploy_contains_word "$plane" "$NIXDEPLOY_PLANES" || exit 1
  if nixdeploy_contains_word "$host/$plane" "${NIXDEPLOY_EXCLUDE_TARGETS:-}"; then
    exit 1
  fi
  exit 0
)

nixdeploy_validate_selectors() (
  valid_hosts="$1"
  valid_planes="$2"
  set -f
  for host in ${NIXDEPLOY_HOSTS:-}; do
    nixdeploy_validate_token host "$host" || exit $?
    if ! nixdeploy_contains_word "$host" "$valid_hosts"; then
      echo "nixdeploy: unknown host '$host'" >&2
      exit 2
    fi
  done
  for plane in ${NIXDEPLOY_PLANES:-}; do
    nixdeploy_validate_token plane "$plane" || exit $?
    if ! nixdeploy_contains_word "$plane" "$valid_planes"; then
      echo "nixdeploy: unknown plane '$plane' (expected one of: $valid_planes)" >&2
      exit 2
    fi
  done
  for target in ${NIXDEPLOY_EXCLUDE_TARGETS:-}; do
    case "$target" in
      */*)
        host=${target%%/*}
        plane=${target#*/}
        ;;
      *)
        echo "nixdeploy: invalid excluded target '$target' (expected host/plane)" >&2
        exit 2
        ;;
    esac
    nixdeploy_validate_token host "$host" || exit $?
    nixdeploy_validate_token plane "$plane" || exit $?
    if ! nixdeploy_contains_word "$host" "$valid_hosts"; then
      echo "nixdeploy: unknown excluded host '$host'" >&2
      exit 2
    fi
    if ! nixdeploy_contains_word "$plane" "$valid_planes"; then
      echo "nixdeploy: unknown excluded plane '$plane' (expected one of: $valid_planes)" >&2
      exit 2
    fi
  done
)

nixdeploy_validate_named_selector() (
  kind="$1"
  selected="$2"
  valid="$3"
  set -f
  for value in $selected; do
    nixdeploy_validate_token "$kind" "$value" || exit $?
    if ! nixdeploy_contains_word "$value" "$valid"; then
      echo "nixdeploy: unknown $kind '$value' (expected one of: $valid)" >&2
      exit 2
    fi
  done
)
