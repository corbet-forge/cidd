#!/usr/bin/env bash
# Hermetic behavioural test for cdpl/contrib/deadman/deadman.sh.
# The script is exercised through a wrapper that sources it, exactly as the
# nixdeploy deadman module does, with stub id/systemctl/systemd-run/bootctl/
# nix-env/logger binaries on PATH and fake generations under a temp dir.
set -euo pipefail
script_dir=$(cd "$(dirname "$0")" && pwd)
src="$script_dir/deadman.sh"
work=$(mktemp -d)
trap 'find "$work" -delete' EXIT
export DM_WORK="$work"
mkdir -p "$work/bin-stub" "$work/sysd" "$work/profiles" "$work/gens/good/bin" "$work/gens/bad/bin" "$work/receiver"
good="$work/gens/good" bad="$work/gens/bad"
state="$work/state"
export DEADMAN_STATE="$state"
export DEADMAN_REJECTED_FILE="$work/receiver/rejected-target-nixos.json"
export DEADMAN_PLANE="nixos"
export DEADMAN_PAUSE="nixdeploy-receiver.timer"
export DEADMAN_SYSTEMD_RUN_DIR="$work/run-systemd-system"
export DEADMAN_CURRENT_SYSTEM="$work/current-system"
export DEADMAN_PROFILES_DIR="$work/profiles"
export FAKE_UID=0
fail() { echo "deadman test: $*" >&2; exit 1; }
rc=0 out='' err=''
run_dm() { rc=0; "$wrapper" "$@" > "$work/out" 2> "$work/err" || rc=$?; out=$(cat "$work/out"); err=$(cat "$work/err"); }
expect_rc() { [ "$rc" = "$1" ] || fail "expected exit $1, got $rc for: $* -- out: $out err: $err"; }

# --- fake generations and profile links -----------------------------------
for g in good bad; do
  cat > "$work/gens/$g/bin/switch-to-configuration" <<'EOF'
#!/usr/bin/env bash
gen=$(basename "$(dirname "$(dirname "$0")")")
printf '%s %s\n' "$gen" "${1:-}" >> "$DM_WORK/switch.log"
exit 0
EOF
  chmod +x "$work/gens/$g/bin/switch-to-configuration"
done
ln -s "$good" "$work/profiles/system-1-link"
ln -s "$bad" "$work/profiles/system-2-link"
ln -s system-1-link "$work/profiles/system"
ln -s "$good" "$work/current-system"

# --- stub binaries ---------------------------------------------------------
cat > "$work/bin-stub/id" <<'EOF'
#!/usr/bin/env bash
if [ "${1:-}" = "-u" ]; then echo "${FAKE_UID:-0}"; else echo stub-id; fi
EOF
cat > "$work/bin-stub/logger" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
cat > "$work/bin-stub/systemctl" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$DM_WORK/systemctl.log"
case "${1:-}" in
  is-active)
    name="${3:-}"
    case "$name" in
      deadman-fire.timer|deadman-fire.service) [ -f "$DM_WORK/sysd/deadman-fire.active" ] ;;
      nixdeploy-receiver.timer) [ -f "$DM_WORK/sysd/receiver-timer.active" ] ;;
      *) exit 1 ;;
    esac ;;
  show)
    if [ -f "$DM_WORK/sysd/receiver-svc.state" ]; then cat "$DM_WORK/sysd/receiver-svc.state"; else echo inactive; fi ;;
  stop)
    for a in "$@"; do
      case "$a" in
        nixdeploy-receiver.timer) rm -f "$DM_WORK/sysd/receiver-timer.active" ;;
        deadman-fire.timer|deadman-fire.service) rm -f "$DM_WORK/sysd/deadman-fire.active" ;;
      esac
    done ;;
  start)
    for a in "$@"; do
      case "$a" in
        nixdeploy-receiver.timer) touch "$DM_WORK/sysd/receiver-timer.active" ;;
      esac
    done ;;
  daemon-reload) ;;
  *) ;;
