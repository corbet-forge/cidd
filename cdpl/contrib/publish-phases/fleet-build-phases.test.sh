#!/bin/sh
set -eu

script_dir=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
. "$script_dir/../publish-helpers/fleet-cache-lock.sh"
. "$script_dir/fleet-build-phases.sh"

test_root=$(mktemp -d "$PWD/.fleet-build-phases-test.XXXXXX")
lock="$test_root/cache-writer.lock"
plan="$test_root/plan"
retention_plan="$test_root/retention-plan"
retention_plan_next="$test_root/retention-plan-next"
results="$test_root/results"
out_link="$test_root/realized"
failed_out_link="$test_root/failed-realized"
failure_log="$test_root/failure.log"
store="$test_root/store"
log="$test_root/nix.log"
target_a="$store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-target-a"
target_b="$store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-target-b"
shared="$store/cccccccccccccccccccccccccccccccc-shared"
cargo_a="$store/dddddddddddddddddddddddddddddddd-cargo-a"
cargo_b="$store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-cargo-b"
retention_roots="$test_root/cargo-roots"
drv_plan="$test_root/drv-plan"
drv_a="/nix/store/ffffffffffffffffffffffffffffffff-target-a.drv"
drv_b="/nix/store/gggggggggggggggggggggggggggggggg-target-b.drv"
run_roots_base="$test_root/realization-roots"
req_spool="$test_root/mirror-spool"
first_run_roots=
second_run_roots=

cleanup() {
  for owned_run_roots in "$first_run_roots" "$second_run_roots"; do
    [ -n "$owned_run_roots" ] || continue
    rm -f "$owned_run_roots/result" "$owned_run_roots/result-1" "$owned_run_roots/unexpected"
    rmdir "$owned_run_roots" 2>/dev/null || true
  done
  rm -f "$req_spool/request" "$req_spool"/.request.* 2>/dev/null || true
  rmdir "$req_spool" 2>/dev/null || true
  rmdir "$run_roots_base" 2>/dev/null || true
  rm -f "$lock/owner" "$plan" "$retention_plan" "$retention_plan_next" \
    "$results" "$out_link" "$out_link-1" \
    "$failed_out_link" "$failure_log" \
    "$drv_plan" "$test_root/drv-results" "$test_root/drv-realized" "$test_root/drv-realized-1" \
    "$test_root/drv-failed" "$test_root/drv-failed-results" \
    "$retention_roots/cbar" \
    "$log"
  rmdir "$lock" "$target_a" "$target_b" "$shared" "$cargo_a" "$cargo_b" \
    "$retention_roots" "$store" "$test_root" \
    2>/dev/null || true
}
trap cleanup EXIT HUP INT TERM

mkdir -p "$target_a" "$target_b" "$shared" "$cargo_a" "$cargo_b"
: > "$log"
NIXDEPLOY_STORE_ROOT="$store"
export NIXDEPLOY_STORE_ROOT

# The rescue host's publication plan: its nixos plane stays the host's own toplevel and the rescue bundle is
# only the nixrescue boot role. 54c9d042 published the rescue release as the nixos artifact because
# the planners clobbered the caller's realization_id; the plan lines are checked exactly here.
boot_real="$test_root/boot-real"
boot_pub="$test_root/boot-pub"
: > "$boot_real"
: > "$boot_pub"
fleet_plan_installable() { printf '%s^out\n' "/nix/store/hhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhh-$1-$2.drv"; }
if (unset FLEET_RESCUE_HOST; fleet_plan_nixos_boot_plane "$boot_pub" "$boot_real" node-b node-b nixos-node-b 2>/dev/null); then
  echo "fleet build phases test: an unset rescue host was accepted" >&2
  exit 1
fi
FLEET_RESCUE_HOST=node-a-flake
realization_id=nixos-node-a-flake
fleet_plan_realization "$boot_real" "$realization_id" node-a-flake/nixos "$(fleet_plan_installable nixos node-a-flake)"
fleet_plan_nixos_boot_plane "$boot_pub" "$boot_real" node-a-flake node-a "$realization_id"
fleet_plan_nixos_boot_plane "$boot_pub" "$boot_real" node-b node-b nixos-node-b
[ "$realization_id" = nixos-node-a-flake ] || {
  echo "fleet build phases test: a planner overwrote the caller's realization_id" >&2
  exit 1
}
[ "$(sed -n 1p "$boot_pub")" = "plane|node-a|nixos|nixos|-|managed|nixos-node-a-flake|node-a-nixrescue" ] || {
  echo "fleet build phases test: node-a plane is not primary nixos-node-a-flake + rescue node-a-nixrescue" >&2
  cat "$boot_pub" >&2
  exit 1
}
[ "$(sed -n 2p "$boot_pub")" = "plane|node-b|nixos|nixos|-|none|nixos-node-b|-" ] || {
  echo "fleet build phases test: an unmanaged NixOS host gained boot authority" >&2
  exit 1
}
[ "$(cut -d'|' -f1 "$boot_real" | tr '\n' ' ')" = "nixos-node-a-flake node-a-nixrescue " ]
rm -f "$boot_real" "$boot_pub"
unset -f fleet_plan_installable
unset realization_id

