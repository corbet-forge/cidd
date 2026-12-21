# deadman: automatic rollback of hand-driven network changes unless disarmed.
# State lives in $DEADMAN_STATE (root only). The countdown is a transient systemd timer, so it
# outlives the SSH session that armed it; deadman-resume.service re-creates it after a reboot.
state="$DEADMAN_STATE"
DEADMAN_BIN="$(readlink -f "$0")"
unit=deadman-fire

usage() {
  cat <<'EOF'
usage: deadman arm <minutes 1-240> [reason] [--run <command>]...
       deadman disarm --two-paths-verified
       deadman release --reason <text> [--rearm <minutes 1-240> [reason] [--run <command>]...]
       deadman status
       deadman fire

arm      Pause the timers of the pause list (the nixdeploy receiver timer), start a countdown. On expiry
         the system switches back to the generation that is current now. `--run <command>` adds an
         extra revert command: it runs ONLY when the countdown fires (or on `deadman fire`), after
         the generation switch, never on disarm. Arming needs no --run; it pauses the receiver itself.
disarm   Cancel the countdown after verifying the host from two independent paths, and restart the
         paused timers.
fire     Roll back now (the same as expiry). Sets the system profile to the rollback target, deletes the
         profile generations of the rejected target (a `default nixos-*` loader boots the newest), installs
         the boot loader for it (switch-to-configuration boot) and checks with bootctl that the boot
         default is that generation, so a reboot cannot land on the rejected one. The rejected target
         is recorded as the receiver's rejected-target pin: releasing the hold does not re-apply it.
release  After a fire the paused timers stay HELD: the receiver would otherwise re-apply the
         published target at its next tick and undo the rollback. Release them only once the
         published target no longer carries the change that was rolled back. The reason is logged.
         The receiver's rejected-target pin stays; clearing it is a separate operator step.
         With --rearm the held timers are NOT resumed: the hold becomes an armed countdown in one step
         (rollback target: the current generation), so the re-apply that follows (start the receiver by
         hand) is watched; `deadman disarm --two-paths-verified` resumes the timers afterwards.
status   Exit 0 armed, 3 not armed, 4 not armed but held after a fire.
EOF
}

log() { echo "deadman: $*" >&2; logger -t deadman -p daemon.notice -- "$*" || true; }
die() { echo "deadman: $*" >&2; exit 2; }
armed() { [[ -f "$state/generation" ]]; }
held() { [[ -f "$state/held" ]]; }
case "${1:-}" in help|--help|-h) usage; exit 0 ;; esac
[[ "$(id -u)" == 0 ]] || die "must run as root"
mkdir -p "$state"; chmod 0700 "$state"

# A stopped timer is not enough: switch-to-configuration starts every timer of the new generation that is not
# active. A runtime drop-in with a failing condition keeps a paused timer paused across an activation (the
# start job is skipped, not failed); the condition fails while $state/paused-timers exists.
systemd_run_dir="${DEADMAN_SYSTEMD_RUN_DIR:-/run/systemd/system}"
current_system="${DEADMAN_CURRENT_SYSTEM:-/run/current-system}"
hold_dir() { echo "${systemd_run_dir}/$1.d"; }
hold_timer() {
  mkdir -p "$(hold_dir "$1")"
  printf '[Unit]\nConditionPathExists=!%s/paused-timers\n' "$state" > "$(hold_dir "$1")/10-deadman-hold.conf"
}
release_timer() { rm -f "$(hold_dir "$1")/10-deadman-hold.conf"; rmdir "$(hold_dir "$1")" 2>/dev/null || true; }

resume_timers() {
  if [[ -f "$state/paused-timers" ]]; then
    mapfile -t paused < "$state/paused-timers"
    rm -f "$state/paused-timers"   # the hold conditions pass from here on
    for t in "${paused[@]}"; do release_timer "$t"; done
    systemctl daemon-reload
    for t in "${paused[@]}"; do
      if systemctl start "$t"; then log "restarted paused timer $t"; else log "could not restart $t"; fi
    done
  fi
}

# The receiver pins a rejected target in its own state file and refuses it on every later run until the pin
# is removed or a new target is published. A fire writes the same file (nixdeploy receive.rs
# RejectedTargetState: version, plane, target, rejectedAt) so a release does not re-apply the target.
record_rejected() { # store path of the rejected system
  [[ -n "${DEADMAN_REJECTED_FILE:-}" ]] || return 0
  local tmp="$DEADMAN_REJECTED_FILE.deadman.$$"
  mkdir -p "$(dirname "$DEADMAN_REJECTED_FILE")"
  if ! ( umask 077
         jq -n --arg t "$1" --arg p "$DEADMAN_PLANE" --argjson at "$(date +%s)" \
           '{version: 1, plane: $p, target: $t, rejectedAt: $at}' > "$tmp" ) \
     || ! mv "$tmp" "$DEADMAN_REJECTED_FILE"; then
    rm -f "$tmp"; log "could not record the rejected target $1"; return 1
  fi
  echo "$1" > "$state/rejected"
  log "recorded rejected target $1 in $DEADMAN_REJECTED_FILE"
}

