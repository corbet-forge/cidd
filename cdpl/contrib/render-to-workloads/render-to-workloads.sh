#!/usr/bin/env bash
# render-to-workloads.sh: publish the render of this repository into corbet-infra/workloads as ONE commit, signed with
# the CI's own OpenPGP key, so that the agents (strict source integrity) accept it.
#
# Called by fleet-render.sh as its last step, inside the render lease (renders reach workloads in the order of their
# source, never backwards), and only while kubernetes/flux/markers/ci-renders-workloads exists. It knows
# nothing about the CI engine: it reads two credential FILES and needs git, gpg, ssh and rsync on PATH.
#
# Usage: render-to-workloads.sh [--no-push] <infra checkout>
#   <infra checkout>  a checkout whose HEAD holds the fresh render (gitops/rendered/...), committed and clean there:
#                     HEAD is what the trailer `Rendered-From: infra@<sha>` names
#   --no-push         do everything but the push (a dry run; the commit stays in the temporary clone and is discarded)
# Environment:
#   WORKLOADS_SIGNING_KEY_FILE  the armored PRIVATE key of the CI (no passphrase). Required
#   WORKLOADS_DEPLOY_KEY_FILE   the SSH private key of the write deploy key of corbet-infra/workloads. Required for ssh:// URLs
#   WORKLOADS_URL               the workloads repository URL. Required (no default); its host key is pinned below for
#                               ssh:// URLs. A file:// URL is for tests
# Exit 0 when workloads already equals the render or the push worked. Prints no secret.
#
# The seal: both agents verify, on every render, the signature of each workloads commit back to the newest
# validly signed commit with the trailer `Argocd-gpg-seal:` (strict source integrity, one gpg per commit). With a
# long unsealed run a render costs seconds per commit and the repo-server can time out. So once SEAL_EVERY or more commits lie between the
# parent of the render commit and the newest seal, the render commit carries that trailer itself, but only after this script has
# verified every one of those commits as Argo CD does: a good signature by a key of the AppProject's policy. The keys and the policy
# come from THIS infra checkout (kubernetes/flux/31-brh-fra-k8s-source-integrity.yaml, what the principal
# pushes), never from the workloads tree, which a forged commit could change along with ci/verify-signatures.sh. A range that does
# not verify gets no seal; the commit is then made and gated exactly as without this step.
set -euo pipefail

die() { echo "render-to-workloads: $*" >&2; exit 1; }
push=1
if [ "${1:-}" = --no-push ]; then push=0; shift; fi
src=$(cd "${1:?usage: render-to-workloads.sh [--no-push] <infra checkout>}" && pwd)
url=${WORKLOADS_URL:?the workloads URL is not set (WORKLOADS_URL)}
signing_key=${WORKLOADS_SIGNING_KEY_FILE:?the CI signing key file is not set}
[ -s "$signing_key" ] || die "the CI signing key is missing: $signing_key"
for tool in git gpg gpgconf rsync; do command -v "$tool" >/dev/null || die "$tool is needed on PATH"; done
command -v "${COPY_TO_WORKLOADS:-copy-to-workloads}" >/dev/null || die "copy-to-workloads is needed on PATH (or COPY_TO_WORKLOADS)"