esac
EOF
cat > "$work/bin-stub/systemd-run" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$DM_WORK/systemd-run.log"
touch "$DM_WORK/sysd/deadman-fire.active"
EOF
cat > "$work/bin-stub/bootctl" <<'EOF'
#!/usr/bin/env bash
cat "$DM_WORK/bootctl.json"
EOF
cat > "$work/bin-stub/nix-env" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$DM_WORK/nix-env.log"
prof_system="${2:-}"; prof_dir=$(dirname "$prof_system")
case "${3:-}" in
  --switch-generation) ln -sfn "system-$4-link" "$prof_system" ;;
  --set)
    n=0
    for l in "$prof_dir"/system-*-link; do [ -e "$l" ] || continue; x="${l##*/system-}"; x="${x%-link}"; [ "$x" -gt "$n" ] 2>/dev/null && n=$x; done
    n=$((n + 1)); ln -s "$4" "$prof_dir/system-$n-link"; ln -sfn "system-$n-link" "$prof_system" ;;
  --delete-generations) rm -f "$prof_dir/system-$4-link" ;;
esac
EOF
chmod +x "$work/bin-stub/id" "$work/bin-stub/logger" "$work/bin-stub/systemctl" "$work/bin-stub/systemd-run" "$work/bin-stub/bootctl" "$work/bin-stub/nix-env"
export PATH="$work/bin-stub:$PATH"
: > "$work/systemctl.log"; : > "$work/systemd-run.log"; : > "$work/switch.log"; : > "$work/nix-env.log"

# --- wrapper: source deadman.sh, preserving $0 like the nixdeploy module --
wrapper="$work/wrapper/deadman"
mkdir -p "$work/wrapper"
cat > "$wrapper" <<'EOF'
#!/usr/bin/env bash
source "$DEADMAN_SRC" "$@"
EOF
chmod +x "$wrapper"
export DEADMAN_SRC="$src"
set_bootctl() { printf '[{"isDefault":true,"options":"init=%s/init quiet"}]' "$1" > "$work/bootctl.json"; }
set_bootctl "$good"
timer_active() { [ -f "$work/sysd/receiver-timer.active" ]; }

# 1. help works even for a non-root user
FAKE_UID=1000; run_dm help; expect_rc 0; printf '%s' "$out$err" | grep -q "usage: deadman arm" || fail "help output missing usage: $out $err"
run_dm --help; expect_rc 0
# 2. non-root refusal for other commands
run_dm status; expect_rc 2; printf '%s' "$err" | grep -q "must run as root" || fail "non-root status must say must run as root: $err"
FAKE_UID=0
# 3. initial status: not armed
run_dm status; expect_rc 3; printf '%s' "$out" | grep -q "armed: no" || fail "initial status must say armed: no: $out"

# 4. arm validation, refusal while the receiver runs, then a successful arm
for m in 0 241 abc; do run_dm arm "$m"; expect_rc 2; done
touch "$work/sysd/receiver-timer.active"; echo active > "$work/sysd/receiver-svc.state"
: > "$work/systemctl.log"
run_dm arm 5 "busy test" --run "touch $work/reverted"; expect_rc 2
printf '%s' "$err" | grep -q "refusing to arm" || fail "arm while receiver runs must refuse: $err"
timer_active || fail "a refused arm must restore the timer it stopped"
[ ! -e "$state/generation" ] || fail "a refused arm must not leave a generation file"
run_dm status; expect_rc 3
echo inactive > "$work/sysd/receiver-svc.state"
touch "$work/sysd/receiver-timer.active"
: > "$work/systemd-run.log"
run_dm arm 5 "test reason" --run "touch $work/reverted"; expect_rc 0
[ "$(cat "$state/generation")" = "$good" ] || fail "generation must name the current system: $(cat "$state/generation")"
[ "$(cat "$state/reason")" = "test reason" ] || fail "reason file wrong: $(cat "$state/reason")"
dl=$(cat "$state/deadline"); [ "$dl" -gt "$(date +%s)" ] || fail "deadline must be in the future: $dl"
[ "$(stat -c %a "$state/revert.sh")" = 700 ] || fail "revert.sh must be mode 700: $(stat -c %a "$state/revert.sh")"
grep -q "touch $work/reverted" "$state/revert.sh" || fail "revert.sh must carry the --run command: $(cat "$state/revert.sh")"
[ "$(cat "$state/paused-timers")" = "nixdeploy-receiver.timer" ] || fail "paused-timers wrong: $(cat "$state/paused-timers")"
dropin="$work/run-systemd-system/nixdeploy-receiver.timer.d/10-deadman-hold.conf"
[ -f "$dropin" ] || fail "hold drop-in missing: $(find "$work/run-systemd-system" -type f 2>/dev/null)"
grep -qF "ConditionPathExists=!$state/paused-timers" "$dropin" || fail "drop-in condition wrong: $(cat "$dropin")"
timer_active && fail "arm must stop the paused timer"
grep -qF "$wrapper fire" "$work/systemd-run.log" || fail "systemd-run must invoke the wrapper with fire: $(cat "$work/systemd-run.log")"
grep -qF "deadman.sh" "$work/systemd-run.log" && fail "systemd-run must invoke the wrapper, not deadman.sh: $(cat "$work/systemd-run.log")"
run_dm status; expect_rc 0; printf '%s' "$out" | grep -q "armed: yes" || fail "status after arm must say armed: yes: $out"

