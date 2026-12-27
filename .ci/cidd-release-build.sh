#!/usr/bin/env bash
# The files of a cidd release, made by the release run (`cidr release build`, program `cidd`; the tests ran on the commit):
#   cidd-v<version>-x86_64-unknown-linux-musl    one static x86_64 Linux binary (musl, linked by the toolchain's own rust-lld)
#   cidd-v<version>-aarch64-unknown-linux-musl   one static aarch64 Linux binary (musl, linked by the toolchain's own rust-lld)
# The version and the output directory come from the release run; promotion adds SHA256SUMS.
set -euo pipefail
umask 022
: "${CIDR_RELEASE_DIR:?run by cidr release build}"
: "${CIDR_RELEASE_VERSION:?run by cidr release build}"
root=$(git rev-parse --show-toplevel)
work=$(mktemp -d)
trap 'find "$work" -delete' EXIT
git -C "$root" archive HEAD | tar -x -C "$work"
cd "$work"
# No compiler cache, wrapper or incremental setting of the job's environment may touch the release's bytes: the same commit must
# give the same file on any machine (a rebuild by a reviewer compares the checksum).
export RUSTC_WRAPPER='' RUSTC_WORKSPACE_WRAPPER='' CARGO_BUILD_RUSTC_WRAPPER='' CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER=''
export CARGO_INCREMENTAL=0
export NIX_HARDENING_ENABLE= # a Nix compiler wrapper adds the same hardening on its own

sysroot=$(rustc --print sysroot)
host=$(rustc -vV | sed -n 's/^host: //p')
host_arch=${host%%-*}
cargo_home=${CARGO_HOME:-$HOME/.cargo}
# The dependencies are fetched first, so their registry and git directories exist when the remap list below is built: on a
# cold cargo home they would be missing from it, and the build-path check would refuse the binary.
for t in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
  cargo fetch --locked --target "$t"
