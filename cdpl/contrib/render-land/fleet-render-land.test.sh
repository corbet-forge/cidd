#!/usr/bin/env bash
# Test of cdpl/contrib/render-land/fleet-render-land (the unit fleet-render-land).
#   fleet-render-land.test.sh <path to fleet-render-land>
#
# The unit is started by a path unit on the converged record, which the receiver rewrites about once a minute with a fresh `recordedAt`. Proves: a landed revision is
# handed to the render units (landed-revision.json, 0644) and a render is started for it once; a record rewritten with the SAME revision changes nothing and prints nothing:
# the copy keeps its inode and its modification and change times, so a path unit (or any watcher) on it sees no event, no temporary file stays, the marker is untouched and no
# second render is started; a copy the previous script wrote (same revision) is not rewritten either; a new revision replaces the copy by a rename and starts one more render;
# a record without a revision, or with a short one, starts nothing and changes nothing; a landing that arrives while a render of the same commit is already running (the
# publication step or the queue started it the moment the commit reached main, before the landing, and it has read the previous landed revision) is not lost: the render
# stays owed and is started when that run has ended (the unit has OnSuccess= on fleet-render@, which runs this script again; sections 7 and 8). Against the previous script, which
# called `systemctl start` on the running unit (a no-op in systemd), section 7 fails: the landed revision is never rendered.
set -euo pipefail
script=$1
work=$(mktemp -d)
trap 'chmod -R u+rwX "$work" 2> /dev/null || true; find "$work" -delete' EXIT
record=$work/converged-nixos.json landed=$work/landed-revision.json marker=$work/last-landed-render calls=$work/systemctl.calls
state=$work/state trace=$work/trace absorbed=$work/absorbed slow=$work/slow
export FRL_RECORD=$record FRL_LANDED=$landed FRL_MARKER=$marker FRL_SYSTEMCTL=$work/systemctl
fail() { echo "fleet-render-land test: $*" >&2; exit 1; }
# A stand-in for the two calls of systemctl the script makes. A unit with a file in $state is running (the file holds its ActiveState). `start` of a running unit is a no-op, as in
# systemd (the request joins the running job): it is logged in $absorbed. `start` of an idle unit is logged in $calls and, in slow mode (the file $slow exists), begins a run that
# stays running until the test ends it; without slow mode the run is over at once.
cat > "$work/systemctl" << 'EOF'
#!/usr/bin/env bash
case $1 in
  show) cat "$FRL_STATE/$5" 2> /dev/null || echo inactive ;;
  start)
    echo "$*" >> "$FRL_CALLS"
    if [ -e "$FRL_STATE/$3" ]; then echo "$3" >> "$FRL_ABSORBED"
    elif [ -e "$FRL_SLOW" ]; then echo activating > "$FRL_STATE/$3"; echo "begin $3" >> "$FRL_TRACE"; fi ;;
  *) echo "systemctl stand-in: unexpected $*" >&2; exit 2 ;;
esac
EOF
chmod +x "$work/systemctl"
mkdir "$state"
export FRL_CALLS=$calls FRL_STATE=$state FRL_ABSORBED=$absorbed FRL_SLOW=$slow FRL_TRACE=$trace
: > "$calls"; : > "$absorbed"; : > "$trace"
identity() { stat -c '%i %.9Y %.9Z' "$1"; } # inode, modification and change time: any write, rename or chmod changes one of them
run() { bash "$script" > "$work/out" 2> "$work/err"; }
a=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa b=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb

# 1. no revision, a short revision, a hostile one: nothing is written, nothing is started
echo '{"recordedAt": 1}' > "$record"; run; grep -q 'no landed revision' "$work/out" || fail "a record without a revision must say so: $(cat "$work/out")"
echo '{"sourceRevision": "abc123"}' > "$record"; run; grep -q 'not a full commit id' "$work/out" || fail "a short revision must be refused: $(cat "$work/out")"
echo '{"sourceRevision": "../../etc"}' > "$record"; run; grep -q 'no landed revision' "$work/out" || fail "a non-hex revision must be refused: $(cat "$work/out")"
[ ! -e "$landed" ] && [ ! -e "$marker" ] && [ ! -s "$calls" ] || fail "a record without a usable revision must change nothing"