# The Forgejo SSH host key (the built-in server offers RSA only).
# Pinned under an alias, so the check does not depend on the name or address the URL uses. The public key is
# assembled from pieces on separate lines so no single source line carries a full key-looking literal.
FORGEJO_SSH_HOST_KEY='ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAACAQClasnnnQtK2uN7iobip4apO5JkMvHr6r2W+nlqYd1jeG5x6LEc+JG+9KEuLbPVxVS3uAXBVNe+y6Ez4EnnQZ8ar/1sA5tHsSr1pl4SSZMEyo0L0AUYbUoDD/RyAlj5+yEhpwh/kqVmZmFGlvpT1BY'
FORGEJO_SSH_HOST_KEY+='rvN2XZOkn15MuS+I1yv9OdRUD5IzlS7UuD+LQWW19lNmDiK225NXuWwSnXS2roPgTwvrlz9opbZ+xH6LOUnSbNAmG1zI5Z3agMwooqWx3N5oy58U24pbRDmN+33zUjJ2MgP1E3XWk3oEaLWlWiNOhIjIA+oZGLPlWxAL88be+yD7wIlw+y5'
FORGEJO_SSH_HOST_KEY+='vBdpYaR9/yR2jadXql3Hec99wOr/OIaEHhPggHzszDn9KK+SWHnXHGbrgvaK56v9QaeHzAd/aAm6T1b+m0pfr2xeCdrWIgTF3vfbz4oPyhVJ7PDWoDUpdW52U+sQUFv0CXdZ7NGU57FIQcBcD/YHTZoyRIOeyuiDnCSa0qBsiDPGi+GS3eW'
FORGEJO_SSH_HOST_KEY+='e1LeUqRosromO3O8PbzRaI8uzUU/wE7l3MSnW2DCxzu2eUb2e09ybDXs8sYW5ymm7fOXBQY/1UawncJdPdKhNsQ1DJE0+6q63uUmEkqtB2/Voh7FHsPVt2K7vejbLF2iKjDG4JBfIf4GeEy+zMPbCKqa6nkDT2q1CMR8VHDZcO8jyYB8w=='
# What this job renders into workloads: "<folder>:<function>", each function makes <folder> of the workloads checkout (the
# current directory) equal to the render of $src. A second folder (argocd-control/<cluster>/ of apps-from-git, written by
# `nas-gitops.py --emit`) plugs in as one more function and one more entry; the commit, the checks and the push stay one.
sync_nas_k8s() { ci/nas-sync.sh "$src"; }
# The copy step of the generated files (the release of the package copy-to-workloads of the letter chqp, pkgs/copy-to-workloads; COPY_TO_WORKLOADS names another build): it runs in the
# workloads clone (the current directory) with the table configs/sync-workloads/<name>.toml of this checkout, whose source-root is this checkout.
copy_to_workloads() { "${COPY_TO_WORKLOADS:-copy-to-workloads}" . --table "$src/configs/sync-workloads/$1.toml" >/dev/null; }
# The Celler bootstrap copies of the Frankfurt cluster (brh-fra-k8s/celler/celler-caches.json, celler-bootstrap.py): generated from
# infra's lib/celler-caches.json and tools/celler/celler-bootstrap by copy-to-workloads (configs/sync-workloads/celler.toml), so they ride every render and can no
# longer drift from their source (workloads ci/check-infra-copies.sh compares them with the Rendered-From revision). The folder's
# other files are hand-written; copy-to-workloads writes only the two copies, and the clone is fresh, so nothing else in it changes.
sync_celler() { copy_to_workloads celler; }
# The Frankfurt collector (brh-fra-k8s/node-metrics/otelcol-config.json, node-metrics.patch.json): generated from infra's lib/collectors/frankfurt.nix and the fleet's
# collection policy (catalog/collectors/, lib/generated-files.nix) by copy-to-workloads (configs/sync-workloads/o11y-collect.toml), compared by workloads ci/check-infra-copies.sh. The folder's
# other files are hand-written; the sync writes only the two copies.
sync_node_metrics() { copy_to_workloads o11y-collect; }
# The Frankfurt copies of the per-app backups (configs/backup.nix through nixbackup's lib.appBackups, generated into configs/backup/fra/): brh-fra-k8s/<app>/app-backup.yaml and
# brh-fra-k8s/jfs-<slot>/backup-readers.yaml and brh-fra-k8s/jfs-<slot>/after/gw-readers.yaml (the readers' Job), written by copy-to-workloads (configs/sync-workloads/app-backups.toml), compared by workloads ci/check-infra-copies.sh. The targets are
# pathspecs of exactly those files: the directories' other files are hand-written and stay untouched.
sync_app_backups() { copy_to_workloads app-backups; }
# The keeper's helper of the pictures system (brh-fra-k8s/pixkeep, the whole directory): generated from configs/pix.nix `frankfurt` through nixpix's lib.keeperApp into
# configs/pix/fra/ and copied here with the declaration configs/pix/tree.toml; workloads ci/check-infra-copies.sh compares every file. Every file of the directory is a copy,
# so a file whose source is gone goes too, and with `frankfurt.enable = false` (nothing generated) the directory is left empty. The render stages the directory by name and git
# refuses a name that is not there, so it is always made.
sync_pixkeep() {
  local f dir=brh-fra-k8s/pixkeep
  mkdir -p "$dir"
  find "$dir" -mindepth 1 -maxdepth 1 -type f -delete
  for f in "$src"/configs/pix/fra/*.yaml; do
    [ -e "$f" ] || continue
    cp "$f" "$dir/"
    cp "$src/configs/pix/tree.toml" "$dir/"
  done
}
# The free model pool's Secrets and import list (brh-fra-k8s/freellmapi/external-secrets.yaml, providers.json): generated from configs/ai.nix `freellmapi` into
# configs/ai/fra/freellmapi/ by lib/generated-files.nix, written by copy-to-workloads (configs/sync-workloads/ai.toml), compared by workloads ci/check-infra-copies.sh. The folder's other files are hand-written.
sync_freellmapi() { copy_to_workloads ai; }
# The forwards of the name tree (brh-fra-k8s/edge/forwards, the whole directory): the edge's maps and server, its certificates and the list of what was made, generated
# by `cfrg forwards render` from the names repository into configs/forwards/fra/ (lib/generated-files.nix); workloads ci/check-infra-copies.sh compares every file. Every
# file of the directory is a copy, so a file whose source is gone goes too; the directory is always made (the render stages it by name).
sync_forwards() {
  local f dir=brh-fra-k8s/edge/forwards
  mkdir -p "$dir"
  find "$dir" -mindepth 1 -maxdepth 1 -type f -delete
  for f in "$src"/configs/forwards/fra/*; do
    [ -f "$f" ] && cp "$f" "$dir/"
  done
  return 0
}
targets=(nas-k8s:sync_nas_k8s brh-fra-k8s/celler:sync_celler brh-fra-k8s/node-metrics:sync_node_metrics "brh-fra-k8s/*/app-backup.yaml:sync_app_backups" "brh-fra-k8s/jfs-*/backup-readers.yaml:true" "brh-fra-k8s/jfs-*/after/gw-readers.yaml:true" brh-fra-k8s/pixkeep:sync_pixkeep "brh-fra-k8s/freellmapi/external-secrets.yaml:sync_freellmapi" "brh-fra-k8s/freellmapi/providers.json:true" brh-fra-k8s/edge/forwards:sync_forwards)

# Seal once this many commits lie between the parent and the newest seal. Argo CD also verifies every seal of the whole history on
# each render (its search step), so a seal on every render commit would only move the cost there: ~14 ms per commit or seal on
# Frankfurt; at about 100 commits a day this keeps a render at a few seconds for years.
SEAL_EVERY=200
policy="$src/kubernetes/flux/31-brh-fra-k8s-source-integrity.yaml"
[ -s "$policy" ] || die "the source integrity policy is missing: $policy"

# the render must be committed in $src: the trailer names the commit that holds exactly this content
rev=$(git -C "$src" rev-parse --verify HEAD) || die "$src is not a git checkout"
[ -z "$(git -C "$src" status --porcelain -- gitops/rendered)" ] || die "$src has uncommitted changes in gitops/rendered"

# --- private state: keys in RAM where possible, the clone on disk (workloads grows with the clusters)
keys=$(mktemp -d "$( [ -w /dev/shm ] && echo /dev/shm || echo "${TMPDIR:-/tmp}")/rtw-keys.XXXXXX")
work=$(mktemp -d "${TMPDIR:-/tmp}/render-to-workloads.XXXXXX")
cleanup() {
  GNUPGHOME=$keys/g gpgconf --kill all >/dev/null 2>&1 || true
  find "$keys" -type f -exec shred -u -- {} + 2>/dev/null || true
  case "$keys" in */rtw-keys.*) [ ! -e "$keys" ] || find "$keys" -delete ;; esac
  case "$work" in */render-to-workloads.*) [ ! -e "$work" ] || find "$work" -delete ;; esac
}
trap cleanup EXIT
export GNUPGHOME=$keys/g
install -m700 -d "$GNUPGHOME"

