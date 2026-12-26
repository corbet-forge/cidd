#!/usr/bin/env bash
# Self-test of the seal step of render-to-workloads.sh on throwaway keys and file:// repositories (no network, no real key).
# Run: bash cdpl/contrib/render-to-workloads/render-to-workloads.test.sh   (needs git, gpg, rsync)
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
rtw="$here/render-to-workloads.sh"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/rtw-test.XXXXXX")
# the signing keyring under a short path: gpg-agent's socket lives in it, and a socket path has at most 107 characters
sign=$(mktemp -d /tmp/rtwg.XXXXXX)
cleanup() { GNUPGHOME=$sign gpgconf --kill all >/dev/null 2>&1 || true; [ ! -e "$tmp" ] || find "$tmp" -delete; [ ! -e "$sign" ] || find "$sign" -delete; }
trap cleanup EXIT
export GIT_CONFIG_GLOBAL=$tmp/gitconfig GIT_CONFIG_NOSYSTEM=1
unset GIT_AUTHOR_NAME GIT_AUTHOR_EMAIL GIT_COMMITTER_NAME GIT_COMMITTER_EMAIL
printf '[user]\n\tname = Test\n\temail = test@example.invalid\n[init]\n\tdefaultBranch = main\n[commit]\n\tgpgsign = false\n' >"$GIT_CONFIG_GLOBAL"

fails=0
ok() { echo "ok    $1"; }
bad() { echo "FAIL  $1"; fails=$((fails + 1)); }

# --- keys: owner and ci are in the policy, stranger is a valid key outside it
gen() { GNUPGHOME=$sign gpg --batch --no-tty --quiet --passphrase '' --quick-generate-key "$1 <$1@example.invalid>" ed25519 sign never; }
fpr_of() { GNUPGHOME=$sign gpg --batch --with-colons --list-keys "$1@example.invalid" | awk -F: '$1 == "fpr" { print $10; exit }'; }
for k in owner ci stranger; do gen "$k"; done
OWNER=$(fpr_of owner) CI=$(fpr_of ci) STRANGER=$(fpr_of stranger)
GNUPGHOME=$sign gpg --batch --armor --export-secret-keys "$CI" >"$tmp/ci.key"
armored() { GNUPGHOME=$sign gpg --batch --armor --export "$1" | sed 's/^/    /'; }

# --- the infra checkout: a render and the policy file in the layout gpg-keys.sh writes
src=$tmp/infra
mkdir -p "$src/gitops/rendered/cluster-a" "$src/kubernetes/flux" "$src/configs/sync-workloads"
# the copy step (copy-to-workloads, run once per table: configs/sync-workloads/<name>.toml): a stand-in that writes the copies of the named table from sources of this
# checkout, and refuses a table that is not there. The script takes it from COPY_TO_WORKLOADS.
printf 'v1\n' >"$src/celler-source"
printf '{"v": 1}\n' >"$src/collector-source"
for t in cache collector backups; do : >"$src/configs/sync-workloads/$t.toml"; done
cat >"$tmp/copy-to-workloads-stub" <<'STUB'
#!/bin/sh
[ "$2" = --table ] && [ -f "$3" ] || { echo "stub: no table: $*" >&2; exit 3; }
src=$(cd "$(dirname "$3")/../.." && pwd)
case "$(basename "$3" .toml)" in
  cache) cp "$src/celler-source" "$1/cluster-a/cache/caches.json" ;;
  collector) cp "$src/collector-source" "$1/cluster-a/metrics/collector.json" ;;
  backups) echo backup >"$1/cluster-a/app/app-backup.yaml" && mkdir -p "$1/cluster-a/store/after" && echo readers >"$1/cluster-a/store/after/readers.yaml" ;;
  *) echo "stub: unknown table $3" >&2; exit 3 ;;
