#!/usr/bin/env bash
# Write Prometheus textfile metrics (nixdeploy.prom) for a nixdeploy receiver plane.
#
# Usage:
#   MANIFEST_URL=<url> nixdeploy-metrics.sh HOST ROOT PLANE STATEFILE OUTPUT
#
# Environment:
#   MANIFEST_URL  Required. URL of the published manifest JSON (e.g. stable.json or file://...).
#
# Positional arguments:
#   HOST          Host label value (e.g. hostname).
#   ROOT          Root filesystem path containing var/lib/nixdeploy and etc/systemd/system.
#   PLANE         Deployment plane name (e.g. nixos, system-manager).
#   STATEFILE     Path to JSON state file persisted across runs to cache manifest fetches.
#   OUTPUT        Destination path for the Prometheus textfile output (atomically replaced).
#
# Required tools on PATH:
#   coreutils (date, base64, mv), curl, jq
set -euo pipefail

: "${MANIFEST_URL:?MANIFEST_URL is not set}"
[ $# -eq 5 ] || { echo "usage: nixdeploy-metrics.sh HOST ROOT PLANE STATEFILE OUTPUT" >&2; exit 2; }

host=$1 root=${2%/} plane=$3 statefile=$4 out=$5
converged=$root/var/lib/nixdeploy/converged-$plane.json
now=$(date +%s)
[ -s "$converged" ] || { echo "nixdeploy-metrics: $converged does not exist yet"; exit 0; }
cid=$(jq -r '.deploymentSetId // ""' "$converged")
rec=$(jq -r '.recordedAt // 0' "$converged")
prev_id=""; since=$now; cpub=0; pub_id=""; pub_at=0; fetched=0
if [ -s "$statefile" ]; then
  prev_id=$(jq -r '.id // ""' "$statefile")
  since=$(jq -r '.since // 0' "$statefile")
  cpub=$(jq -r '.convergedPublished // 0' "$statefile")
  pub_id=$(jq -r '.latestId // ""' "$statefile")
  pub_at=$(jq -r '.latestPublished // 0' "$statefile")
  fetched=$(jq -r '.fetched // 0' "$statefile")
fi
if [ "$cid" != "$prev_id" ]; then since=$now; cpub=0; fi
if [ "$cid" != "$prev_id" ] || [ $((now - fetched)) -ge 600 ]; then
  if payload=$(curl -fsS --max-time 20 -A nixdeploy-metrics "$MANIFEST_URL" | jq -r .payload | base64 -d); then
    pub_id=$(jq -r '.deploymentSetId // ""' <<<"$payload")
    pub_at=$(date -d "$(jq -r '.publishedAt' <<<"$payload")" +%s 2>/dev/null || echo 0)
    fetched=$now
  fi
fi
current=0
if [ -n "$cid" ] && [ "$cid" = "$pub_id" ]; then
  current=1
  [ "$cpub" = 0 ] && cpub=$pub_at
fi
rejected=0
[ -e "$root/var/lib/nixdeploy/rejected-target-$plane.json" ] && rejected=1
# The receiver binary version this rootfs runs: named by the receiver unit's ExecStart (.../nixdeploy-<version>/bin/nixdeploy receive ...). The converged record carries no binary version (its `version` is the record schema), so the unit file in this rootfs is the only source the writer has. Only the plane's own unit is read (nixos and system-manager both render /etc/systemd/system/nixdeploy-receiver.service; the home-manager plane renders a user unit under a home this writer is never pointed at, and those planes carry no writer). No readable unit, or an ExecStart without a versioned store path: no series, and the version rule stays silent for this plane (ReceiverUnverified covers a host that stops reporting altogether).
receiverVersion=""
unitFile=$root/etc/systemd/system/nixdeploy-receiver.service
if [ -r "$unitFile" ]; then
  while IFS= read -r line; do
    case "$line" in
      ExecStart=*"nixdeploy-"*"/bin/nixdeploy "*|ExecStart=*"nixdeploy-"*"/bin/nixdeploy")
        rest=${line#*nixdeploy-}
        receiverVersion=${rest%%/*}
        break
        ;;
    esac
  done < "$unitFile"
fi
case "$receiverVersion" in
  *[!0-9A-Za-z._-]*|"") receiverVersion="" ;;
esac
# The contract verdict this rootfs last recorded (contract-<plane>.json, written by every run that judged one; absent while no contract runs on this plane): the count of its notes. The series is emitted only while the file exists, so its absence means "no contract", never "no notes".
contractNotes=""
contractFile=$root/var/lib/nixdeploy/contract-$plane.json
if [ -s "$contractFile" ]; then
  contractNotes=$(jq -r '.notes | if type == "array" then length else 0 end' "$contractFile" 2>/dev/null || true)
fi
jq -n --arg id "$cid" --argjson since "$since" --argjson cp "$cpub" --arg lid "$pub_id" --argjson lp "$pub_at" --argjson f "$fetched" \
  '{id: $id, since: $since, convergedPublished: $cp, latestId: $lid, latestPublished: $lp, fetched: $f}' > "$statefile.new"
mv "$statefile.new" "$statefile"
l="host=\"$host\",plane=\"$plane\""
{
  echo "# HELP nixdeploy_converged_timestamp_seconds When this host first recorded the deployment set it runs now."
  echo "# TYPE nixdeploy_converged_timestamp_seconds gauge"
  echo "nixdeploy_converged_timestamp_seconds{$l} $since"
  echo "# HELP nixdeploy_converged_published_timestamp_seconds publishedAt of the set this host runs (0 = not seen as the newest)."
  echo "# TYPE nixdeploy_converged_published_timestamp_seconds gauge"
  echo "nixdeploy_converged_published_timestamp_seconds{$l} $cpub"
  echo "# HELP nixdeploy_converged_current 1 when this host runs the newest publication."
  echo "# TYPE nixdeploy_converged_current gauge"
  echo "nixdeploy_converged_current{$l} $current"
  echo "# HELP nixdeploy_rejected_target 1 while the receiver holds a rejected target."
  echo "# TYPE nixdeploy_rejected_target gauge"
  echo "nixdeploy_rejected_target{$l} $rejected"
  echo "# HELP nixdeploy_receiver_recorded_timestamp_seconds The receiver's last recordedAt."
  echo "# TYPE nixdeploy_receiver_recorded_timestamp_seconds gauge"
  echo "nixdeploy_receiver_recorded_timestamp_seconds{$l} $rec"
  echo "# HELP nixdeploy_latest_published_timestamp_seconds publishedAt of the newest stable.json this host fetched."
  echo "# TYPE nixdeploy_latest_published_timestamp_seconds gauge"
  echo "nixdeploy_latest_published_timestamp_seconds{host=\"$host\"} $pub_at"
  if [ -n "$receiverVersion" ]; then
    echo "# HELP nixdeploy_receiver_version_info The receiver binary version this host runs (from its receiver unit's ExecStart): 1 per version, so a version other than the pinned one is an old receiver."
    echo "# TYPE nixdeploy_receiver_version_info gauge"
    echo "nixdeploy_receiver_version_info{$l,version=\"$receiverVersion\"} 1"
  fi
  if [ -n "$contractNotes" ]; then
    echo "# HELP nixdeploy_contract_notes Things this run's contract reported without failing the run (the notes of contract-<plane>.json; the series exists only while a contract runs on this plane)."
    echo "# TYPE nixdeploy_contract_notes gauge"
    echo "nixdeploy_contract_notes{$l} $contractNotes"
  fi
} > "$out.new"
mv "$out.new" "$out"