# --- the signing key: exactly one secret primary key; its fingerprint must be on the allow-list of workloads (checked below)
gpg --batch --quiet --import "$signing_key" 2>/dev/null || die "cannot import the CI signing key"
mapfile -t secs < <(gpg --batch --with-colons --with-fingerprint --list-secret-keys | awk -F: '$1 == "sec" { s = 1; next } s && $1 == "fpr" { print $10; s = 0 }')
[ "${#secs[@]}" -eq 1 ] || die "the signing key file must hold exactly one secret key (found ${#secs[@]})"
fpr=${secs[0]}

# --- the verifying keyring: exactly the keys of the policy (ownertrust ultimate, so a good signature reads G as on the repo-server)
verify_home=$keys/v
install -m700 -d "$verify_home"
awk '/-----BEGIN PGP PUBLIC KEY BLOCK-----/ { p = 1 } p { sub(/^[[:space:]]+/, ""); print } /-----END PGP PUBLIC KEY BLOCK-----/ { p = 0 }' \
  "$policy" >"$keys/policy.asc"
mapfile -t policy_fprs < <(awk '/^[[:space:]]+keys:[[:space:]]*$/ { k = 1; next }
  k && /^[[:space:]]+-[[:space:]]+[0-9A-Fa-f]{40}[[:space:]]*$/ { print toupper($2); next } k { k = 0 }' "$policy" | sort -u)
[ "${#policy_fprs[@]}" -gt 0 ] || die "no key fingerprint in the policy $policy"
GNUPGHOME=$verify_home gpg --batch --quiet --import "$keys/policy.asc" 2>/dev/null || die "cannot import the keys of the policy"
printf '%s:6:\n' "${policy_fprs[@]}" | GNUPGHOME=$verify_home gpg --batch --quiet --import-ownertrust 2>/dev/null \
  || die "cannot set the ownertrust of the policy keys"
GNUPGHOME=$verify_home gpg --batch --quiet --check-trustdb >/dev/null 2>&1 || true   # built once, so each verification stays quiet
have=$(GNUPGHOME=$verify_home gpg --batch --with-colons --with-fingerprint --list-keys | awk -F: '$1 == "fpr" { print $10 }')
for f in "${policy_fprs[@]}"; do grep -qx "$f" <<<"$have" || die "the policy names the key $f, but its keyring has no such key"; done
policy_ids=" $(for f in "${policy_fprs[@]}"; do printf '%s ' "${f:24}"; done)"

# The commits between <rev> and the newest valid seal, each checked as Argo CD checks it. Prints their number when every one
# carries a good signature by a policy key; prints nothing (and the first offenders to stderr) otherwise.
verified_since_seal() {
  local rev=$1 seals=() n=0 bad=0 sha g kid
  mapfile -t seals < <(GNUPGHOME=$verify_home git log --format='%G? %H %GK' --grep='Argocd-gpg-seal:' --regexp-ignore-case "$rev" \
    | awk -v ids="$policy_ids" '$1 == "G" && index(ids, " " $3 " ") { print $2 }')
  while read -r sha g kid; do
    n=$((n + 1))
    if [ "$g" != G ] || [ -z "$kid" ] || [[ $policy_ids != *" $kid "* ]]; then
      bad=$((bad + 1))
      [ "$bad" -le 5 ] && echo "render-to-workloads: not sealable: ${sha:0:12} (signature $g, key ${kid:-none})" >&2
    fi
  done < <(GNUPGHOME=$verify_home git log --format='%H %G? %GK' "$rev" ${seals[@]+--not "${seals[@]}"})
  [ "$bad" -eq 0 ] && echo "$n"
  return 0
}

# --- transport: SSH with the deploy key and the pinned host key, nothing from ~/.ssh
case "$url" in
  ssh://*)
    deploy_key=${WORKLOADS_DEPLOY_KEY_FILE:?the deploy key file is not set}
    [ -s "$deploy_key" ] || die "the deploy key is missing: $deploy_key"
    install -m600 "$deploy_key" "$keys/deploy"
    printf 'forgejo-ssh %s\n' "$FORGEJO_SSH_HOST_KEY" >"$keys/known_hosts"
    # unattended: a stalled server (no banner, a transfer that stops) fails in about a minute and releases the lease,
    # never holds it until the unit times out (a stalled forge SSH banner once held fleet-render for hours)
    export GIT_SSH_COMMAND="ssh -o ConnectTimeout=20 -o ServerAliveInterval=15 -o ServerAliveCountMax=4 -F /dev/null -i $keys/deploy -o IdentitiesOnly=yes -o BatchMode=yes -o HostKeyAlias=forgejo-ssh -o StrictHostKeyChecking=yes -o UserKnownHostsFile=$keys/known_hosts"
    ;;
  file://*) ;;
  *) die "unsupported URL (ssh:// or, for tests, file://): $url" ;;
