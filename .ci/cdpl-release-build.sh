#!/usr/bin/env bash
# The files of a cdpl release, made by the release run (`cidr release build`, program `cdpl`; the tests ran on the commit):
#   nixdeploy-v<version>-x86_64-unknown-linux-musl   one static x86_64 Linux binary (musl, linked by the toolchain's own rust-lld)
#   nixdeploy-publisher-v<version>.py                the publisher's queue worker (python3, standard library only)
#   nixdeploy-publication-v<version>.sh              the build side's descriptor helpers (POSIX sh + jq), sourced by the builder
#   fleet-wait-v<version>                            the wait tool (bash, git, curl, jq)
#   cdpl-contrib-v<version>.tar.gz                   the contrib/ helper scripts, entries sorted, owned by 0:0, mtime fixed to the commit time
# The version and the output directory come from the release run; promotion adds SHA256SUMS.
set -euo pipefail
umask 022
: "${CIDR_RELEASE_DIR:?run by cidr release build}"
: "${CIDR_RELEASE_VERSION:?run by cidr release build}"
target=x86_64-unknown-linux-musl
root=$(git rev-parse --show-toplevel)
work=$(mktemp -d)
trap 'find "$work" -delete' EXIT
git -C "$root" archive HEAD | tar -x -C "$work"
cd "$work"
export CARGO_TARGET_DIR="$work/target"
export RUSTC_WRAPPER='' RUSTC_WORKSPACE_WRAPPER='' CARGO_BUILD_RUSTC_WRAPPER='' CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER=''
export CARGO_INCREMENTAL=0

sysroot=$(rustc --print sysroot)
host=$(rustc -vV | sed -n 's/^host: //p')
cargo fetch --locked --target "$target"
cargo_home=${CARGO_HOME:-$HOME/.cargo}
# Build paths end up in panic messages: map every local prefix to a neutral one, so the binary names no machine.
remap=(--remap-path-prefix="$work=/src" --remap-path-prefix="$sysroot=/rustc")
for src in "$cargo_home"/registry/src/*/ "$cargo_home"/git/checkouts/; do
  [ -d "$src" ] && remap+=(--remap-path-prefix="${src%/}=/cargo")
done
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$sysroot/lib/rustlib/$host/bin/rust-lld"
# aws-lc (the TLS library under rustls, in this workspace's dependency chain) defines _GNU_SOURCE, and then the host's glibc
# headers (2.38 and newer) send strtol and sscanf to the C23 variants `__isoc23_*`, which musl does not have, whatever -std says.
# A small object beside the link supplies exactly those names on top of musl's own functions (the C23 additions, a 0b prefix, are
# not used by the library on any path that matters here).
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
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C linker-flavor=ld.lld -C target-feature=+crt-static -C strip=symbols ${remap[*]} -C link-arg=$work/isoc23.o"
# C parts of the dependencies (ring, aws-lc) are compiled by the host's C compiler, with the host's glibc headers, into objects
# that link against musl. So the glibc headers must not ask for anything only glibc has: no hardening that needs its runtime
# (fortify checks, stack protector), the C standard before C23, and no large-file renaming (off_t is 64 bits wide on x86_64 anyway).
export CC_x86_64_unknown_linux_musl="${CC_x86_64_unknown_linux_musl:-cc}"
export NIX_HARDENING_ENABLE= # a Nix compiler wrapper adds the same hardening on its own
export CFLAGS_x86_64_unknown_linux_musl="-U_FORTIFY_SOURCE -D_FORTIFY_SOURCE=0 -fno-stack-protector -std=gnu17 -D_FILE_OFFSET_BITS=32 -ffile-prefix-map=$work=/src -ffile-prefix-map=${cargo_home}=/cargo ${CFLAGS_x86_64_unknown_linux_musl:-}"
# The shim is compiled against musl's own function names: its source includes no glibc redirect (no _GNU_SOURCE here).
"${CC_x86_64_unknown_linux_musl}" ${CFLAGS_x86_64_unknown_linux_musl} -O2 -c "$work/isoc23.c" -o "$work/isoc23.o"

grep -q "^version = \"$CIDR_RELEASE_VERSION\"$" "$work/cdpl/Cargo.toml" || { echo "cdpl/Cargo.toml does not name $CIDR_RELEASE_VERSION" >&2; exit 1; }
cargo build --locked --release --target "$target" -p nixdeploy

out="$CIDR_RELEASE_DIR/nixdeploy-v${CIDR_RELEASE_VERSION}-$target"
install -m 0755 "$CARGO_TARGET_DIR/$target/release/nixdeploy" "$out"
# The release must be a static binary that runs anywhere and answers with the released version.
file -b "$out" | grep -q 'static' || { echo "nixdeploy is not statically linked: $(file -b "$out")" >&2; exit 1; }
[ "$(env -i "$out" --version)" = "nixdeploy $CIDR_RELEASE_VERSION" ] || { echo "nixdeploy --version does not name $CIDR_RELEASE_VERSION" >&2; exit 1; }
env -i "$out" publish-queue --help >/dev/null || { echo "nixdeploy publish-queue --help does not answer" >&2; exit 1; }
if grep -a -q -E "$work|$cargo_home|$sysroot" "$out"; then echo "a build path is left in the binary" >&2; exit 1; fi

install -m 0644 "$work/cdpl/publisher/nixdeploy-publisher.py" "$CIDR_RELEASE_DIR/nixdeploy-publisher-v${CIDR_RELEASE_VERSION}.py"
install -m 0644 "$work/cdpl/publisher/nixdeploy-publication.sh" "$CIDR_RELEASE_DIR/nixdeploy-publication-v${CIDR_RELEASE_VERSION}.sh"
install -m 0755 "$work/cdpl/fleet-wait/fleet-wait" "$CIDR_RELEASE_DIR/fleet-wait-v${CIDR_RELEASE_VERSION}"

# --- contrib helper scripts ----------------------------------------------------------------------------------------
mtime=$(git -C "$root" log -1 --format=%ct HEAD)
tar --sort=name --mtime="@$mtime" --owner=0 --group=0 --numeric-owner --format=gnu -C "$work/cdpl" -cf - contrib | gzip -9 -n > "$CIDR_RELEASE_DIR/cdpl-contrib-v${CIDR_RELEASE_VERSION}.tar.gz"