# The boot loader's own listing must name the rollback target as its default entry. The entry ids carry no
# generation number any more, so the default entry is identified by what it boots: init=<system>/init in
# its kernel command line (systemd-boot entries and Lanzaboote UKIs alike).
verify_boot_default() { # system store path
  local entry
  entry="$(bootctl list --json=short 2>/dev/null \
    | jq -r '[.[] | select(.isDefault == true)][0] | [.options, .cmdline, .id] | map(strings) | join(" ")' 2>/dev/null)" || entry=""
  if [[ "$entry" == *"init=$1/init"* ]]; then
    log "boot default verified: boots $1"
    return 0
  fi
  log "BOOT DEFAULT NOT VERIFIED: wanted $1, the boot loader lists as default: '${entry:-none}'"
  return 1
}

schedule() { # seconds
  systemctl stop "$unit.timer" "$unit.service" 2>/dev/null || true
  systemd-run --quiet --collect --unit="$unit" --on-active="$1" --timer-property=AccuracySec=1s \
    --description="deadman rollback" "$DEADMAN_BIN" fire
}

cmd="${1:-status}"; shift || true
case "$cmd" in
  arm)
    # A publication-triggered receiver run (nixdeploy-poke.nix) holds this lock from its armed/held check
    # to the end of its run: arming waits for that run instead of racing its start.
    exec 9>"$state/receiver.lock"
    if ! flock -n 9; then
      log "waiting for a publication-triggered receiver run to finish (nixdeploy-poke)"
      flock -w 900 9 || die "a publication-triggered receiver run still holds $state/receiver.lock after 900 s"
    fi
    minutes="${1:-}"; shift || true
    if [[ ! "$minutes" =~ ^[0-9]+$ ]] || (( minutes < 1 || minutes > 240 )); then
      die "usage: deadman arm <minutes 1-240> [reason] [--run <command>]..."
    fi
    armed && die "already armed (deadman status); disarm first"
    held && die "held after a fire ($(cat "$state/held")); fix the published target, then: deadman release --reason <text>"
    reason=""; : > "$state/revert.sh.new"
    if [[ $# -gt 0 && "$1" != --run ]]; then reason="$1"; shift; fi
    while [[ $# -gt 0 ]]; do
      [[ "$1" == --run && $# -ge 2 ]] || die "unexpected argument: $1"
      printf '%s\n' "$2" >> "$state/revert.sh.new"; shift 2
    done
    gen="$(readlink -f "$current_system")"
    [[ -x "$gen/bin/switch-to-configuration" ]] || die "current system has no switch-to-configuration"
    # Pause the delivery receiver: a tick during the window could activate another target over a
    # hand-driven change. Stop the timer first, then refuse if a run is already in flight.
    : > "$state/paused-timers.new"
    for t in $DEADMAN_PAUSE; do
      if systemctl is-active --quiet "$t"; then
        hold_timer "$t"; systemctl daemon-reload
        systemctl stop "$t"; echo "$t" >> "$state/paused-timers.new"
      fi
    done
    for t in $DEADMAN_PAUSE; do
      svc="${t%.timer}.service"
      case "$(systemctl show -p ActiveState --value "$svc")" in
        active|activating|deactivating)
          while read -r p; do release_timer "$p"; done < "$state/paused-timers.new"
          systemctl daemon-reload
          while read -r p; do systemctl start "$p"; done < "$state/paused-timers.new"
          rm -f "$state/paused-timers.new"
          die "refusing to arm: $svc is running; wait for it to finish and retry" ;;
        *) ;;
      esac
    done
    mv "$state/paused-timers.new" "$state/paused-timers"
    mv "$state/revert.sh.new" "$state/revert.sh"; chmod 0700 "$state/revert.sh"
    printf '%s\n' "$reason" > "$state/reason"
    printf '%s\n' "$(( $(date +%s) + minutes * 60 ))" > "$state/deadline"
    printf '%s\n' "$gen" > "$state/generation"
    schedule "$(( minutes * 60 ))"
    log "paused timers: $(tr '\n' ' ' < "$state/paused-timers")"
    log "ARMED for ${minutes}m, rollback target $gen, reason: ${reason:-none}, extra revert commands (run only on fire): $(wc -l < "$state/revert.sh")"
    ;;
  disarm)
    [[ "${1:-}" == --two-paths-verified ]] || die "refusing: disarm only after verifying from two independent paths; pass --two-paths-verified"
    if ! armed; then
      held && die "not armed but HELD after a fire ($(cat "$state/held")): deadman release --reason <text>"
      log "disarm: not armed"; exit 0
    fi
    systemctl stop "$unit.timer" "$unit.service" 2>/dev/null || true
    rm -f "$state/generation" "$state/reason" "$state/deadline" "$state/revert.sh"
    resume_timers
    log "DISARMED (operator verified two paths)"
    ;;
  status)
    if armed; then
      now="$(date +%s)"; dl="$(cat "$state/deadline")"
      echo "armed: yes"
      echo "rollback target: $(cat "$state/generation")"
      echo "reason: $(cat "$state/reason")"
      echo "seconds remaining: $(( dl - now ))"
      echo "extra revert commands (run only on fire): $(wc -l < "$state/revert.sh")"
      echo "paused timers: $(tr '\n' ' ' < "$state/paused-timers" 2>/dev/null)"
      exit 0
    fi
    echo "armed: no"
    if held; then
      echo "held: yes (FIRED: $(cat "$state/held"))"
      echo "paused timers: $(tr '\n' ' ' < "$state/paused-timers" 2>/dev/null) (held until: deadman release --reason <text>)"
    fi
    [[ -f "$state/last-fired" ]] && echo "last fired: $(cat "$state/last-fired")"
    [[ -f "$state/boot-default" ]] && echo "boot default after the last fire: $(cat "$state/boot-default")"
    [[ -f "$state/rejected" ]] && echo "rejected target (receiver pin): $(cat "$state/rejected")"
    [[ -f "$state/last-released" ]] && echo "last released: $(cat "$state/last-released")"
    held && exit 4
    exit 3
    ;;
  release)
    [[ "${1:-}" == --reason && -n "${2:-}" ]] || die "usage: deadman release --reason <text> [--rearm <minutes> [reason] [--run <command>]...]"
    why="$2"; shift 2
    rearm=""
    if [[ $# -gt 0 ]]; then
      [[ "$1" == --rearm ]] || die "unexpected argument: $1"
      rearm="${2:-}"; shift 2 || shift $#
      if [[ ! "$rearm" =~ ^[0-9]+$ ]] || (( rearm < 1 || rearm > 240 )); then
        die "usage: deadman release --reason <text> --rearm <minutes 1-240> [reason] [--run <command>]..."
      fi
    fi
    armed && die "armed, not held: use deadman disarm --two-paths-verified"
    held || { log "release: nothing held"; exit 0; }
    if [[ -z "$rearm" ]]; then
      echo "$(date -Is) after [$(cat "$state/held")], reason: $why" > "$state/last-released"
      rm -f "$state/held"
      resume_timers
      log "RELEASED by operator: $why"
      [[ -f "$state/rejected" ]] && log "the receiver's rejected-target pin for $(cat "$state/rejected") stays until an operator clears it or a new target is published"
      exit 0
    fi
    # --rearm: the hold turns into an armed countdown without the timers ever resuming; they stay stopped
    # and their hold condition (paused-timers) stays in place.
    reason=""; : > "$state/revert.sh.new"
    if [[ $# -gt 0 && "$1" != --run ]]; then reason="$1"; shift; fi
    while [[ $# -gt 0 ]]; do
      [[ "$1" == --run && $# -ge 2 ]] || { rm -f "$state/revert.sh.new"; die "unexpected argument: $1"; }
      printf '%s\n' "$2" >> "$state/revert.sh.new"; shift 2
    done
    gen="$(readlink -f "$current_system")"
    [[ -x "$gen/bin/switch-to-configuration" ]] || { rm -f "$state/revert.sh.new"; die "current system has no switch-to-configuration"; }
    for t in $DEADMAN_PAUSE; do
      svc="${t%.timer}.service"
      case "$(systemctl show -p ActiveState --value "$svc")" in
        active|activating|deactivating) rm -f "$state/revert.sh.new"; die "refusing to re-arm: $svc is running; still held" ;;
      esac
    done
    [[ -f "$state/paused-timers" ]] || : > "$state/paused-timers"
    mv "$state/revert.sh.new" "$state/revert.sh"; chmod 0700 "$state/revert.sh"
    printf '%s\n' "$reason" > "$state/reason"
    printf '%s\n' "$(( $(date +%s) + rearm * 60 ))" > "$state/deadline"
    printf '%s\n' "$gen" > "$state/generation"
    schedule "$(( rearm * 60 ))"
    echo "$(date -Is) after [$(cat "$state/held")], reason: $why (re-armed ${rearm}m)" > "$state/last-released"
    rm -f "$state/held"
    log "RELEASED by operator and RE-ARMED for ${rearm}m without resuming the timers: $why; rollback target $gen, reason: ${reason:-none}"
    ;;
  fire)
    armed || { log "fire: not armed, nothing to do"; exit 0; }
    gen="$(cat "$state/generation")"; reason="$(cat "$state/reason" 2>/dev/null || true)"
    # Hold first: from here until `deadman release` the paused timers stay paused, also across a reboot
    # (the module's static hold condition reads $state/paused-timers; after a fire only release removes it).
    [[ -f "$state/paused-timers" ]] || : > "$state/paused-timers"
    echo "$(date -Is) rolled back to $gen, reason: ${reason:-none}" > "$state/held"
    # Consume the state BEFORE switching: the switch restarts units (deadman-resume among them) and
    # must never find an armed state again, or it would re-arm and kill this very run.
    mv "$state/revert.sh" "$state/firing.sh"
    rm -f "$state/generation" "$state/reason" "$state/deadline"
    log "TIMER EXPIRED: rolling back to $gen"
    prof="${DEADMAN_PROFILES_DIR:-/nix/var/nix/profiles}"
    # Record the rejected target first: the running system, or (when the receiver already restored the
    # runtime) the generation the system profile still points at. Never the rollback target itself.
    rejected="$(readlink -f "$current_system")"
    [[ "$rejected" != "$gen" ]] || rejected="$(readlink -f "$prof/system")"
    if [[ "$rejected" != "$gen" ]]; then record_rejected "$rejected" || true; else rm -f "$state/rejected"; fi
    # The system profile decides the boot default: point it at the rollback target (an existing
    # generation, else a new one), then install the boot loader for it.
    n=""
    for l in "$prof"/system-*-link; do
      if [[ "$(readlink -f "$l")" == "$gen" ]]; then
        n="${l##*/system-}"; n="${n%-link}"
      fi
    done
    if [[ -n "$n" ]]; then nix-env -p "$prof/system" --switch-generation "$n" || log "profile switch to generation $n failed"
    else nix-env -p "$prof/system" --set "$gen" || log "profile set failed"; fi
    cur="$(readlink "$prof/system" || true)"; n="${cur#system-}"; n="${n%-link}"
    # A loader.conf with `default nixos-*` (Lanzaboote hosts) boots the NEWEST entry whatever the profile
    # points to: drop the profile generations of the rejected target (only those) so no newer entry survives
    # the boot loader install below.
    if [[ "$rejected" != "$gen" && "$(readlink -f "$prof/system")" == "$gen" ]]; then
      for l in "$prof"/system-*-link; do
        [[ -e "$l" && "$(readlink -f "$l")" == "$rejected" ]] || continue
        g="${l##*/system-}"; g="${g%-link}"
        nix-env -p "$prof/system" --delete-generations "$g" || log "could not delete rejected generation $g"
      done
    fi
    boot=ok
    if [[ "$(readlink -f "$prof/system")" != "$gen" ]]; then boot="PROFILE NOT AT ROLLBACK TARGET"
    else
      brc=0; "$gen/bin/switch-to-configuration" boot || brc=$?
      log "switch-to-configuration boot exited $brc"
      if (( brc != 0 )); then boot="BOOT LOADER INSTALL FAILED (rc=$brc)"
      elif ! verify_boot_default "$gen"; then boot="BOOT DEFAULT NOT VERIFIED"; fi
    fi
    echo "$boot (profile generation $n)" > "$state/boot-default"
    # Then the runtime: the network is what matters, whatever the boot loader step did.
    rc=0; "$gen/bin/switch-to-configuration" test || rc=$?
    log "switch-to-configuration test exited $rc"
    if [[ -s "$state/firing.sh" ]]; then
      log "running extra revert commands"
      bash "$state/firing.sh" || log "extra revert commands exited $?"
    fi
    echo "$(date -Is) rollback to $gen rc=$rc" > "$state/last-fired"
    rm -f "$state/firing.sh"
    # No resume_timers here: the receiver would re-apply the published target at its next tick and undo
    # this rollback. The timers stay held until an operator runs `deadman release --reason <text>`.
    log "ROLLED BACK; paused timers HELD ($(tr '\n' ' ' < "$state/paused-timers")) until: deadman release --reason <text>"
    # A fire that could not make the rollback target the boot default must not look clean.
    if [[ "$boot" != ok ]]; then log "ATTENTION: $boot; a reboot may boot the rejected generation"; exit 1; fi
    ;;
  resume) # boot: re-create the countdown a reboot destroyed
    if held; then log "HELD after a fire ($(cat "$state/held")); timers stay paused until deadman release"; fi
    armed || exit 0
    # A switch restarts this unit too; only act when no countdown is running (i.e. after a boot).
    if systemctl is-active --quiet "$unit.timer" || systemctl is-active --quiet "$unit.service"; then exit 0; fi
    left=$(( $(cat "$state/deadline") - $(date +%s) ))
    (( left < 1 )) && left=1
    schedule "$left"
    log "RESUMED after boot, ${left}s remaining"
    ;;
  *) usage >&2; exit 2 ;;
esac