# 2. the first landing: the copy, 0644, the marker, one render
printf '{"version":1,"sourceRevision":"%s","recordedAt":1000}\n' "$a" > "$record"
run
[ "$(jq -r .sourceRevision "$landed")" = "$a" ] || fail "the landed revision was not handed over: $(cat "$landed")"
[ "$(stat -c %a "$landed")" = 644 ] || fail "the copy must be 0644: $(stat -c %a "$landed")"
[ "$(cat "$marker")" = "$a" ] || fail "the marker must name the started revision"
[ "$(cat "$calls")" = "start --no-block fleet-render@$a.service" ] || fail "one render must be started: $(cat "$calls")"
grep -q "started fleet-render@$a.service" "$work/out" || fail "the start must be reported: $(cat "$work/out")"
[ ! -e "$marker.owed" ] || fail "a render that was started is no longer owed"

# 3. the receiver rewrites the record every minute, recordedAt moved, the revision did not: nothing happens, silently
before=$(identity "$landed"); mbefore=$(identity "$marker")
for t in 1060 1120 1180; do
  printf '{"version":1,"sourceRevision":"%s","recordedAt":%s}\n' "$a" "$t" > "$record"
  sleep 0.02
  run
  [ ! -s "$work/out" ] && [ ! -s "$work/err" ] || fail "an unchanged revision must print nothing: $(cat "$work/out" "$work/err")"
done
[ "$(identity "$landed")" = "$before" ] || fail "an identical write must not touch landed-revision.json (inode, mtime, ctime): $before -> $(identity "$landed")"
[ "$(identity "$marker")" = "$mbefore" ] || fail "an unchanged revision must not touch the marker"
[ "$(wc -l < "$calls")" = 1 ] || fail "an unchanged revision must not start a second render: $(cat "$calls")"
ls "$work" | grep -q '\.new$' && fail "a temporary file stayed behind: $(ls "$work")"

# 4. a copy as the previous script wrote it (jq -n, two lines) with the same revision is not rewritten
jq -n --arg r "$a" '{sourceRevision: $r}' > "$landed"; before=$(identity "$landed"); sleep 0.02
run
[ "$(identity "$landed")" = "$before" ] || fail "a copy in the previous script's format must not be rewritten"

# 5. a new revision: the copy is replaced by a rename, one more render
printf '{"version":1,"sourceRevision":"%s","recordedAt":1240}\n' "$b" > "$record"
run
[ "$(identity "$landed")" != "$before" ] || fail "a new revision must replace the copy"
[ "$(jq -r .sourceRevision "$landed")" = "$b" ] || fail "the copy must name the new revision: $(cat "$landed")"
[ "$(cat "$marker")" = "$b" ] || fail "the marker must follow"
[ "$(wc -l < "$calls")" = 2 ] && [ "$(tail -n 1 "$calls")" = "start --no-block fleet-render@$b.service" ] || fail "exactly one more render must be started: $(cat "$calls")"
ls "$work" | grep -q '\.new$' && fail "a temporary file stayed behind: $(ls "$work")"

# 6. going back to the earlier revision counts as a change too (the marker holds the last one only)
printf '{"version":1,"sourceRevision":"%s","recordedAt":1300}\n' "$a" > "$record"
run
[ "$(jq -r .sourceRevision "$landed")" = "$a" ] && [ "$(wc -l < "$calls")" = 3 ] || fail "a change back to the older revision must land again: $(cat "$landed") / $(cat "$calls")"