# Roots live outside source/credential scratch, with independent run ownership.
# Releasing one completed run must neither follow its links nor touch another
# run. Unknown directory contents must survive a failed release.
if fleet_create_realization_roots relative/path >/dev/null 2>&1; then
  echo "fleet build phases test: relative root directory accepted" >&2
  exit 1
fi
if fleet_create_realization_roots /nix/store >/dev/null 2>&1; then
  echo "fleet build phases test: store itself accepted as root directory" >&2
  exit 1
fi
mkdir -m0770 "$run_roots_base"
first_run_roots=$(fleet_create_realization_roots "$run_roots_base")
second_run_roots=$(fleet_create_realization_roots "$run_roots_base")
[ "$first_run_roots" != "$second_run_roots" ]
[ "$(stat -c %a "$run_roots_base")" = 770 ]
ln -s "$target_a" "$first_run_roots/result"
ln -s "$target_b" "$first_run_roots/result-1"
ln -s "$target_a" "$second_run_roots/result"
fleet_finish_realization_roots "$second_run_roots" 1 0
[ -L "$second_run_roots/result" ]
fleet_finish_realization_roots "$second_run_roots" 0 1
[ -L "$second_run_roots/result" ]
: > "$first_run_roots/unexpected"
if fleet_release_realization_roots "$first_run_roots" >/dev/null 2>&1; then
  echo "fleet build phases test: unknown root directory content removed" >&2
  exit 1
fi
[ -f "$first_run_roots/unexpected" ]
[ -L "$second_run_roots/result" ]
[ -d "$target_a" ] && [ -d "$target_b" ]
rm "$first_run_roots/unexpected"
fleet_release_realization_roots "$first_run_roots"
fleet_finish_realization_roots "$second_run_roots" 0 0
[ ! -e "$second_run_roots" ]
first_run_roots=
second_run_roots=
rmdir "$run_roots_base"

# The fake Nix command proves orchestration without evaluating or building. Its
# two installables deliberately share one closure path so the cache phase can
# prove it audits the union once instead of repeating work per target.
nix() {
  command=$1
  shift
  case "$command" in
    build)
      out=
      attrs=
      while [ "$#" -gt 0 ]; do
        case "$1" in
          --keep-going) shift ;;
          --out-link) out=$2; shift 2 ;;
          *) attrs="$attrs $1"; shift ;;
        esac
      done
      printf 'build|%s\n' "$attrs" >> "$log"
      case "$attrs" in
        " flake#a flake#b"|" $drv_a^out $drv_b^out")
          if [ "${FAKE_BUILD_FAIL:-0}" = 1 ]; then
            # Simulate the hard direction for positional diagnostics: the first
            # installable fails and Nix compacts the second into the first link.
            ln -s "$target_b" "$out"
            return 1
          fi
          ln -s "$target_a" "$out"
          ln -s "$target_b" "$out-1"
          ;;
        " flake#cargo-a")
          [ "${FAKE_RETENTION_FAIL:-0}" != 1 ] || return 1
          ln -sfn "$cargo_a" "$out"
          ;;
        " flake#cargo-b")
          [ "${FAKE_RETENTION_FAIL:-0}" != 1 ] || return 1
          ln -sfn "$cargo_b" "$out"
          ;;
        *) return 2 ;;
      esac
      ;;
    eval)
      printf 'eval|%s\n' "$*" >> "$log"
      [ "$1" = --raw ]
      case "$2" in
        flake#a) printf '%s\n' "$target_a" ;;
        flake#b) printf '%s\n' "$target_b" ;;
        *) return 1 ;;
      esac
      ;;
    path-info)
      if [ "$#" -eq 1 ] && [ "$1" = "$drv_a^out" ]; then
        [ "${FAKE_BUILD_FAIL:-0}" != 1 ] || return 1
        printf '%s\n' "$target_a"
      elif [ "$#" -eq 1 ] && [ "$1" = "$drv_b^out" ]; then
        printf '%s\n' "$target_b"
      elif [ "$#" -eq 1 ]; then
        if [ "${FAKE_BUILD_FAIL:-0}" = 1 ] && [ "$1" = "$target_a" ]; then
          return 1
        fi
        [ "$1" = "$target_a" ] || [ "$1" = "$target_b" ]
      elif [ "${1:-}" = "--store" ]; then
        printf 'verify|%s\n' "$*" >> "$log"
      else
        [ "${1:-}" = "-r" ]
        printf 'path-info-local|%s\n' "$*" >> "$log"
        printf '%s\n%s\n%s\n%s\n' "$target_a" "$shared" "$target_b" "$shared"
      fi
      ;;
    copy)
      printf 'copy|%s\n' "$*" >> "$log"
      ;;
    *)
      echo "unexpected fake nix command: $command $*" >&2
      return 2
      ;;
  esac
}