# 5. disarm needs --two-paths-verified, then cleans up and restarts the timer
run_dm disarm; expect_rc 2
run_dm disarm --two-paths-verified; expect_rc 0
for f in generation reason deadline revert.sh; do [ ! -e "$state/$f" ] || fail "disarm must remove $f"; done
[ ! -e "$dropin" ] || fail "disarm must remove the timer drop-in"
timer_active || fail "disarm must restart the paused timer"
run_dm status; expect_rc 3

# 6. fire after the running system and profile moved to a bad generation
run_dm arm 5 "fire test" --run "touch $work/reverted"; expect_rc 0
ln -sfn "$bad" "$work/current-system"
ln -sfn system-2-link "$work/profiles/system"
set_bootctl "$good"
: > "$work/switch.log"; : > "$work/nix-env.log"
run_dm fire; expect_rc 0
[ -f "$state/held" ] || fail "fire must write held"
for f in generation reason deadline; do [ ! -e "$state/$f" ] || fail "fire must remove $f"; done
[ "$(stat -c %a "$DEADMAN_REJECTED_FILE")" = 600 ] || fail "rejected pin must be mode 600: $(stat -c %a "$DEADMAN_REJECTED_FILE" 2>/dev/null)"
[ "$(jq -r .version "$DEADMAN_REJECTED_FILE")" = 1 ] || fail "pin version must be 1: $(cat "$DEADMAN_REJECTED_FILE")"
[ "$(jq -r .plane "$DEADMAN_REJECTED_FILE")" = nixos ] || fail "pin plane must be nixos: $(cat "$DEADMAN_REJECTED_FILE")"
[ "$(jq -r .target "$DEADMAN_REJECTED_FILE")" = "$bad" ] || fail "pin target must be the bad generation: $(cat "$DEADMAN_REJECTED_FILE")"
[ "$(jq -r .rejectedAt "$DEADMAN_REJECTED_FILE")" -gt 0 ] || fail "pin rejectedAt must be positive"
[ "$(readlink -f "$work/profiles/system")" = "$good" ] || fail "fire must switch the profile back to the armed generation"
[ ! -e "$work/profiles/system-2-link" ] || fail "fire must delete the rejected generation link"
grep -q "^good boot$" "$work/switch.log" || fail "fire must run switch-to-configuration boot for the good generation: $(cat "$work/switch.log")"
grep -q "^good test$" "$work/switch.log" || fail "fire must run switch-to-configuration test: $(cat "$work/switch.log")"
[ -f "$work/reverted" ] || fail "fire must run the extra --run revert command"
[ -f "$state/last-fired" ] || fail "fire must write last-fired"
case "$(cat "$state/boot-default")" in "ok "*) ;; *) fail "boot-default must start with 'ok ': $(cat "$state/boot-default")";; esac
run_dm status; expect_rc 4; printf '%s' "$out" | grep -q "held: yes" || fail "status after fire must say held: yes: $out"

