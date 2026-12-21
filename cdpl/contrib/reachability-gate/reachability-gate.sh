# Reachability health gate. Configuration arrives as GATE_* environment variables set by the
# Nix wrapper (reachability-gate.nix). Every round runs all checks; the gate passes as soon as one
# round is clean, and fails when the bound (attempts x interval) is exhausted.

probe_tcp() { # host port [banner]
  # The single-quoted bash -c bodies are intentional: host and port arrive as positional arguments.
  # shellcheck disable=SC2016
  if [[ "${3:-}" == banner ]]; then
    timeout "$GATE_PROBE_TIMEOUT" bash -c 'exec 3<>"/dev/tcp/$0/$1"; read -r -t 2 line <&3; [[ "$line" == SSH-* ]]' "$1" "$2"
  else
    timeout "$GATE_PROBE_TIMEOUT" bash -c 'exec 3<>"/dev/tcp/$0/$1"' "$1" "$2"
  fi
}

have_addr() { # interface address
  ip -4 -o addr show dev "$1" 2>/dev/null | grep -qF " $2/"
}

round() {
  local failed=0 spec name hostport

  if have_addr "$GATE_LAN_IF" "$GATE_LAN_ADDR"; then :; else
    echo "FAIL lan-address: $GATE_LAN_IF lacks $GATE_LAN_ADDR"; failed=1
  fi
  if [[ -z "$(ip -4 route show default 2>/dev/null)" ]]; then
    echo "FAIL default-route: no IPv4 default route"; failed=1
  fi
  if ping -n -c 1 -W "$GATE_PROBE_TIMEOUT" -I "$GATE_LAN_IF" "$GATE_GATEWAY" >/dev/null 2>&1; then :; else
    echo "FAIL gateway: no ICMP answer from $GATE_GATEWAY via $GATE_LAN_IF"; failed=1
  fi
  for spec in $GATE_LAN_PEERS; do
    name="${spec%%=*}"; hostport="${spec#*=}"
    if probe_tcp "${hostport%:*}" "${hostport##*:}"; then :; else
      echo "FAIL lan-peer $name: TCP $hostport"; failed=1
    fi
  done
  if probe_tcp "$GATE_LAN_ADDR" "$GATE_SSH_PORT" banner; then :; else
    echo "FAIL sshd: no SSH banner on $GATE_LAN_ADDR:$GATE_SSH_PORT"; failed=1
  fi
  if [[ -n "$GATE_OVERLAY_IF" ]]; then
    # Fails when the hub lost its overlay address, or when peers are listed and none answers.
    if have_addr "$GATE_OVERLAY_IF" "$GATE_OVERLAY_ADDR"; then
      overlay_ok=0
      for spec in $GATE_OVERLAY_PEERS; do
        hostport="${spec#*=}"
        if probe_tcp "${hostport%:*}" "${hostport##*:}"; then overlay_ok=1; break; fi
      done
      if [[ "$overlay_ok" == 0 && -z "$GATE_OVERLAY_PEERS" ]]; then
        # No peers are configured (the mesh interface of a machine whose address has moved to the mesh):
        # the interface holding its address is the whole check.
        overlay_ok=1
      fi
      if [[ "$overlay_ok" == 0 ]]; then
        echo "FAIL overlay: none of [$GATE_OVERLAY_PEERS] answered"; failed=1
      fi
    else
      echo "FAIL overlay-address: $GATE_OVERLAY_IF lacks $GATE_OVERLAY_ADDR"; failed=1
    fi
  fi
  return "$failed"
}

attempt=1
while :; do
  if out="$(round)"; then
    if [[ -n "$out" ]]; then echo "$out" >&2; fi
    echo "reachability gate: ok (attempt $attempt/$GATE_ATTEMPTS)"
    exit 0
  fi
  echo "reachability gate: attempt $attempt/$GATE_ATTEMPTS failed" >&2
  echo "$out" >&2
  if (( attempt >= GATE_ATTEMPTS )); then
    echo "reachability gate: FAILED after $GATE_ATTEMPTS attempts; the receiver will roll back" >&2
    exit 1
  fi
  attempt=$((attempt + 1))
  sleep "$GATE_INTERVAL"
done
