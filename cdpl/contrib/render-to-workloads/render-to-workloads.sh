#!/usr/bin/env bash
# render-to-workloads.sh: publish the render of a repository into its workloads repository as ONE commit, signed with
# the CI's own OpenPGP key, so that the agents (strict source integrity) accept it.
#
# Meant as the last step of a render job, inside its lease (renders reach workloads in the order of their source, never
# backwards). It knows nothing about the CI engine: it reads two credential FILES and needs git, gpg, ssh and rsync on PATH.
# It knows nothing about one installation either: what is rendered, and every name, comes from the deployer.
#
# Usage: render-to-workloads.sh [--no-push] <source checkout>
#   <source checkout>   a checkout whose HEAD holds the fresh render (gitops/rendered/...), committed and clean there:
#                       HEAD is what the trailer `Rendered-From: infra@<sha>` names
#   --no-push           do everything but the push (a dry run; the commit stays in the temporary clone and is discarded)
# Environment (all required unless said otherwise):
#   WORKLOADS_SIGNING_KEY_FILE  the armored PRIVATE key of the CI (no passphrase)
#   WORKLOADS_DEPLOY_KEY_FILE   the SSH private key of the write deploy key of the workloads repository. For ssh:// URLs
#   WORKLOADS_URL               the workloads repository URL, e.g. ssh://git@git.example.org/org/workloads.git.
#                               A file:// URL is for tests
#   WORKLOADS_SSH_HOST_KEY      the host key of that server, "<type> <base64>". For ssh:// URLs
#   WORKLOADS_TARGETS_FILE      a bash file, sourced: it defines the sync functions and the array
#                               targets=("<folder or pathspec>:<function>" ...). Each function makes <folder> of the
#                               workloads checkout (the current directory) equal to the render of $src; it may call
#                               copy_to_workloads <table>. An entry whose files another function writes names `true`
#   WORKLOADS_POLICY_FILE       the source integrity policy (a keyring ConfigMap: `<key ID>: |` entries with the public keys), relative to <source checkout>
#   WORKLOADS_COMMIT_NAME, WORKLOADS_COMMIT_EMAIL   author and committer of the render commit
#   WORKLOADS_SOURCE_NAME       optional: what the commit message calls the source repository (default: infra)
# Exit 0 when workloads already equals the render or the push worked. Prints no secret.
#
# The seal: both agents verify, on every render, the signature of each workloads commit back to the newest
# validly signed commit with the trailer `Argocd-gpg-seal:` (strict source integrity, one gpg per commit). With a
# long unsealed run a render costs seconds per commit and the repo-server can time out. So once SEAL_EVERY or more commits lie between the
# parent of the render commit and the newest seal, the render commit carries that trailer itself, but only after this script has
# verified every one of those commits as Argo CD does: a good signature by a key of the policy. The keys and the policy
# come from THE SOURCE checkout (WORKLOADS_POLICY_FILE, what the principal
# pushes), never from the workloads tree, which a forged commit could change along with ci/verify-signatures.sh. A range that does
# not verify gets no seal; the commit is then made and gated exactly as without this step.
set -euo pipefail

die() { echo "render-to-workloads: $*" >&2; exit 1; }
push=1
if [ "${1:-}" = --no-push ]; then push=0; shift; fi
src=$(cd "${1:?usage: render-to-workloads.sh [--no-push] <source checkout>}" && pwd)
url=${WORKLOADS_URL:?the workloads URL is not set (WORKLOADS_URL)}
signing_key=${WORKLOADS_SIGNING_KEY_FILE:?the CI signing key file is not set}
[ -s "$signing_key" ] || die "the CI signing key is missing: $signing_key"
for tool in git gpg gpgconf rsync; do command -v "$tool" >/dev/null || die "$tool is needed on PATH"; done
command -v "${COPY_TO_WORKLOADS:-copy-to-workloads}" >/dev/null || die "copy-to-workloads is needed on PATH (or COPY_TO_WORKLOADS)"

name=${WORKLOADS_SOURCE_NAME:-infra}
targets_file=${WORKLOADS_TARGETS_FILE:?the targets file is not set (WORKLOADS_TARGETS_FILE)}
[ -s "$targets_file" ] || die "the targets file is missing: $targets_file"
targets_file=$(cd "$(dirname "$targets_file")" && pwd)/$(basename "$targets_file")
commit_name=${WORKLOADS_COMMIT_NAME:?the commit author name is not set (WORKLOADS_COMMIT_NAME)}
commit_email=${WORKLOADS_COMMIT_EMAIL:?the commit author address is not set (WORKLOADS_COMMIT_EMAIL)}
policy_file=${WORKLOADS_POLICY_FILE:?the source integrity policy is not named (WORKLOADS_POLICY_FILE)}

