#!/usr/bin/env bash
# Hermetic behavioural test for cdpl/contrib/reachability-gate/reachability-gate.sh.
# The gate is run via bash with stub ip and ping on PATH and ephemeral loopback
# TCP listeners (127.0.0.1) standing in for sshd, LAN peers and overlay peers.
set -euo pipefail
script_dir=$(cd "$(dirname "$0")" && pwd)
src="$script_dir/reachability-gate.sh"
work=$(mktemp -d)
trap 'kill $(cat "$work/pids" 2>/dev/null) 2>/dev/null || true; find "$work" -delete' EXIT
fail() { echo "reachability-gate test: $*" >&2; exit 1; }
rc=0 out='' err=''
# One listener script, banner chosen by argv; port chosen by the OS on loopback,
# reported back through a ready file so no port is hardcoded.
cat > "$work/listener.py" <<'EOF'
import socket, sys, threading
banner, ready = sys.argv[1], sys.argv[2]
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", 0)); s.listen(8)
with open(ready, "w") as f: f.write(str(s.getsockname()[1]))
def serve():
    while True:
        try: c, _ = s.accept()
        except OSError: return
        try:
            if banner == "ssh": c.sendall(b"SSH-2.0-OpenSSH_test\r\n")
            elif banner == "not-ssh": c.sendall(b"NOT-SSH\r\n")
        except OSError: pass
        c.close()
threading.Thread(target=serve, daemon=True).start()
threading.Event().wait()
EOF
: > "$work/pids"
start_listener() { # banner name
  python3 "$work/listener.py" "$1" "$work/port-$2" & echo $! >> "$work/pids"
  for _ in $(seq 1 50); do [ -s "$work/port-$2" ] && break; sleep 0.1; done
  [ -s "$work/port-$2" ] || fail "listener $2 did not start"
  eval "port_$2=$(cat "$work/port-$2")"
}
start_listener ssh gate
start_listener close peer
start_listener not-ssh badbanner
start_listener close overlay1
# overlay2 is never started unless a case needs a second answering peer.
SSH_PORT=$port_gate
PEER_PORT=$port_peer
BAD_PORT=$port_badbanner
OVL1_PORT=$port_overlay1
mkdir -p "$work/bin-stub"
cat > "$work/bin-stub/ip" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$DM_WORK/ip.log"
args=" $* "
case "$*" in
  *"addr show dev"*lan0*|"addr show dev"*"lan0"*) ;;
esac
if printf '%s' "$*" | grep -q "addr show"; then
  if printf '%s' "$*" | grep -q "lan0" && [ "${FAKE_IP_NO_LAN:-0}" != 1 ]; then
    echo "2: lan0    inet $GATE_LAN_ADDR/24 brd 127.255.255.255 scope global lan0"
  fi
  if printf '%s' "$*" | grep -q "mesh0" && [ "${FAKE_IP_NO_OVL:-0}" != 1 ]; then
    echo "3: mesh0    inet $GATE_OVERLAY_ADDR/32 scope global mesh0"
  fi
  exit 0
fi
if printf '%s' "$*" | grep -q "route show default"; then
  [ "${FAKE_IP_NO_ROUTE:-0}" = 1 ] || echo "default via 127.0.0.1 dev lan0"
  exit 0
