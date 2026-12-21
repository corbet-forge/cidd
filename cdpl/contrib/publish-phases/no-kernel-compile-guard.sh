#!/bin/sh
# Never compile a kernel in CI. Kernels come prebuilt from the
# nix-cachyos-kernel binary cache; when that cache lacks one, the input is
# simply not bumped. This guard reads `nix build --dry-run` output and
# classifies the derivations that would be built locally.
#
# A derivation is a KERNEL when its name (the store path without hash and
# `.drv`) is `linux`, optionally followed by lowercase flavour words
# (cachyos, lto, latest, ...), then a dotted version: linux-6.17.5,
# linux-6.17.5-modules, linux-cachyos-lto-6.17.5. Names with the words
# headers, firmware, pam, doc, docs, manual, man, man-pages, tools or
# rt-tests never count, and linux-firmware-20251011 has no dotted version.
# Everything else that would be built is only reported.
#
# One narrow allowance, derived and not listed: `<kernel>-modules` and `<kernel>-modules-shrunk` (the module-tree repack, e.g. the
# initrd makeModulesClosure, a buildEnv of the kernel's modules) may be built when `<kernel>` itself is NOT in the would-build set,
# i.e. the kernel is fetched from the cache. When the kernel itself would build, it and its repacks stay refused.

NOCOMPILE_MARKER=KERNEL_WOULD_COMPILE
NOCOMPILE_KERNEL_RE='^linux(-[a-z][a-z0-9_]*)*-[0-9]+\.[0-9]+'
NOCOMPILE_NOT_KERNEL_RE='^linux(-[a-z0-9_]+)*-(headers|firmware|pam|doc|docs|manual|man|man-pages|tools|rt-tests)-'

# Derivation paths listed under a "will be built" header, one per line.
nocompile_built_drvs() {
  awk '
    /will be built:/ { on = 1; next }
    /^[^ ]/ { on = 0 }
    on && $1 ~ /\.drv$/ { print $1 }
  ' "$1"
}

# Reads derivation paths on stdin, prints bare names (no hash, no .drv).
nocompile_names() {
  while IFS= read -r nocompile_drv; do
    nocompile_name=${nocompile_drv##*/}
    nocompile_name=${nocompile_name#*-}
    printf '%s\n' "${nocompile_name%.drv}"
  done
}

# 0 when the bare name $1 is `<k>-modules` or `<k>-modules-shrunk` and the kernel `<k>` is not itself among the names that would be
# built ($nocompile_all, set by nocompile_report).
nocompile_is_repack() {
  case "$1" in
    *-modules-shrunk) nocompile_base=${1%-modules-shrunk} ;;
    *-modules) nocompile_base=${1%-modules} ;;
    *) return 1 ;;
  esac
  printf '%s\n' "$nocompile_base" | grep -E "$NOCOMPILE_KERNEL_RE" | grep -Evq "$NOCOMPILE_NOT_KERNEL_RE" || return 1
  ! printf '%s\n' "${nocompile_all:-}" | grep -Fxq -- "$nocompile_base"
}

# Reads bare names on stdin, prints only the kernel ones (or, with $1 = -v,
# only the others).
nocompile_kernel_names() {
  while IFS= read -r nocompile_n; do
    [ -n "$nocompile_n" ] || continue
    if nocompile_is_repack "$nocompile_n"; then
      [ "${1:-}" != -v ] || printf '%s\n' "$nocompile_n"
    elif printf '%s\n' "$nocompile_n" | grep -E "$NOCOMPILE_KERNEL_RE" \
        | grep -Evq "$NOCOMPILE_NOT_KERNEL_RE"; then
      [ "${1:-}" = -v ] || printf '%s\n' "$nocompile_n"
    else
      [ "${1:-}" != -v ] || printf '%s\n' "$nocompile_n"
    fi
  done
}

# $1 = file with dry-run output, $2 = label. Prints the report; returns 1 when
# a kernel would be compiled.
nocompile_report() {
  nocompile_all=$(nocompile_built_drvs "$1" | nocompile_names)
  nocompile_kernels=$(printf '%s\n' "$nocompile_all" | nocompile_kernel_names)
  nocompile_others=$(printf '%s\n' "$nocompile_all" | nocompile_kernel_names -v)
  nocompile_ocount=$(printf '%s\n' "$nocompile_others" | grep -c . || true)
  nocompile_kcount=$(printf '%s\n' "$nocompile_kernels" | grep -c . || true)
  echo "no-kernel-compile-guard[$2]: $nocompile_ocount non-kernel derivation(s) would be built locally" >&2
  if [ "$nocompile_ocount" -gt 0 ]; then
    printf '%s\n' "$nocompile_others" | head -50 | sed 's/^/  would build: /' >&2
  fi
  if [ "$nocompile_kcount" -gt 0 ]; then
    echo "$NOCOMPILE_MARKER[$2]: $nocompile_kcount kernel derivation(s) would be compiled locally; refusing to build" >&2
    printf '%s\n' "$nocompile_kernels" | sed 's/^/  kernel: /' >&2
    return 1
  fi
  return 0
}

nocompile_dry_run() {
  nix build --dry-run --no-link "$@" 2>&1
}

# nocompile_check <label> <installable>...: 0 = no kernel would be built,
# 1 = KERNEL_WOULD_COMPILE, 2 = the dry run itself failed (evaluation error).
nocompile_check() {
  nocompile_label=$1; shift
  nocompile_out=$(mktemp) || return 2
  if ! nocompile_dry_run "$@" > "$nocompile_out"; then
    cat "$nocompile_out" >&2
    rm -f "$nocompile_out"
    echo "no-kernel-compile-guard[$nocompile_label]: dry run failed" >&2
    return 2
  fi
  nocompile_rc=0
  nocompile_report "$nocompile_out" "$nocompile_label" || nocompile_rc=$?
  rm -f "$nocompile_out"
  return "$nocompile_rc"
}