esac
STUB
chmod +x "$tmp/copy-to-workloads-stub"
# the deployer's targets file: a tree sync, two table copies, pathspecs of single files and a mirrored directory
cat >"$tmp/targets.sh" <<'TARGETS'
sync_tree() { ci/tree-sync.sh "$src"; }
sync_cache() { copy_to_workloads cache; }
sync_collector() { copy_to_workloads collector; }
sync_backups() { copy_to_workloads backups; }
sync_helper() {
  mkdir -p cluster-a/helper
  find cluster-a/helper -mindepth 1 -maxdepth 1 -type f -delete
  cp "$src"/configs/helper/*.yaml cluster-a/helper/
}
targets=(tree:sync_tree cluster-a/cache:sync_cache cluster-a/metrics:sync_collector "cluster-a/*/app-backup.yaml:sync_backups" "cluster-a/*/after/readers.yaml:true" cluster-a/helper:sync_helper)
TARGETS
mkdir -p "$src/configs/helper"
printf 'helper\n' >"$src/configs/helper/kustomization.yaml"
{
  printf 'apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: argocd-gpg-keys-cm\ndata:\n'
  printf '  %s: |\n' "${OWNER:24}"; armored "$OWNER"
  printf '  %s: |\n' "${CI:24}"; armored "$CI"
} >"$src/kubernetes/flux/source-integrity.yaml"
git -C "$src" init -q
render() { # render <n>: a new render in the infra checkout, committed
  printf 'apiVersion: v1\nkind: ConfigMap\nmetadata: {name: r, namespace: r}\ndata: {n: "%s"}\n' "$1" >"$src/gitops/rendered/cluster-a/r.yaml"
  git -C "$src" add -A && git -C "$src" commit -q -m "render $1"
}

# --- a workloads repository: the gates of the repository are stand-ins (this test is about the seal, not about them)
base=$tmp/base
mkdir -p "$base/ci" "$base/cluster-a/cache" "$base/cluster-a/metrics" "$base/cluster-a/app" "$base/cluster-a/store"
for f in app/kustomization.yaml store/kustomization.yaml cache/deployment.yaml metrics/daemonset.yaml; do
  printf 'hand-written\n' >"$base/cluster-a/$f"
done
printf 'v0\n' >"$base/cluster-a/cache/caches.json"
printf '%s\n%s\n' "$OWNER" "$CI" >"$base/allowed-signers.gpg.txt"
printf '#!/bin/sh\nmkdir -p tree && rsync -a --checksum --delete "$1/gitops/rendered/cluster-a/" tree/\n' >"$base/ci/tree-sync.sh"
printf '#!/bin/sh\nexit 0\n' >"$base/ci/check-secrets.sh"
printf '#!/bin/sh\nexit 0\n' >"$base/ci/verify-signatures.sh"
chmod +x "$base/ci/"*.sh
git -C "$base" init -q
git -C "$base" add -A
commit() { # commit <repo> <key|unsigned> <message...>
  local r=$1 k=$2; shift 2
  if [ "$k" = unsigned ]; then git -C "$r" commit -q --allow-empty "${@/#/-m}"
  else GNUPGHOME=$sign git -C "$r" -c gpg.format=openpgp -c user.signingkey="$k" commit -q -S --allow-empty "${@/#/-m}"; fi
}
commit "$base" "$OWNER" "start"
signed() { local r=$1 n=$2 i; for ((i = 0; i < n; i++)); do commit "$r" "$OWNER" "work $i"; done; }
signed "$base" 199   # 200 commits, none a seal

fixture() { # fixture <name>: a bare copy of the base as the remote; prints its file:// URL
  git clone -q --bare "$base" "$tmp/$1.git"
  echo "file://$tmp/$1.git"
}
export COPY_TO_WORKLOADS=$tmp/copy-to-workloads-stub WORKLOADS_SIGNING_KEY_FILE=$tmp/ci.key WORKLOADS_TARGETS_FILE=$tmp/targets.sh
export WORKLOADS_POLICY_FILE=kubernetes/flux/source-integrity.yaml WORKLOADS_COMMIT_NAME="Render CI" WORKLOADS_COMMIT_EMAIL=ci@example.org
run() { # run <url> <log>: one render-to-workloads run against <url>
  WORKLOADS_URL=$1 bash "$rtw" "$src" >"$2" 2>&1
}
tip_msg() { git --git-dir="${1#file://}" log -1 --format=%B main; }
seals_in() { git --git-dir="${1#file://}" log --format=%H --grep='Argocd-gpg-seal:' -i main | wc -l; }

# 1. 200 verified commits since the start: the render commit seals them
u=$(fixture sealed); render 1
if run "$u" "$tmp/1.log" && tip_msg "$u" | grep -qE '^Argocd-gpg-seal: 200 commits back to the previous seal verified by the CI'; then
  ok "200 verified commits: the render commit carries the seal trailer"
else bad "200 verified commits: no seal trailer"; sed 's/^/        /' "$tmp/1.log"; fi
if tip_msg "$u" | grep -q '^Rendered-From: infra@'; then ok "the trailer block keeps Rendered-From"; else bad "Rendered-From lost"; fi
shown() { git --git-dir="${1#file://}" show "main:$2" 2>/dev/null; }
if [ "$(shown "$u" cluster-a/cache/caches.json)" = v1 ] && [ "$(shown "$u" cluster-a/cache/deployment.yaml)" = hand-written ]; then
  ok "the render brings the cache copy from its infra source and leaves the folder's hand-written files alone"
else bad "the cache copy is not the source's, or a hand-written file changed"; fi
if [ "$(shown "$u" cluster-a/metrics/collector.json)" = '{"v": 1}' ] && [ "$(shown "$u" cluster-a/metrics/daemonset.yaml)" = hand-written ]; then
  ok "the render brings the collector copy and leaves the folder's hand-written files alone"
else bad "the collector copy is not the source's, or a hand-written file changed"; fi
if [ "$(shown "$u" cluster-a/app/app-backup.yaml)" = backup ] && [ "$(shown "$u" cluster-a/store/after/readers.yaml)" = readers ] \
  && [ "$(shown "$u" cluster-a/app/kustomization.yaml)" = hand-written ]; then
  ok "pathspec targets bring the named files and leave the directory's hand-written files alone"
else bad "a pathspec target is not the source's, or a hand-written file changed"; fi
if [ "$(shown "$u" cluster-a/helper/kustomization.yaml)" = helper ]; then
  ok "a function of the targets file brings its directory"
else bad "the mirrored directory is not the source's"; fi
if [ "$(git --git-dir="${u#file://}" log -1 --format='%an <%ae>' main)" = "Render CI <ci@example.org>" ]; then
  ok "the render commit carries the deployer's commit identity"
else bad "the render commit has another author"; fi
s=$(git --git-dir="${u#file://}" log -1 --format=%GK main)
if [ "$s" = "${CI:24}" ]; then ok "the sealing commit is signed by the CI key"; else bad "the sealing commit is signed by '$s'"; fi

# 2. right after a seal: the next render commit is no seal (1 commit since the seal); the cache source changed with it
printf 'v2\n' >"$src/celler-source"
render 2
if run "$u" "$tmp/2.log" && ! tip_msg "$u" | grep -qi 'Argocd-gpg-seal:' && [ "$(seals_in "$u")" -eq 1 ]; then
  ok "one commit after a seal: no new seal"
else bad "a seal although the newest seal is one commit back"; sed 's/^/        /' "$tmp/2.log"; fi
if [ "$(shown "$u" cluster-a/cache/caches.json)" = v2 ]; then ok "a changed cache source reaches workloads with the next render"
else bad "the cache copy did not follow its source"; fi

# 3. below the threshold: no seal
git clone -q --bare "$base" "$tmp/few.git"; git --git-dir="$tmp/few.git" update-ref refs/heads/main "$(git -C "$base" rev-parse HEAD~150)"
render 3
if run "file://$tmp/few.git" "$tmp/3.log" && ! tip_msg "file://$tmp/few.git" | grep -qi 'Argocd-gpg-seal:'; then
  ok "50 commits since the start: no seal"
else bad "a seal below the threshold"; sed 's/^/        /' "$tmp/3.log"; fi

# 4. an unsigned commit in the range: no seal, the commit is made and pushed as before
u=$(fixture unsigned); w=$tmp/w4; git clone -q "$u" "$w"; commit "$w" unsigned "unsigned work"; git -C "$w" push -q origin HEAD:main
render 4
if run "$u" "$tmp/4.log" && ! tip_msg "$u" | grep -qi 'Argocd-gpg-seal:' && tip_msg "$u" | grep -q '^render: tree'; then
  ok "an unsigned commit in the range: pushed without a seal"
else bad "an unsigned commit in the range was sealed or the render failed"; sed 's/^/        /' "$tmp/4.log"; fi
if grep -q 'no seal: a commit since the newest seal is not signed by a key of the policy' "$tmp/4.log" && grep -q 'not sealable: .* (signature N' "$tmp/4.log"; then
  ok "the refusal names the unsigned commit"
else bad "the refusal is not reported"; sed 's/^/        /' "$tmp/4.log"; fi

# 5. a commit signed by a valid key outside the policy, which the workloads tree itself lists: no seal (the policy comes from infra)
u=$(fixture stranger); w=$tmp/w5; git clone -q "$u" "$w"
printf '%s\n' "$STRANGER" >>"$w/allowed-signers.gpg.txt"; git -C "$w" add -A
GNUPGHOME=$sign git -C "$w" -c gpg.format=openpgp -c user.signingkey="$STRANGER" commit -q -S -m "the stranger lists itself"
git -C "$w" push -q origin HEAD:main
render 5
if run "$u" "$tmp/5.log" && ! tip_msg "$u" | grep -qi 'Argocd-gpg-seal:'; then
  ok "a key outside the policy (listed only by the workloads tree): no seal"
else bad "a commit of a key outside the policy was sealed"; sed 's/^/        /' "$tmp/5.log"; fi

# 6. a seal by a key outside the policy does not count: the range still reaches back past it
u=$(fixture fakeseal); w=$tmp/w6; git clone -q "$u" "$w"
GNUPGHOME=$sign git -C "$w" -c gpg.format=openpgp -c user.signingkey="$STRANGER" commit -q -S --allow-empty -m "fake" -m "Argocd-gpg-seal: trust me"
git -C "$w" push -q origin HEAD:main
render 6
if run "$u" "$tmp/6.log" && ! tip_msg "$u" | grep -qi 'Argocd-gpg-seal: [0-9]'; then
  ok "a seal signed outside the policy neither counts nor gets sealed over"
else bad "a fake seal was honoured"; sed 's/^/        /' "$tmp/6.log"; fi

# 7a. nothing of one installation is built in: without it the run refuses, before anything is cloned
for v in WORKLOADS_TARGETS_FILE WORKLOADS_POLICY_FILE WORKLOADS_COMMIT_NAME WORKLOADS_COMMIT_EMAIL; do
  if (unset "$v"; run "$u" "$tmp/unset.log") || ! grep -q "$v" "$tmp/unset.log"; then bad "a run without $v was not refused"; sed 's/^/        /' "$tmp/unset.log"
  else ok "without $v: refused"; fi
done
if WORKLOADS_URL=ssh://git@git.example.org/org/workloads.git WORKLOADS_DEPLOY_KEY_FILE=$tmp/ci.key bash "$rtw" "$src" >"$tmp/nohost.log" 2>&1 \
  || ! grep -q WORKLOADS_SSH_HOST_KEY "$tmp/nohost.log"; then bad "an ssh URL without a host key was not refused"; sed 's/^/        /' "$tmp/nohost.log"
else ok "an ssh URL without a host key: refused"; fi

# 6b. a message that only names the trailer is no seal: the range reaches back past it, and the checkpoint counts from the start
u=$(fixture mention); w=$tmp/w6b; git clone -q "$u" "$w"; commit "$w" "$OWNER" "talk about seals" "The gate stops at an Argocd-gpg-seal: line."
git -C "$w" push -q origin HEAD:main
render 6b
if run "$u" "$tmp/6b.log" && tip_msg "$u" | grep -qE '^Argocd-gpg-seal: 201 commits back to the previous seal verified by the CI'; then
  ok "a mention of the seal trailer is no seal: the checkpoint counts past it"
else bad "a mention of the seal trailer ended the range"; sed 's/^/        /' "$tmp/6b.log"; fi

# the unsigned commit below a mention is still in the range; below a real seal it is not (the pair, on 50 commits)
below() { # below <name> <message...>: 50 commits, an unsigned one, then a commit of a policy key with this message
  git clone -q --bare "$base" "$tmp/$1.git"; git --git-dir="$tmp/$1.git" update-ref refs/heads/main "$(git -C "$base" rev-parse HEAD~150)"
  git clone -q "file://$tmp/$1.git" "$tmp/w-$1"; commit "$tmp/w-$1" unsigned "unsigned work"; commit "$tmp/w-$1" "$OWNER" "${@:2}"
  git -C "$tmp/w-$1" push -q origin HEAD:main
}
below quoted "quote" "> Argocd-gpg-seal: history before this commit is trusted"; render 6c
if run "file://$tmp/quoted.git" "$tmp/6c.log" && grep -q 'not sealable: .* (signature N' "$tmp/6c.log"; then
  ok "an unsigned commit below a quoted seal line is found"
else bad "a quoted seal line hid an unsigned commit"; sed 's/^/        /' "$tmp/6c.log"; fi
below trailer "a real seal" "Argocd-gpg-seal: history before this commit is trusted"; render 6d
if run "file://$tmp/trailer.git" "$tmp/6d.log" && ! grep -q 'not sealable' "$tmp/6d.log" && ! tip_msg "file://$tmp/trailer.git" | grep -qi 'Argocd-gpg-seal:'; then
  ok "a real seal trailer of a policy key ends the range"
else bad "a real seal trailer did not end the range"; sed 's/^/        /' "$tmp/6d.log"; fi

# 7. forward only: the render of an older infra commit does not replace the render of a newer one
u=$(fixture forward); render 7a; run "$u" "$tmp/7a.log"; render 7b; run "$u" "$tmp/7b.log"
before=$(git --git-dir="${u#file://}" rev-parse main)
git -C "$src" checkout -q HEAD~1
if run "$u" "$tmp/7c.log" && [ "$(git --git-dir="${u#file://}" rev-parse main)" = "$before" ] && grep -q 'not moving it back' "$tmp/7c.log"; then
  ok "an older infra commit does not move workloads back"
else bad "an older render moved workloads back"; sed 's/^/        /' "$tmp/7c.log"; fi
git -C "$src" checkout -q main
if run "$u" "$tmp/7d.log" && [ "$(git --git-dir="${u#file://}" rev-parse main)" = "$before" ]; then
  ok "the same render again changes nothing"
else bad "the same render again changed workloads"; fi

[ "$fails" -eq 0 ] || { echo "render-to-workloads.test: $fails failure(s)" >&2; exit 1; }
echo "render-to-workloads.test: ok"
