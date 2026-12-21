#!/usr/bin/env bash
# shellcheck shell=bash
# The no-downgrade guard of the fleet-publish units. Sourced; needs the repository as the working directory.
# publish_guard <sha> <file with the published revisions, one per line>
#   exit status 0: every published revision is <sha> or an ancestor of it, the unit may go on
#   exit status 3: a published revision is NOT an ancestor of <sha> (a newer or diverged commit is published already):
#                  by design nothing is published for <sha>; the line starts with "skipped: superseded by", the unit exits 0
publish_guard() {
  local sha=$1 list=$2 published
  while read -r published; do
    git cat-file -e "$published^{commit}" 2>/dev/null || true
    if ! git merge-base --is-ancestor "$published" "$sha" 2>/dev/null; then
      echo "skipped: superseded by $published (published already, not an ancestor of $sha); nothing is published for this commit" >&2
      return 3
    fi
  done < "$list"
  return 0
}

# publish_coalesce <sha> <kind>: several instances of one kind (publish, render) queue on the checkout lock when pushes come faster than a publication lasts; each would then
# publish a commit that a newer waiting instance covers. An instance that got the lock while an instance for a strict DESCENDANT of its commit is active or waiting has nothing
# to do: the newest one publishes everything below it (the checks of the newest commit include its ancestors). Only instances that exist count (a started unit means a green
# commit was chosen for it), never the bare head of main.
#   exit status 0: go on · 3: superseded by a waiting instance; the line starts with "skipped: superseded by", the unit exits 0
publish_coalesce() {
  local sha=$1 kind=$2 unit other
  for unit in $(systemctl list-units --plain --no-legend --state=active,activating --type=service "fleet-${kind}@*.service" "fleet-${kind}-cron@*.service" 2>/dev/null | awk '{print $1}'); do
    other=${unit#*@}; other=${other%.service}
    [[ $other =~ ^[0-9a-f]{40}$ ]] || continue
    [ "$other" != "$sha" ] || continue
    git cat-file -e "$other^{commit}" 2>/dev/null || continue
    if git merge-base --is-ancestor "$sha" "$other" 2>/dev/null; then
      echo "skipped: superseded by $other (a newer commit waits for the same checkout); nothing is published for $sha" >&2
      return 3
    fi
  done
  return 0
}