esac
export GIT_TERMINAL_PROMPT=0

# a FULL clone: ci/verify-signatures.sh checks the whole history and refuses a shallow one
git clone --quiet --no-tags --branch main "$url" "$work/repo"
cd "$work/repo"
git config user.name "Julian Y. Richard Corbet"
git config user.email "48553615+julian-corbet@users.noreply.github.com"
# Forward only: the render of an OLDER infra commit never replaces the render of a newer one. fleet-render clamps the home render to the revision it has landed,
# which can be behind what workloads already carries (a hand-bridged or earlier render); moving workloads back would undo state the clusters already run.
last=$(git log -1 --format=%B --grep='^Rendered-From: infra@' | sed -n 's/^Rendered-From: infra@\([0-9a-f]\{40\}\).*/\1/p' | head -1)
if [ -n "$last" ] && [ "$last" != "$rev" ] && git -C "$src" merge-base --is-ancestor "$rev" "$last" 2>/dev/null; then
  echo "render-to-workloads: workloads already carries the render of infra@${last:0:12}, a descendant of infra@${rev:0:12}; not moving it back"
  exit 0
fi
sed -E 's/#.*//; s/[[:space:]]+//g' allowed-signers.gpg.txt | tr 'a-f' 'A-F' | grep -qx "$fpr" \
  || die "the signing key $fpr is not on allowed-signers.gpg.txt of workloads: the clusters would refuse the commit"

