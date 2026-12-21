#!/bin/sh
set -eu
script_dir=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
. "$script_dir/no-kernel-compile-guard.sh"

test_root=$(mktemp -d "${TMPDIR:-/tmp}/no-kernel-guard-test.XXXXXX")
trap 'find "$test_root" -delete' EXIT HUP INT TERM
s=/nix/store

# Fake `nix build --dry-run` outputs, selected by FIXTURE.
nocompile_dry_run() {
  case "$FIXTURE" in
    kernel)
      cat <<OUT
these 3 derivations will be built:
  $s/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-linux-cachyos-lto-6.17.5.drv
  $s/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-linux-6.17.5-modules.drv
  $s/cccccccccccccccccccccccccccccccc-hello-2.12.drv
these 12 paths will be fetched (1.0 MiB download, 5.0 MiB unpacked):
  $s/dddddddddddddddddddddddddddddddd-glibc-2.40
OUT
      ;;
    clean)
      cat <<OUT
this derivation will be built:
  $s/cccccccccccccccccccccccccccccccc-hello-2.12.drv
these 12 paths will be fetched (1.0 MiB download, 5.0 MiB unpacked):
  $s/dddddddddddddddddddddddddddddddd-linux-6.17.5
OUT
      ;;
    firmware)
      cat <<OUT
these 4 derivations will be built:
  $s/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-linux-firmware-20251011.drv
  $s/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-linux-headers-6.17.5.drv
  $s/cccccccccccccccccccccccccccccccc-linux-pam-1.7.1.drv
  $s/dddddddddddddddddddddddddddddddd-linux-manual-6.17.5.drv
OUT
      ;;
    repack)
      cat <<OUT
these 4 derivations will be built:
  $s/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-linux-cachyos-latest-lto-x86_64-v4-7.2.8-modules.drv
  $s/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-linux-cachyos-latest-lto-x86_64-v4-7.2.8-modules-shrunk.drv
  $s/cccccccccccccccccccccccccccccccc-drbd-9.3.3.drv
  $s/dddddddddddddddddddddddddddddddd-linux-cachyos-latest-lto-x86_64-v4-7.2.8.drv
OUT
      ;;
    repack-only)
      cat <<OUT
these 3 derivations will be built:
  $s/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-linux-cachyos-latest-lto-x86_64-v4-7.2.8-modules.drv
  $s/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-linux-cachyos-latest-lto-x86_64-v4-7.2.8-modules-shrunk.drv
  $s/cccccccccccccccccccccccccccccccc-drbd-9.3.3.drv
OUT
      ;;
    nothing) echo "" ;;
    broken) echo "error: evaluation failed"; return 1 ;;
  esac
}

run() { FIXTURE=$1; nocompile_check test x > "$test_root/out" 2> "$test_root/err"; }

rc=0; run kernel || rc=$?
[ "$rc" -eq 1 ] || { echo "kernel fixture was not rejected (rc=$rc)" >&2; exit 1; }
grep -Fq 'KERNEL_WOULD_COMPILE[test]: 1 kernel' "$test_root/err"
grep -Fq 'kernel: linux-cachyos-lto-6.17.5' "$test_root/err"
grep -Fq 'would build: hello-2.12' "$test_root/err"
grep -Fq '2 non-kernel derivation(s)' "$test_root/err"
if grep -Fq 'glibc' "$test_root/err"; then
  echo "fetched paths were reported as builds" >&2; exit 1
fi

rc=0; run clean || rc=$?
[ "$rc" -eq 0 ] || { echo "clean fixture was rejected" >&2; exit 1; }
grep -Fq '1 non-kernel derivation(s)' "$test_root/err"
if grep -Fq KERNEL_WOULD_COMPILE "$test_root/err"; then
  echo "a fetched kernel was treated as a build" >&2; exit 1
fi

rc=0; run firmware || rc=$?
[ "$rc" -eq 0 ] || { echo "firmware/headers/pam/manual were treated as kernels" >&2; exit 1; }
grep -Fq '4 non-kernel derivation(s)' "$test_root/err"
grep -Fq 'would build: linux-firmware-20251011' "$test_root/err"

rc=0; run nothing || rc=$?
[ "$rc" -eq 0 ]
rc=0; run broken || rc=$?
[ "$rc" -eq 2 ] || { echo "failed dry run was not propagated" >&2; exit 1; }

# Repack allowance, derived: <k>-modules and <k>-modules-shrunk build when <k> itself is not in the would-build set (cached kernel).
rc=0; run repack-only || rc=$?
[ "$rc" -eq 0 ] || { echo "the module-tree repack of a cached kernel was rejected (rc=$rc)" >&2; exit 1; }
grep -Fq '3 non-kernel derivation(s)' "$test_root/err"
# the kernel itself would build: it and its repacks are refused
rc=0; run repack || rc=$?
[ "$rc" -eq 1 ] || { echo "kernel or its repacks passed while the kernel would build (rc=$rc)" >&2; exit 1; }
grep -Fq 'KERNEL_WOULD_COMPILE[test]: 3 kernel' "$test_root/err"
grep -Fq 'kernel: linux-cachyos-latest-lto-x86_64-v4-7.2.8' "$test_root/err"

# Wiring: the batched-realization path must run the guard before realizing anything.
grep -Fq 'fleet_plan_no_kernel_compile "$batch_plan"' "$script_dir/fleet-batched-realization.sh"
echo "no-kernel-compile-guard test: ok"
