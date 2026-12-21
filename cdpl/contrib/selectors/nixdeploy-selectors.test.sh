#!/bin/sh
set -eu

. "$(dirname "$0")/nixdeploy-selectors.sh"

pass=0
fail=0

expect_selected() {
  label="$1"; host="$2"; plane="$3"; want="$4"
  if nixdeploy_selected "$host" "$plane"; then got=yes; else got=no; fi
  if [ "$got" = "$want" ]; then
    pass=$((pass + 1))
  else
    echo "FAIL: $label: got $got, expected $want" >&2
    fail=$((fail + 1))
  fi
}

unset NIXDEPLOY_HOSTS NIXDEPLOY_PLANES NIXDEPLOY_EXCLUDE_TARGETS
expect_selected "no filters" host-a nixos yes
# Automatic publication has no permanent migration deny-list. These previously
# held planes must receive the same unfiltered current-source selection.
expect_selected "automatic server update" server-a nixos yes
expect_selected "automatic laptop system update" laptop-a system-manager yes
expect_selected "automatic laptop user update" laptop-a home-manager yes

NIXDEPLOY_HOSTS="host-a host-b"
unset NIXDEPLOY_PLANES
expect_selected "host hit" host-a nixos yes
expect_selected "host miss" host-c nixos no

unset NIXDEPLOY_HOSTS
NIXDEPLOY_PLANES="nixos home-manager"
expect_selected "plane hit" host-c home-manager yes
expect_selected "plane miss" host-c system-manager no

NIXDEPLOY_HOSTS="host-a host-b"
NIXDEPLOY_PLANES="nixos home-manager"
expect_selected "intersection hit" host-b home-manager yes
expect_selected "intersection host miss" host-c home-manager no
expect_selected "intersection plane miss" host-b system-manager no

NIXDEPLOY_HOSTS="host-a"
NIXDEPLOY_PLANES="nixos"
nixdeploy_validate_selectors "host-a host-b" "nixos home-manager"

NIXDEPLOY_HOSTS="unknown"
if nixdeploy_validate_selectors "host-a host-b" "nixos home-manager" >/dev/null 2>&1; then
  echo "FAIL: unknown host was accepted" >&2
  fail=$((fail + 1))
else
  pass=$((pass + 1))
fi

NIXDEPLOY_HOSTS="host-a"
NIXDEPLOY_PLANES="unknown"
if nixdeploy_validate_selectors "host-a host-b" "nixos home-manager" >/dev/null 2>&1; then
  echo "FAIL: unknown plane was accepted" >&2
  fail=$((fail + 1))
else
  pass=$((pass + 1))
fi

NIXDEPLOY_HOSTS='host-*'
NIXDEPLOY_PLANES="nixos"
if nixdeploy_validate_selectors "host-a host-b" "nixos home-manager" >/dev/null 2>&1; then
  echo "FAIL: glob metacharacters were accepted in a host selector" >&2
  fail=$((fail + 1))
else
  pass=$((pass + 1))
fi

unset NIXDEPLOY_HOSTS NIXDEPLOY_PLANES
NIXDEPLOY_EXCLUDE_TARGETS="host-a/nixos host-b/home-manager"
if nixdeploy_validate_selectors "host-a host-b" "nixos home-manager"; then
  pass=$((pass + 1))
else
  echo "FAIL: valid excluded targets were rejected" >&2
  fail=$((fail + 1))
fi
expect_selected "excluded host/plane" host-a nixos no
expect_selected "unheld plane on same host" host-a home-manager yes
expect_selected "unheld host with same plane" host-b nixos yes

NIXDEPLOY_EXCLUDE_TARGETS="host-a"
if nixdeploy_validate_selectors "host-a host-b" "nixos home-manager" >/dev/null 2>&1; then
  echo "FAIL: excluded target without a plane was accepted" >&2
  fail=$((fail + 1))
else
  pass=$((pass + 1))
fi

NIXDEPLOY_EXCLUDE_TARGETS="unknown/nixos"
if nixdeploy_validate_selectors "host-a host-b" "nixos home-manager" >/dev/null 2>&1; then
  echo "FAIL: unknown excluded host was accepted" >&2
  fail=$((fail + 1))
else
  pass=$((pass + 1))
fi

NIXDEPLOY_EXCLUDE_TARGETS="host-a/unknown"
if nixdeploy_validate_selectors "host-a host-b" "nixos home-manager" >/dev/null 2>&1; then
  echo "FAIL: unknown excluded plane was accepted" >&2
  fail=$((fail + 1))
else
  pass=$((pass + 1))
fi

unset NIXDEPLOY_EXCLUDE_TARGETS

if nixdeploy_validate_named_selector package "pkg-a" "pkg-a pkg-b"; then
  pass=$((pass + 1))
else
  echo "FAIL: valid package selector was rejected" >&2
  fail=$((fail + 1))
fi

if nixdeploy_validate_named_selector package "missing" "pkg-a pkg-b" >/dev/null 2>&1; then
  echo "FAIL: unknown package selector was accepted" >&2
  fail=$((fail + 1))
else
  pass=$((pass + 1))
fi

printf 'nixdeploy selectors: %s passed, %s failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