done
# Build paths end up in panic messages: map every local prefix to a neutral one, so the binary names no machine.
remap=(--remap-path-prefix="$work=/src" --remap-path-prefix="$sysroot=/rustc")
for src in "$cargo_home"/registry/src/*/ "$cargo_home"/git/checkouts/; do
  [ -d "$src" ] && remap+=(--remap-path-prefix="${src%/}=/cargo")
done
# aws-lc (the TLS library under rustls, in cidd's dependency chain) defines _GNU_SOURCE, and then the host's glibc headers (2.38
# and newer) send strtol and sscanf to the C23 variants `__isoc23_*`, which musl does not have, whatever -std says. A small object
# beside the link supplies exactly those names on top of musl's own functions (the C23 additions, a 0b prefix, are not used by the
# library on any path that matters here).
cat > "$work/isoc23.c" <<'SHIM'
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
long __isoc23_strtol(const char *s, char **e, int b) { return strtol(s, e, b); }
unsigned long __isoc23_strtoul(const char *s, char **e, int b) { return strtoul(s, e, b); }
long long __isoc23_strtoll(const char *s, char **e, int b) { return strtoll(s, e, b); }
unsigned long long __isoc23_strtoull(const char *s, char **e, int b) { return strtoull(s, e, b); }
int __isoc23_sscanf(const char *s, const char *f, ...) { va_list a; va_start(a, f); int r = vsscanf(s, f, a); va_end(a); return r; }
SHIM

grep -q "^version = \"$CIDR_RELEASE_VERSION\"$" "$work/cidd/Cargo.toml" || { echo "cidd/Cargo.toml does not name $CIDR_RELEASE_VERSION" >&2; exit 1; }

# The C parts of the aarch64 program need a compiler that writes aarch64 objects. It is named here by the exact nixpkgs commit, like
# the Go tools name theirs (corbet-forge/cido), and comes from the binary cache. Until 0.3.2 this looked for one that happened to lie
# in the runner's /nix/store: the store's cleaning took it away, and the release failed after the x86_64 build (2026-12-27).
aarch64_nixpkgs='github:NixOS/nixpkgs/b7c2ada94fe99c15b0dbcf4d11fd7850b957a436?narHash=sha256-IItrdb7Puk05RqOBWZYFC5X6Wl1sJmCfh5MWVHw5iMM='
resolve_aarch64_cc() {
  if [ -n "${CC_aarch64_unknown_linux_musl:-}" ]; then printf '%s\n' "$CC_aarch64_unknown_linux_musl"; return 0; fi
  local out
  out=$(nix --extra-experimental-features 'nix-command flakes' build --no-link --print-out-paths "$aarch64_nixpkgs#pkgsCross.aarch64-multiplatform-musl.stdenv.cc^out") || return 1
  printf '%s\n' "$out/bin/aarch64-unknown-linux-musl-gcc"
}

build_target() {
  local triple=$1 pkg=$2 bin=$3 want_version=$4
  local upper lower arch cc cxx ar cflags shimobj target_dir out
  upper=$(printf '%s' "$triple" | tr 'a-z-' 'A-Z_')
  lower=$(printf '%s' "$triple" | tr '-' '_')
  arch=${triple%%-*}
  target_dir="$work/target-$triple"
  shimobj="$work/isoc23-$triple.o"
  export "CARGO_TARGET_${upper}_LINKER=$sysroot/lib/rustlib/$host/bin/rust-lld"
  if [ "$triple" = aarch64-unknown-linux-musl ]; then
    # The runner's shared toolchain may lack the aarch64 musl stdlib; fetch it once (rustup needs network for this one target).
    rustup target list --installed 2>/dev/null | grep -qx "$triple" || rustup target add "$triple"
    cc=$(resolve_aarch64_cc) || { echo "the pinned aarch64 musl compiler could not be fetched (see above)" >&2; exit 1; }
    cxx=${cc%gcc}g++ ; [ -x "$cxx" ] || cxx=
    ar=${cc%gcc}ar ; [ -x "$ar" ] || ar=
    eval "cflags=\"\${CFLAGS_${lower}:-}\""
    cflags="-U_FORTIFY_SOURCE -D_FORTIFY_SOURCE=0 -fno-stack-protector -std=gnu17 -D_FILE_OFFSET_BITS=32 -ffile-prefix-map=$work=/src -ffile-prefix-map=${cargo_home}=/cargo $cflags"
  else
    eval "cc=\"\${CC_${lower}:-cc}\""
    cxx=
    ar=
    eval "cflags=\"\${CFLAGS_${lower}:-}\""
    cflags="-U_FORTIFY_SOURCE -D_FORTIFY_SOURCE=0 -fno-stack-protector -std=gnu17 -D_FILE_OFFSET_BITS=32 -ffile-prefix-map=$work=/src -ffile-prefix-map=${cargo_home}=/cargo $cflags"
  fi
  # The shim is compiled against musl's own function names: its source includes no glibc redirect (no _GNU_SOURCE here).
  # shellcheck disable=SC2086
  "$cc" $cflags -O2 -c "$work/isoc23.c" -o "$shimobj"
  export "CARGO_TARGET_${upper}_RUSTFLAGS=-C linker-flavor=ld.lld -C target-feature=+crt-static -C strip=symbols ${remap[*]} -C link-arg=$shimobj"
  # shellcheck disable=SC2086
  env "CC_${lower}=$cc" ${cxx:+CXX_${lower}="$cxx"} ${ar:+AR_${lower}="$ar"} "CFLAGS_${lower}=$cflags" "TARGET_CC=$cc" \
    CARGO_TARGET_DIR="$target_dir" \
    cargo build --locked --release --target "$triple" -p "$pkg"
  out="$CIDR_RELEASE_DIR/${bin}-v${CIDR_RELEASE_VERSION}-$triple"
  install -m 0755 "$target_dir/$triple/release/$bin" "$out"
  # The release must be a static binary for the right machine that runs anywhere and answers with the released version.
  file -b "$out" | grep -q 'static' || { echo "$bin ($triple) is not statically linked: $(file -b "$out")" >&2; exit 1; }
  case "$triple" in
    x86_64-*) file -b "$out" | grep -q 'x86-64' || { echo "$bin ($triple) is not an x86_64 binary: $(file -b "$out")" >&2; exit 1; } ;;
    aarch64-*) file -b "$out" | grep -q 'ARM aarch64' || { echo "$bin ($triple) is not an aarch64 binary: $(file -b "$out")" >&2; exit 1; } ;;
  esac
  if [ "$arch" = "$host_arch" ]; then
    [ "$(env -i "$out" --version)" = "$want_version" ] || { echo "$bin --version does not name $CIDR_RELEASE_VERSION" >&2; exit 1; }
  elif command -v qemu-aarch64 >/dev/null 2>&1; then
    [ "$(qemu-aarch64 "$out" --version)" = "$want_version" ] || { echo "$bin (aarch64, qemu) --version does not name $CIDR_RELEASE_VERSION" >&2; exit 1; }
  else
    echo "$bin ($triple): foreign-arch binary verified statically only (no qemu-aarch64 on this host)" >&2
  fi
  if grep -a -q -E "$work|$cargo_home|$sysroot" "$out"; then echo "a build path is left in the binary" >&2; exit 1; fi
}

build_target x86_64-unknown-linux-musl cidd cidd "cidd $CIDR_RELEASE_VERSION"
build_target aarch64-unknown-linux-musl cidd cidd "cidd $CIDR_RELEASE_VERSION"