fleet_plan_realization "$plan" target-a "target a" 'flake#a'
fleet_plan_realization "$plan" target-b "target b" 'flake#b'
if fleet_plan_realization "$plan" target-a "duplicate" 'flake#duplicate'; then
  echo "fleet build phases test: duplicate realization ID was accepted" >&2
  exit 1
fi

# Crane outputs are a separate host-store retention plan. They are never added
# to the public binary-cache realization results, and their stable logical
# names hold exactly one current out-link generation.
fleet_plan_retention_root "$retention_plan" cbar 'flake#cargo-a'
if fleet_plan_retention_root "$retention_plan" cbar 'flake#duplicate'; then
  echo "fleet build phases test: duplicate retention root was accepted" >&2
  exit 1
fi
if fleet_plan_retention_root "$retention_plan" '../escape' 'flake#escape'; then
  echo "fleet build phases test: unsafe retention root was accepted" >&2
  exit 1
fi
if fleet_refresh_retention_roots "$retention_plan" "$retention_roots" >/dev/null 2>&1; then
  echo "fleet build phases test: retention refreshed without realizer ownership" >&2
  exit 1
fi

FLEET_CACHE_LOCK="$lock"
FLEET_LOCK_WAIT_TIMEOUT=2
FLEET_LOCK_HEARTBEAT_INTERVAL=60
FLEET_LOCK_RETRY_INTERVAL=1
acquire_fleet_cache_lock
fleet_refresh_retention_roots "$retention_plan" "$retention_roots"
[ "$(readlink -f "$retention_roots/cbar")" = "$cargo_a" ]

fleet_plan_retention_root "$retention_plan_next" cbar 'flake#cargo-b'
fleet_refresh_retention_roots "$retention_plan_next" "$retention_roots"
[ "$(readlink -f "$retention_roots/cbar")" = "$cargo_b" ]
[ "$(find "$retention_roots" -maxdepth 1 -type l | wc -l)" -eq 1 ]

FAKE_RETENTION_FAIL=1
export FAKE_RETENTION_FAIL
if fleet_refresh_retention_roots "$retention_plan" "$retention_roots" >/dev/null 2>&1; then
  echo "fleet build phases test: failed retention refresh reported success" >&2
  exit 1
fi
unset FAKE_RETENTION_FAIL
[ "$(readlink -f "$retention_roots/cbar")" = "$cargo_b" ]
release_fleet_cache_lock
trap cleanup EXIT HUP INT TERM

builds_before_realization=$(grep -c '^build|' "$log")
fleet_realize_plan "$plan" "$results" "$out_link"
[ "$(fleet_realized_path "$results" target-a)" = "$target_a" ]
[ "$(fleet_realized_path "$results" target-b)" = "$target_b" ]
[ -L "$out_link" ]
[ -L "$out_link-1" ]
[ "$(grep -c '^build|' "$log")" -eq "$((builds_before_realization + 1))" ]

# --keep-going preserves Nix's own derivation diagnostics. The wrapper adds an
# exact label/installable summary from the deterministic out-link positions so
# one failed member of a large batch is not reduced to an anonymous batch error.
FAKE_BUILD_FAIL=1
export FAKE_BUILD_FAIL
if fleet_realize_plan "$plan" "$test_root/failed-results" "$failed_out_link" \
  2> "$failure_log"; then
  echo "fleet build phases test: partial fake batch unexpectedly succeeded" >&2
  exit 1