# 7. a landing that arrives while a render of the same commit is running. The model (slow mode: a started run stays running until the test ends it):
#    the commit c reached main, the publication step started fleet-render@c, which reads the landed revision (still b) at one point of its run; the landing of c arrives while that run
#    is still going. A start of the running unit would be a no-op, so the render of c must stay owed and be started when the run has ended (OnSuccess= runs the script again).
c=cccccccccccccccccccccccccccccccccccccccc d=dddddddddddddddddddddddddddddddddddddddd
cu=fleet-render@$c.service du=fleet-render@$d.service
printf '{"version":1,"sourceRevision":"%s","recordedAt":2000}\n' "$b" > "$record"; run # b is landed (the marker of section 6 held a)
: > "$calls"; : > "$trace"; touch "$slow"
render_read() { echo "read $1 $(jq -r .sourceRevision "$landed")" >> "$trace"; } # the point where a render takes its source: the copy of the record
render_end() { rm -f "$state/$1"; echo "end $1" >> "$trace"; run; }               # the run ends; OnSuccess= starts the unit fleet-render-land
"$work/systemctl" start --no-block "$cu"; render_read "$cu" # the publication step starts the render of c; it reads b
[ "$(tail -n 1 "$trace")" = "read $cu $b" ] || fail "model: the early run must read the previous landed revision: $(cat "$trace")"
printf '{"version":1,"sourceRevision":"%s","recordedAt":2060}\n' "$c" > "$record"; run # c lands
[ "$(jq -r .sourceRevision "$landed")" = "$c" ] || fail "the landed revision must be handed over also while a render runs: $(cat "$landed")"
[ "$(cat "$marker")" = "$c" ] || fail "the marker must name the landed revision"
[ -e "$marker.owed" ] || fail "a render of c is running and read b: the render of c must stay owed"
[ ! -s "$absorbed" ] || fail "the script must not ask systemd to start a unit that is running (the request would be lost): $(cat "$absorbed")"
[ "$(grep -c "begin $cu" "$trace")" = 1 ] || fail "no second run may begin while the first one runs: $(cat "$trace")"
grep -q 'stays owed' "$work/out" || fail "the wait must be said: $(cat "$work/out")"
render_end "$cu" # the early run ends (having rendered b); OnSuccess= runs the script
[ ! -e "$marker.owed" ] || fail "the render of c was not started after the running one ended: $(cat "$work/out" "$work/err")"
[ "$(grep -c "begin $cu" "$trace")" = 2 ] || fail "a second run of fleet-render@c must begin once the first has ended: $(cat "$trace")"
grep -q "started $cu" "$work/out" || fail "the start must be reported: $(cat "$work/out")"
render_read "$cu"
[ "$(tail -n 1 "$trace")" = "read $cu $c" ] || fail "the second run must read the landed revision c: $(cat "$trace")"
render_end "$cu" # the run that rendered c ends; OnSuccess= runs the script once more: nothing is owed, nothing happens
[ ! -s "$work/out" ] && [ ! -s "$work/err" ] || fail "an end of a render with nothing owed must print nothing: $(cat "$work/out" "$work/err")"
[ "$(grep -c "begin $cu" "$trace")" = 2 ] && [ ! -s "$absorbed" ] || fail "no third run, no lost request: $(cat "$trace" "$absorbed")"

# 8. the next revision lands while the render of c is still owed: it is a different unit, so it starts at once; the owed render of c is replaced by it (d descends from c and
#    carries what c carries), and the end of the run of c starts nothing more
printf '{"version":1,"sourceRevision":"%s","recordedAt":2120}\n' "$b" > "$record"; run; rm -f "$state/fleet-render@$b.service" # b lands again; its run is over
: > "$trace"; "$work/systemctl" start --no-block "$cu"; render_read "$cu"                                                  # the early run of c, reading b
printf '{"version":1,"sourceRevision":"%s","recordedAt":2180}\n' "$c" > "$record"; run
[ -e "$marker.owed" ] || fail "c lands while its early run reads b: owed"
printf '{"version":1,"sourceRevision":"%s","recordedAt":2240}\n' "$d" > "$record"; run
[ ! -e "$marker.owed" ] && [ "$(cat "$marker")" = "$d" ] || fail "d is idle, so its render starts at once and nothing stays owed: $(cat "$work/out")"
grep -q "begin $du" "$trace" || fail "the render of d must begin: $(cat "$trace")"
render_end "$cu"; [ ! -s "$work/out" ] || fail "the end of the run of c must start nothing more: $(cat "$work/out")"
[ ! -s "$absorbed" ] || fail "no request may be lost: $(cat "$absorbed")"

echo "fleet-render-land: all checks passed"
