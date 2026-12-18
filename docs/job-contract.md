# The delivery unit: contract for the pipeline (ccid) and the host

Delivery takes the same shape as publication. The pipeline job builds, tests and creates the release with the job
token; **no provider token is an Actions secret**. The job's last step starts a unit on the delivery host. The unit
holds the Cloudflare token and the package-write token as credential files and runs `cidd`. The unit is not
deployed yet; this page is what it and the pipeline must provide. The behaviour of `cidd` itself is in the README.

## The two units (the route where a host exists)

| Unit | Holds | Is given | Does | Never |
|---|---|---|---|---|
| **build unit** | no credential | the request (repository, commit, program): a pointer | re-checks the gates itself (commit on `main`, SSH-signed by an allowed key, every required CI status green), builds the release, writes `release.json`, `SHA256SUMS` and `bundle.tar.gz` into a spool directory only it can write | reaches a provider; is trusted by the delivery unit for anything but the bytes of its own spool |
| **delivery unit** | `cloudflare-token`, `forge-token`, `package-token` (credential files); the permit's fetch key | the same pointer, the spool path (`--bundle-dir`) and the build unit's account (`--bundle-owner`) | checks the gates again, then runs `cidd deliver` with `source = "spool"` in the permit: reads the spool (never writes it), verifies the sums, that `release.json` names the commit, program and Worker of the permit, the bindings, and only then opens `cloudflare-token` | runs repository code; builds; writes into the spool |