fi
unset FAKE_BUILD_FAIL
grep -Fq 'target a: BUILD FAILED for flake#a' "$failure_log"
grep -Fq "target b: REALIZED $target_b" "$failure_log"
# per-host release: the labels that did not build are written next to the results, and only those
[ "$(cat "$test_root/failed-results.failed")" = "target a" ]

# fleet-build plans derivations (<drv>^<outputs>): the same realization and diagnostics, with no
# evaluation at all (the fake fails every `nix eval` of a derivation installable).
fleet_plan_realization "$drv_plan" target-a "target a" "$drv_a^out"
fleet_plan_realization "$drv_plan" target-b "target b" "$drv_b^out"
evals_before=$(grep -c '^eval|' "$log" || true)
fleet_realize_plan "$drv_plan" "$test_root/drv-results" "$test_root/drv-realized"
[ "$(fleet_realized_path "$test_root/drv-results" target-a)" = "$target_a" ]
[ "$(fleet_realized_path "$test_root/drv-results" target-b)" = "$target_b" ]
FAKE_BUILD_FAIL=1
export FAKE_BUILD_FAIL
if fleet_realize_plan "$drv_plan" "$test_root/drv-failed-results" "$test_root/drv-failed" \
  2> "$failure_log"; then
  echo "fleet build phases test: partial fake derivation batch unexpectedly succeeded" >&2
  exit 1
fi
unset FAKE_BUILD_FAIL
grep -Fq "target a: BUILD FAILED for $drv_a^out" "$failure_log"
grep -Fq "target b: REALIZED $target_b" "$failure_log"
[ "$(grep -c '^eval|' "$log" || true)" = "$evals_before" ]
[ "$(cat "$test_root/drv-failed-results.failed")" = "target a" ]

# The fleet cache (Celler): the same union under the writer lease, the token named by file in a private
# client configuration (never an argument), then read back through the cache URL as a consumer reads it.
celler_bin="$test_root/bin"
celler_token="$test_root/celler.token"
mkdir "$celler_bin"
printf 'not-a-real-token\n' > "$celler_token"
cat > "$celler_bin/celler" <<'FAKE'
#!/bin/sh
printf 'celler|%s|' "$*" >> "$FAKE_CELLER_LOG"
cat "$XDG_CONFIG_HOME/celler/config.toml" | tr '\n' ';' >> "$FAKE_CELLER_LOG"
printf '\n' >> "$FAKE_CELLER_LOG"
[ "${FAKE_CELLER_FAIL:-0}" != 1 ]
FAKE
chmod +x "$celler_bin/celler"
FAKE_CELLER_LOG="$log"
export FAKE_CELLER_LOG
if fleet_celler_realized "$results" http://celler.test "$celler_token" "$celler_bin/celler" >/dev/null 2>&1; then
  echo "fleet build phases test: Celler push ran without writer ownership" >&2
  exit 1
fi
[ "$(grep -c '^celler|' "$log")" -eq 0 ]
acquire_fleet_cache_lock
if fleet_celler_realized "$results" http://celler.test relative.token "$celler_bin/celler" >/dev/null 2>&1; then
  echo "fleet build phases test: a relative Celler token path was accepted" >&2
  exit 1
fi
FAKE_CELLER_FAIL=1
export FAKE_CELLER_FAIL
if fleet_celler_realized "$results" http://celler.test "$celler_token" "$celler_bin/celler" >/dev/null 2>&1; then
  echo "fleet build phases test: a failed Celler push reported success" >&2
  exit 1
fi
unset FAKE_CELLER_FAIL
if fleet_celler_realized "$results" http://celler.test "$celler_token" "$celler_bin/absent" >/dev/null 2>&1; then
  echo "fleet build phases test: a missing celler client was accepted" >&2
  exit 1
fi
verifies_before=$(grep -c '^verify|' "$log" || true)
fleet_celler_realized "$results" http://celler.test "$celler_token" "$celler_bin/celler"
release_fleet_cache_lock
trap cleanup EXIT HUP INT TERM
grep -Fq "celler|push -j 3 --ignore-upstream-cache-filter cache:fleet $target_a $target_b|[servers.cache];endpoint = \"http://celler.test\";token-file = \"$celler_token\";" "$log"
if grep '^celler|' "$log" | grep -Fq 'not-a-real-token'; then
  echo "fleet build phases test: the Celler token reached a command line or the client configuration" >&2
  exit 1