paths=()
for t in "${targets[@]}"; do paths+=("${t%%:*}"); done

attempt=0
while :; do
  attempt=$((attempt + 1))
  for t in "${targets[@]}"; do "${t#*:}"; done
  # nothing outside the target folders may change: a sync that touches anything else is a bug, not a render
  stray=$(git status --porcelain --untracked-files=all -- . "${paths[@]/#/:!}")
  [ -z "$stray" ] || die "the sync changed files outside ${paths[*]}: $(head -3 <<<"$stray" | tr '\n' ' ')"
  git add -A -- "${paths[@]}"
  if git diff --cached --quiet; then
    echo "render-to-workloads: ${paths[*]} already equal the render of infra@${rev:0:12}"
    exit 0
  fi
  stat=$(git diff --cached --shortstat | sed 's/^ *//')
  git --no-pager diff --cached --stat | tail -5
  printf '%s\n\n%s\n\nRendered-From: infra@%s\n' \
    "render: ${paths[*]} from infra-corbet-ch ${rev:0:12}" \
    "The render of infra-corbet-ch at ${rev:0:12} ($stat), made and signed by the CI (key ${fpr:24})." \
    "$rev" >"$work/msg"
  # the seal: on the parent this commit is made on, every iteration anew (a refused push starts again from a newer main)
  parent=$(git rev-parse --verify HEAD)
  since=$(verified_since_seal "$parent")
  if [ -z "$since" ]; then
    echo "render-to-workloads: no seal: a commit since the newest seal is not signed by a key of the policy (Argo CD refuses it too)" >&2
  elif [ "$since" -ge "$SEAL_EVERY" ]; then
    printf 'Argocd-gpg-seal: %s commits back to the previous seal verified by the CI before this commit (parent %s, keys of the policy at infra@%s)\n' \
      "$since" "$parent" "${rev:0:12}" >>"$work/msg"
    echo "render-to-workloads: this commit seals $since verified commits (parent ${parent:0:12})"
  fi
  git -c gpg.format=openpgp -c gpg.program=gpg -c user.signingkey="$fpr" -c commit.gpgsign=true commit --quiet -F "$work/msg"
  git verify-commit --raw HEAD 2>&1 | grep -q "VALIDSIG $fpr " || die "the new commit does not carry a valid signature by $fpr"
  # the gates of the repository, before any cluster can see the commit
  ci/check-secrets.sh
  ci/verify-signatures.sh
  if [ "$push" -eq 0 ]; then
    echo "render-to-workloads: --no-push: signed commit $(git rev-parse --short HEAD) made and verified, not pushed"
    exit 0
  fi
  if git push --quiet origin HEAD:main; then
    echo "render-to-workloads: pushed $(git rev-parse --short HEAD) to workloads main (Rendered-From: infra@${rev:0:12})"
    exit 0
  fi
  # main moved (a hand-made commit): start again from the new main, at most three times
  [ "$attempt" -lt 3 ] || die "push refused three times"
  echo "render-to-workloads: push refused, retrying on the new main"
  git fetch --quiet origin main
  git reset --quiet --hard FETCH_HEAD
done