fi
exit 0
EOF
cat > "$work/bin-stub/ping" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$DM_WORK/ping.log"
n=0; [ -f "$DM_WORK/ping.count" ] && n=$(cat "$DM_WORK/ping.count")
n=$((n + 1)); printf '%s' "$n" > "$DM_WORK/ping.count"
if [ "${FAKE_PING_FAIL:-0}" = 1 ]; then exit 1; fi
if [ -n "${FAKE_PING_FAIL_FIRST:-}" ] && [ "$n" -le "$FAKE_PING_FAIL_FIRST" ]; then exit 1; fi
exit 0
EOF
chmod +x "$work/bin-stub/ip" "$work/bin-stub/ping"
export DM_WORK="$work"
export PATH="$work/bin-stub:$PATH"
run_gate() {
  rc=0
  GATE_OVERLAY_IF=${GATE_OVERLAY_IF:-mesh0}
  rc=0
  timeout 60 env \
    GATE_LAN_IF=lan0 GATE_LAN_ADDR=127.0.0.1 GATE_LAN_PEERS="peer=127.0.0.1:$PEER_PORT" \
    GATE_GATEWAY=127.0.0.1 GATE_SSH_PORT=${SSH_PORT_OVERRIDE:-$SSH_PORT} \
    GATE_OVERLAY_IF="$GATE_OVERLAY_IF" GATE_OVERLAY_ADDR=127.0.0.1 \
    GATE_OVERLAY_PEERS="$GATE_OVERLAY_PEERS" \
    GATE_ATTEMPTS=${GATE_ATTEMPTS_OVERRIDE:-2} GATE_INTERVAL=${GATE_INTERVAL_OVERRIDE:-0} \
    GATE_PROBE_TIMEOUT=${GATE_PROBE_TIMEOUT_OVERRIDE:-2} \
    FAKE_IP_NO_LAN=${FAKE_IP_NO_LAN:-0} FAKE_IP_NO_OVL=${FAKE_IP_NO_OVL:-0} \
    FAKE_IP_NO_ROUTE=${FAKE_IP_NO_ROUTE:-0} FAKE_PING_FAIL=${FAKE_PING_FAIL:-0} \
    FAKE_PING_FAIL_FIRST=${FAKE_PING_FAIL_FIRST:-} DM_WORK="$work" \
    bash "$src" > "$work/out" 2> "$work/err" || rc=$?
  out=$(cat "$work/out"); err=$(cat "$work/err")
}
reset_flags() {
  FAKE_IP_NO_LAN=0; FAKE_IP_NO_OVL=0; FAKE_IP_NO_ROUTE=0; FAKE_PING_FAIL=0
  FAKE_PING_FAIL_FIRST=''; SSH_PORT_OVERRIDE=''; GATE_OVERLAY_IF=''; GATE_OVERLAY_PEERS="ovl=127.0.0.1:$OVL1_PORT"
  GATE_ATTEMPTS_OVERRIDE=2; GATE_INTERVAL_OVERRIDE=0; GATE_PROBE_TIMEOUT_OVERRIDE=2
  printf '0' > "$work/ping.count"
}
export DM_WORK="$work"
expect_ok() { [ "$rc" = 0 ] || fail "expected exit 0, got $rc: out: $out err: $err"; }
expect_fail() { [ "$rc" = 1 ] || fail "expected exit 1, got $rc: out: $out err: $err"; printf '%s' "$err" | grep -qF "$1" || fail "expected '$1' in stderr: out: $out err: $err"; }

reset_flags; run_gate; expect_ok
printf '%s' "$out" | grep -q "reachability gate: ok (attempt 1/" || fail "case 1 must pass on attempt 1: $out $err"
reset_flags; GATE_OVERLAY_PEERS=""; run_gate; expect_ok
reset_flags; GATE_OVERLAY_IF=""; run_gate; expect_ok
reset_flags; FAKE_IP_NO_LAN=1; run_gate; expect_fail "FAIL lan-address:"
reset_flags; FAKE_IP_NO_ROUTE=1; run_gate; expect_fail "FAIL default-route:"
reset_flags; FAKE_PING_FAIL=1; run_gate; expect_fail "FAIL gateway:"
reset_flags; GATE_LAN_PEERS_OVERRIDE=1; PEER_PORT=1; run_gate; expect_fail "FAIL lan-peer"
reset_flags; PEER_PORT=$port_peer; SSH_PORT_OVERRIDE=$BAD_PORT; run_gate; expect_fail "FAIL sshd:"
reset_flags; FAKE_IP_NO_OVL=1; run_gate; expect_fail "FAIL overlay-address:"
reset_flags; GATE_OVERLAY_PEERS="dead=127.0.0.1:1 ovl=127.0.0.1:$OVL1_PORT"; run_gate; expect_ok
reset_flags; GATE_OVERLAY_PEERS="a=127.0.0.1:1 b=127.0.0.1:1"; run_gate; expect_fail "FAIL overlay:"
reset_flags; FAKE_PING_FAIL_FIRST=1; run_gate; expect_ok
printf '%s' "$out" | grep -q "reachability gate: ok (attempt 2/2)" || fail "retry case must pass on attempt 2/2: $out $err"

echo "reachability-gate: all checks passed"