fi
[ "$(grep -c '^verify|' "$log")" -eq "$((verifies_before + 1))" ]
grep -Fq "verify|--store http://celler.test/fleet -r $target_a $target_b" "$log"
[ -z "$(find "${TMPDIR:-/tmp}" -maxdepth 1 -name 'celler-config.*' -newer "$celler_token" 2>/dev/null)" ]

# The second cache is REQUESTED, never pushed or awaited by the publication: the NixOS targets of the named
# hosts (and the `remote` group targets of the named hosts) go into $spool/request atomically, under the lease, with no network at all
# (no celler, no path-info); a request that cannot be written is a note (return 0); nothing named, nothing written.
mirror_results="$test_root/mirror-results"
printf 'nixos-node-b|node-b/nixos|%s\nnixos-node-a-flake|node-a-flake/nixos|%s\nremote-node-r|node-r/remote|%s\n' \
  "$target_a" "$target_b" "$shared" > "$mirror_results"
mirror_rev=0123456789abcdef0123456789abcdef01234567
if fleet_celler_mirror_request "$mirror_results" "$req_spool" "$mirror_rev" node-b >/dev/null 2>&1; then
  echo "fleet build phases test: the mirror request was written without writer ownership" >&2
  exit 1
fi
[ ! -e "$req_spool/request" ]
acquire_fleet_cache_lock
rc=0
fleet_celler_mirror_request "$mirror_results" relative-spool "$mirror_rev" node-b >/dev/null 2>&1 || rc=$?
[ "$rc" -eq 2 ] || { echo "fleet build phases test: a relative mirror spool was accepted" >&2; exit 1; }
rc=0
fleet_celler_mirror_request "$mirror_results" "$req_spool" 'not a revision' node-b >/dev/null 2>&1 || rc=$?
[ "$rc" -eq 2 ] || { echo "fleet build phases test: a bad revision was accepted" >&2; exit 1; }
cellers_before=$(grep -c '^celler|' "$log")
verifies_before=$(grep -c '^verify|' "$log")
fleet_celler_mirror_request "$mirror_results" "$req_spool" "$mirror_rev" node-c >/dev/null
[ ! -e "$req_spool/request" ] || { echo "fleet build phases test: a request was written for a host with no target" >&2; exit 1; }
out=$(fleet_celler_mirror_request "$mirror_results" "$req_spool" "$mirror_rev" node-b node-c)
case "$out" in *"NIXDEPLOY_MIRROR_QUEUED targets=1 revision=$mirror_rev"*) ;; *) echo "fleet build phases test: no QUEUED line: $out" >&2; exit 1 ;; esac
[ "$(grep -c . "$req_spool/request")" -eq 2 ]
[ "$(sed -n 1p "$req_spool/request")" = "revision $mirror_rev" ]
[ "$(sed -n 2p "$req_spool/request")" = "$target_a" ]
# no network step, whatever happened: the publication never talks to the second cache (the client and the read-back are the job's)
[ "$(grep -c '^celler|' "$log")" -eq "$cellers_before" ]
[ "$(grep -c '^verify|' "$log")" -eq "$verifies_before" ]
# a host of the group named in the list: its `remote-<host>` realization is requested too, the unnamed host's still is not; the latest request replaces the earlier one
fleet_celler_mirror_request "$mirror_results" "$req_spool" "$mirror_rev" node-b node-r >/dev/null
[ "$(grep -c . "$req_spool/request")" -eq 3 ]
grep -Fxq "$target_a" "$req_spool/request"
grep -Fxq "$shared" "$req_spool/request"
if grep -Fq "$target_b" "$req_spool/request"; then
  echo "fleet build phases test: the mirror request names the unnamed host's target" >&2
  exit 1
fi
[ -z "$(find "$req_spool" -name '.request.*' 2>/dev/null)" ] || { echo "fleet build phases test: a temporary request file was left behind" >&2; exit 1; }
# a spool that cannot be created is a note, not a failure of the publication
blocked="$test_root/blocked-spool"
: > "$blocked"
fleet_celler_mirror_request "$mirror_results" "$blocked/spool" "$mirror_rev" node-b 2>"$test_root/mirror-note" >/dev/null
grep -Fq 'NIXDEPLOY_MIRROR_FAILED the mirror request could not be written' "$test_root/mirror-note"
rm -f "$blocked" "$test_root/mirror-note"
release_fleet_cache_lock
trap cleanup EXIT HUP INT TERM
rm -f "$celler_bin/celler" "$celler_token" "$mirror_results"
rmdir "$celler_bin"

echo "fleet build phase boundary: passed"