# 8. while held: arm and disarm refuse, release needs a reason
run_dm arm 5; expect_rc 2
run_dm disarm --two-paths-verified; expect_rc 2
run_dm release; expect_rc 2

# 9. release clears the hold, restarts timers, leaves the pin untouched
pin_before=$(cat "$DEADMAN_REJECTED_FILE")
run_dm release --reason fixed; expect_rc 0
[ ! -e "$state/held" ] || fail "release must clear held"
grep -q "fixed" "$state/last-released" || fail "last-released must record the reason: $(cat "$state/last-released")"
timer_active || fail "release must restart the paused timer"
[ "$(cat "$DEADMAN_REJECTED_FILE")" = "$pin_before" ] || fail "release must leave the rejected pin intact"
run_dm status; expect_rc 3

# 7. fire with a broken bootctl default: exit 1, recorded, test-switch still runs
ln -sfn "$good" "$work/current-system"
run_dm arm 5 "broken bootctl test"; expect_rc 0
ln -sfn "$bad" "$work/current-system"
ln -s "$bad" "$work/profiles/system-2-link"; ln -sfn system-2-link "$work/profiles/system"
set_bootctl "$bad"
: > "$work/switch.log"
run_dm fire; expect_rc 1
grep -q "BOOT DEFAULT NOT VERIFIED" "$state/boot-default" || fail "broken bootctl fire must record BOOT DEFAULT NOT VERIFIED: $(cat "$state/boot-default")"
grep -q "^good test$" "$work/switch.log" || fail "broken bootctl fire must still run switch-to-configuration test: $(cat "$work/switch.log")"
run_dm status; expect_rc 4

# 10. release --rearm turns the hold into an armed countdown without resuming timers
ln -sfn "$good" "$work/current-system"
echo inactive > "$work/sysd/receiver-svc.state"
: > "$work/systemctl.log"; : > "$work/systemd-run.log"
run_dm release --reason reapply --rearm 5 watched; expect_rc 0
run_dm status; expect_rc 0; printf '%s' "$out" | grep -q "armed: yes" || fail "rearm must leave status armed: $out"
printf '%s' "$out" | grep -q "reason: watched" || fail "rearm reason must be watched: $out"
timer_active && fail "release --rearm must not restart the paused timer"
grep -q "start nixdeploy-receiver.timer" "$work/systemctl.log" && fail "release --rearm must not start the paused timer: $(cat "$work/systemctl.log")"
grep -qF "$wrapper fire" "$work/systemd-run.log" || fail "release --rearm must schedule deadman-fire: $(cat "$work/systemd-run.log")"
grep -q "re-armed 5m" "$state/last-released" || fail "last-released must note the re-arm: $(cat "$state/last-released")"

# 11. resume after boot reschedules with remaining seconds; no-op when active; HELD when held
rm -f "$work/sysd/deadman-fire.active"
: > "$work/systemd-run.log"
run_dm resume; expect_rc 0
grep -qF "$wrapper fire" "$work/systemd-run.log" || fail "resume must reschedule deadman-fire when inactive: $(cat "$work/systemd-run.log")"
printf '%s' "$err" | grep -q "RESUMED after boot" || fail "resume must log RESUMED: $err"
: > "$work/systemd-run.log"
run_dm resume; expect_rc 0
[ ! -s "$work/systemd-run.log" ] || fail "resume must be a no-op when deadman-fire.timer is active: $(cat "$work/systemd-run.log")"
run_dm disarm --two-paths-verified; expect_rc 0
set_bootctl "$good"
run_dm arm 5 "resume held test"; expect_rc 0
run_dm fire; expect_rc 0
run_dm status; expect_rc 4
run_dm resume; expect_rc 0
printf '%s' "$err" | grep -q "HELD" || fail "resume while held must log HELD: $err"
rm -f "$work/reverted"
run_dm release --reason done; expect_rc 0

echo "deadman: all checks passed"