# The copy step of the generated files (the program copy-to-workloads; COPY_TO_WORKLOADS names another build): it runs in the
# workloads clone (the current directory) with the table configs/sync-workloads/<name>.toml of the source checkout.
copy_to_workloads() { "${COPY_TO_WORKLOADS:-copy-to-workloads}" . --table "$src/configs/sync-workloads/$1.toml" >/dev/null; }
targets=()
# shellcheck disable=SC1090
. "$targets_file"
[ "${#targets[@]}" -gt 0 ] || die "the targets file defines no target: $targets_file"

# Seal once this many commits lie between the parent and the newest seal. Argo CD also verifies every seal of the whole history on
# each render (its search step), so a seal on every render commit would only move the cost there: ~14 ms per commit or seal
# as measured; at about 100 commits a day this keeps a render at a few seconds for years.
SEAL_EVERY=200
policy="$src/$policy_file"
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
# the keys the policy file (a keyring ConfigMap) names: one `<16 hex key ID>: |` entry each, its armored block below it
mapfile -t policy_names < <(awk '/^[[:space:]]+[0-9A-F]+: \|[[:space:]]*$/ { sub(/:.*/, ""); print $1 }' "$policy" | sort -u)
[ "${#policy_names[@]}" -gt 0 ] || die "no key in the policy $policy"
GNUPGHOME=$verify_home gpg --batch --quiet --import "$keys/policy.asc" 2>/dev/null || die "cannot import the keys of the policy"
GNUPGHOME=$verify_home gpg --batch --quiet --check-trustdb >/dev/null 2>&1 || true   # built once, so each verification stays quiet
have=$(GNUPGHOME=$verify_home gpg --batch --with-colons --with-fingerprint --list-keys | awk -F: '$1 == "fpr" { print $10 }')
policy_fprs=()
for id in "${policy_names[@]}"; do
  f=$(grep -m1 -x ".*$id" <<<"$have") || die "the policy names the key $id, but its keyring has no such key"
  policy_fprs+=("$f")
done
printf '%s:6:\n' "${policy_fprs[@]}" | GNUPGHOME=$verify_home gpg --batch --quiet --import-ownertrust 2>/dev/null \
  || die "cannot set the ownertrust of the policy keys"
policy_ids=" $(for f in "${policy_fprs[@]}"; do printf '%s ' "${f:24}"; done)"

# The commits between <rev> and the newest valid seal (the trailer, signed by a policy key), each checked as Argo CD checks it. Prints their number when every one
# carries a good signature by a policy key; prints nothing (and the first offenders to stderr) otherwise.
verified_since_seal() {
  local rev=$1 seals=() n=0 bad=0 sha g kid
  # the grep narrows the list; the fourth field is filled only by a commit that has the name among its trailers, as git reads them
  mapfile -t seals < <(GNUPGHOME=$verify_home git log --format='%G? %H %GK %(trailers:key=Argocd-gpg-seal,keyonly,separator=%x2C)' \
    --grep='Argocd-gpg-seal:' --regexp-ignore-case "$rev" | awk -v ids="$policy_ids" 'NF >= 4 && $1 == "G" && index(ids, " " $3 " ") { print $2 }')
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
    host_key=${WORKLOADS_SSH_HOST_KEY:?the SSH host key is not set (WORKLOADS_SSH_HOST_KEY)}
    printf 'workloads-ssh %s\n' "$host_key" >"$keys/known_hosts"
    # unattended: a stalled server (no banner, a transfer that stops) fails in about a minute and releases the lease,
    # never holds it until the unit times out (a stalled SSH banner once held such a job for hours)
    export GIT_SSH_COMMAND="ssh -o ConnectTimeout=20 -o ServerAliveInterval=15 -o ServerAliveCountMax=4 -F /dev/null -i $keys/deploy -o IdentitiesOnly=yes -o BatchMode=yes -o HostKeyAlias=workloads-ssh -o StrictHostKeyChecking=yes -o UserKnownHostsFile=$keys/known_hosts"
    ;;
  file://*) ;;
  *) die "unsupported URL (ssh:// or, for tests, file://): $url" ;;
esac
export GIT_TERMINAL_PROMPT=0

# a FULL clone: ci/verify-signatures.sh checks the whole history and refuses a shallow one
git clone --quiet --no-tags --branch main "$url" "$work/repo"
cd "$work/repo"
git config user.name "$commit_name"
git config user.email "$commit_email"
# Forward only: the render of an OLDER source commit never replaces the render of a newer one. A render job may clamp its render to an older revision,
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
    "render: ${paths[*]} from $name ${rev:0:12}" \
    "The render of $name at ${rev:0:12} ($stat), made and signed by the CI (key ${fpr:24})." \
    "$rev" >"$work/msg"
  # the seal: on the parent this commit is made on, every iteration anew (a refused push starts again from a newer main)
  parent=$(git rev-parse --verify HEAD)
  since=$(verified_since_seal "$parent")
  if [ -z "$since" ]; then
    echo "render-to-workloads: no seal: a commit since the newest seal is not signed by a key of the policy" >&2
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