`cidd` accepts the spool only if the path has no symlink, the directory, its parents and the three files are owned by
root or the build unit's account and not writable by group or others (a sticky parent is accepted), and each file is a
regular file with one link. What `cidr worker build` writes into its output directory is exactly this layout; `cidr::fixture` builds one small release with the real build, and both test suites (cidr's from the writer's side, cidd's `what_cidr_worker_build_writes_passes_every_spool_check` and `a_release_built_by_cidr_worker_build_is_delivered_from_its_spool`) use it, so the two cannot drift apart unnoticed.

`source = "release"` (forge release assets, with the `sums`, `release-sums/<tag>` and
`release_authors` settings) is the declared weaker option for a deployment without a host unit; `source = "package"`
is strict. Ranking: **spool** (strictest: no job token can touch what is delivered) > **package** (only the
package-token holder writes) > **release** (weaker: every workflow run of the repository may write releases).

## What the pipeline job must do (for `source = "release"`)

| Step | Rule |
|---|---|
| build and test | in the job, which holds no provider token (no Cloudflare token, no package-write token, no `fetch` key besides ccid's own) |
| release | created for the commit with the job token, as a **forge release `delivery-<program>-<commit>` of the product repository with the assets `release.json`, `SHA256SUMS` and `bundle.tar.gz`** (the job token can create releases and assets in its own repository, but cannot write generic packages); the permit then says `source = "release"` for the target. Releases in the generic package registry (`source = "package"`, the default) stay supported |
| statuses | the release job's commit status is the one named in the permit's `required_statuses` (the context as Forgejo writes it, e.g. `ci / release (push)`); it must be `success` before the unit is started, and `cidd` checks it again |
| start | the last step starts one unit instance per (commit, target). How is the pipeline's side (not decided yet); a rollback is the same start with `cidd rollback` |

The job needs no `GITHUB_*` facts passed on: `cidd` takes the commit and the target on its command line, and when
`GITHUB_EVENT_NAME` and `GITHUB_REF` are present (a job runner) it checks them, when absent (a unit) the commit's
place on `main`, its signature and the required statuses carry the guard.

## Command line the unit runs

```
cidd deliver  --forge <https url> --repo <owner/name> --commit <40 lower hex> --target <name> --run <id>
              --permit-repo <ssh://git@host[:port]/owner/name.git> [--expect-sums <file>]
              [--bundle-dir <spool> --bundle-owner <account|uid>]
              [--credentials-dir <dir>] [--deadline-secs <n=120>] [--dry-run]
cidd rollback --forge <https url> --repo <owner/name> --commit <40 lower hex> --target <name> --run <id>
              --permit-repo <ssh url> --to-version <version id> [--credentials-dir <dir>] [--deadline-secs <n>]
```

| Argument | Value |
|---|---|
| `--forge` | the forge's https address; it must be a Forgejo (or Gitea): the gates read branch heads and signatures from that API |
| `--repo`, `--target` | the delivered repository and the target of its `.ci/delivery.toml` |
| `--commit` | the commit of the release. A rollback: the commit of the current version (it names where the journal and status are written, not the version rolled back to) |
| `--run` | unique per start (the journal is an immutable generic package file): for example the release's id plus the attempt |
| `--permit-repo` | the product family's private declarations repository, as an `ssh://` URL (only that form is accepted) |
| `--expect-sums` | sums from something the release does not control (job mode, tests). **Whether it is mandatory is the permit's decision per target**: `sums = "external"` (default) requires it; `sums = "release"` lets a unit omit it, the release's own `SHA256SUMS` being the reference (see "What is trusted") |
| `--bundle-dir`, `--bundle-owner` | for `source = "spool"`: the build unit's spool (absolute path, no symlink) and the account that owns it (name or numeric uid); the two go together |
| `--credentials-dir` | default `$CREDENTIALS_DIRECTORY` |

## Credentials and environment of the unit

| What | How | Notes |
|---|---|---|
| Cloudflare token | file `cloudflare-token` in the credentials directory (`LoadCredential=`) | read **only after every gate** has passed; mode must not allow group or others |
| forge token | file `forge-token` | reads the repository, the release, branches, commit signatures and statuses; sets commit statuses |
| package-write token | file `package-token` (optional; the forge token is used when absent) | writes the journal. The job token cannot write packages (tested), so this is a separate credential |
| declarations repository key | read-only deploy key as a file, used through `Environment=GIT_SSH_COMMAND=ssh -i %d/<key> -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes -o UserKnownHostsFile=<pinned known_hosts>` | `GIT_SSH_COMMAND` is required; there is no fallback to an ambient ssh |
| environment variables `CIDD_CLOUDFLARE_TOKEN`, `CIDD_FORGE_TOKEN`, `CIDD_PACKAGE_TOKEN` | **tests and development only**, used only when there is no credentials directory | with a directory, a missing file is an error: no fallback to the environment |
| `TimeoutStopSec=300` | the unit | one rollback needs at most 300 s; SIGTERM makes `cidd` roll the new version back |

## What `cidd` verifies, in this order, before it reads `cloudflare-token`

1. the event and ref, when a job runner provided them (`push` or `workflow_dispatch`, `refs/heads/main`);
2. the commit is the head of `main` or an ancestor of it;
3. the permit, read with git over SSH from the declarations repository's `main` (`delivery/<repository name>.toml`);
4. the commit's signature is verified by the forge, is an SSH signature, and its key is in the permit's
   `allowed_signers`;
5. every context in the permit's `required_statuses` is `success` on the commit (not for a rollback);
6. the target has a permit row and its `first_activation` line;
7. the declaration `.ci/delivery.toml` at the commit and its agreement with the permit;
8. the release (from the source the permit names; for `release` it exists, is not a draft and its creator is
   recorded): `SHA256SUMS` is read first (and held to `--expect-sums` when that is given), `release.json` and
   `bundle.tar.gz` match it, `release.json` names the same commit, program and Worker, the release metadata and the bundle's files (size caps, no dotfiles, no links);
9. the bindings and settings of the release against the permit.

A refusal in 1 to 5 sets a failure status `refused: <reason>` and writes no journal; a refusal in 6 to 9 writes a
journal and a status. None of them reads the token file (a test runs each with an unreadable token file and checks
that it was never opened).

## What is trusted

In the host-unit shape there is no trusted channel from the run to the unit: the request a job writes is an
untrusted claim (the request directory is writable by every job of the runner account), so sums passed in a request
file are no better than sums in the release. The unit therefore treats the request as a **pointer** (repository,
commit, target) and derives or verifies everything else itself:

| What | How |
|---|---|
| the commit is on `main`, signed by an allowed key, and has the required CI statuses green | the unit reads them from the forge with its own `forge-token` (gates 2, 4, 5) |
| the permit | the declarations repository's `main`, over git and SSH (gate 3) |
| `release.json`, `SHA256SUMS`, `bundle.tar.gz` | the release `delivery-<program>-<commit>`. **Whoever can write that repository's releases (its writers, and any job of that repository through the job token) can replace all three consistently, and the unit cannot tell.** That set is wider than the set that can land a commit on `main`: it includes every workflow run of the repository, on any branch, whose job token may write releases (a dependency's build script in a bot's branch run among them), whereas `main` also needs a commit signed by an allowed key. `source = "package"` is stricter: only the holder of the package-write token can write there |
| what the unit does bind | `release.json` names the same commit, program and Worker as the tag, the request and the permit; the files agree with each other; the release exists, is not a draft, and its creator is recorded in the journal's `source` step; and it is delivered only for a commit on `main`, signed and green |

The permit's `sums` setting decides, per target, whether the release's own sums are enough (`"release"`, explicit, for
a unit) or an outside copy is mandatory (`"external"`, the default), so a caller cannot choose the weaker level by
leaving out `--expect-sums`.

**`required_statuses` must name the release job's own status** (the one that turns `success` after the assets are
uploaded): `cidd` refuses a release whose assets are newer than the newest required success, so a required job that
finishes before the assets exist makes every delivery fail. For `source = "release"` the permit should always set
`release_authors`; an empty list accepts any creator. A status list that may be incomplete is refused (the client reports a
cut list or a forge total beyond the rows read, and 1000 or more rows are refused as a fallback; a conflicting status could
hide behind junk).

**The binding the release job must write (`source = "release"`).** After it publishes the release, the job sets a commit
status on the delivered commit: context **`release-sums/<tag>`** (the release's own tag, here
`release-sums/delivery-<program>-<40 hex commit>`; at most 255 characters), state `success`, description
**`sha256:<lower-case hex SHA-256 of the SHA256SUMS bytes>`** (for example `sha256:9f86d081...`, 64 hex digits). One commit can hold several releases, each bound under its own
tag's context; `cidd` reads only the context of the tag it delivers and ignores the others. `cidd`
requires every status of that context on the commit to carry the digest of the `SHA256SUMS` it fetched, and at least
one to be `success`. Statuses cannot be deleted on the forge, so a later replacement of the release can only add a
conflicting status and the delivery is refused: **tamper-evident, not tamper-proof**, because the same job token can
write both. `cidd` also refuses when any of the three assets was created after the newest required status turned
`success`. The permit's `release_authors` (optional) list the accounts whose releases are accepted. The earlier note
stands: the release job records the digest of `SHA256SUMS` as the description of
a commit status on the `main` commit and the unit compares it. A status can be set by anyone with a write token, so
it is the same trust set.

## The journal

`delivery-<target>-<run>.json` is written as a **generic package file** (`owner/program/commit/...`) with the
unit's `package-token`, and the commit status `delivery/<target>` with the forge token. It is not an asset of the
release: a job can write release assets, so a journal there could be forged; the job token cannot write packages.

## Outcomes and exit codes

| Outcome | Exit | Meaning |
|---|---|---|
| `delivered`, `already_live`, `superseded`, `dry_run`, `rolled_back_by_hand` | 0 | done or nothing to do |
| `not_permitted`, `not_activated` | 0 | nothing delivered: the commit status `delivery/<target>` is `pending` with `awaiting the permit` or `awaiting first activation`; surface it in the run summary |
| `refused`, `failed`, `stopped`, `rolled_back`, `rollback_failed`, `interrupted` | 1 | nothing delivered or rolled back |
| bad arguments, a missing credential file or variable | 1 | nothing written |

## Open points

- How the job starts the unit (the request is an untrusted pointer: repository, commit, target, run).
- Whether the unit's account may allow-list release creators (today the creator is only recorded in the journal).
- The fetch key for the declarations repository on the host: a credential file plus a pinned `known_hosts`.
- The exact status context of the release job (`required_statuses`) as Forgejo names it.
- The first real run (the pilot) checks: the forge token can set statuses and read the release; the package token
  can write generic packages; Forgejo's `branches/main` and `git/commits/<sha>` answers have the shape the gates
  read; the permit file exists with `allowed_signers`, `required_statuses` and the target's `first_activation`.
