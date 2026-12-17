# cidd

`cidd` delivers a published release to its target, proves the target serves it, records the run in a journal and
commit status, and rolls back when verification fails. Its first driver is `cloudflare-worker`.

It runs without a repository checkout, never runs repository code, and holds the provider credential only in
memory. The delivery logic is built over small traits so tests run against fakes with no network and no real
Cloudflare account.

## Declaration: `.ci/delivery.toml`

`cidd` reads `.ci/delivery.toml` from the forge at the commit. Unknown keys are refused, `schema` must be `1`, target,
program, worker and credential names must match `[a-z0-9-]+`, `account` must be 32 hex characters, check URLs must be
`https`, and every target needs at least one check.

```toml
schema = 1

[[target]]
name = "site"                      # commit status "delivery/site", journal file names
driver = "cloudflare-worker"
program = "site"                   # release package name
account = "0123456789abcdef0123456789abcdef"
worker = "site"                    # must equal release.json worker_name and wrangler.json name
credential = "cloudflare-deploy"   # a name only, resolved from --credentials-dir
ring = "direct"                    # "direct" or { gradual = 10 } (1..=99)
approved = { by = "owner", on = "2026-12-17", register = "decisions/2026-12-17.md#site" }

[[target.check]]
url = "https://site.example.com/"
expect = 200
contains = "<title>"
```

Without `approved` the target has never been delivered: the run records `awaiting_first_activation`, sets the commit
status to pending with that description, and exits 0 without uploading or deploying anything.

## Checking declarations in CI

A product repository can check its declarations in ordinary CI without a credential or network access to any
provider:

```sh
cidd check --repo-root .
```

It reads only files under the repository root and runs only the wrangler config reader through `node`. It reports
every problem it finds, one line each, and exits 1 if there are any, 0 if there are none. On success it prints
`ok: <n> targets, <m> programs`; a repository without `.ci/delivery.toml` prints `ok: no delivery targets` and exits 0.

It checks:

1. `.ci/delivery.toml` exists and parses with `decl.rs` (schema, unknown keys, names, account, `https` checks and at
   least one check per target).
2. `.ci/release.toml` parses with `cidr`'s reader.
3. Every target's `program` is declared in `.ci/release.toml` with kind `"worker"`, and target names are unique.
4. For every such program, `cidr::worker::resolve` succeeds (`workers_dev` and `preview_urls` off, no unknown keys
   with values) and the resolved worker name equals the target's `worker`.
5. If a target has `approved`, `by`, `on` and `register` are non-empty and `on` is a date `YYYY-MM-DD`.
6. Migrations are not checked yet: the declaration schema does not have `[[target.migration]]`; that check will
   require the named file to exist and record its sha256.

## The run

`cidd deliver --forge <url> --repo <owner/name> --commit <40hex> --target <name> --run <id> --wrangler <path>
--credentials-dir <dir> --state-dir <dir> --forge-token-file <file> [--dry-run] [--expect-sums <file>]`

Each step is recorded in the journal with time (RFC 3339 UTC), ok flag and detail:

1. **lock**: takes the exclusive blocking lock `<state-dir>/<owner>__<name>__<target>.lock`.
2. **declaration**: reads and validates `.ci/delivery.toml` at the commit, finds the target, requires driver
   `cloudflare-worker`.
3. **first activation**: no `approved` means outcome `awaiting_first_activation`, pending status, exit 0, nothing else.
4. **current**: reads the Worker's deployments; the newest deployment must have exactly one version at 100% and no
   split traffic. A gradual deployment in progress is refused. No deployments means the Worker has never been
   deployed.
5. **supersede**: reads the live version's commit from `version_commit` (the first word of its `workers/message`
   annotation, when that word is 40 hex). If it equals this run's commit, the run stops with outcome `already_live`
   and status success `<worker> already live`; nothing is uploaded. If this run's commit is an ancestor of the live
   commit (`is_ancestor`), the run stops with outcome `superseded` and status success
   `superseded by <live commit first 12>`, and nothing is uploaded. A hand-deployed live version (no commit in its
   message), or a live commit that is not a descendant of this run's commit, continues.
6. **release**: fetches `release.json`, `SHA256SUMS` and `bundle.tar.gz` from the forge's generic package registry
   (through `cidf`), verifies the sums and the release metadata (`kind`, `program`, `commit`, `worker_name`, bundle
   hash and size), unpacks into a fresh temp dir refusing absolute paths, `..`, symlinks, hardlinks and device files,
   verifies every file against `release.json`, and requires `wrangler.json` whose `name` equals the target's
   `worker`, with `workers_dev = false`, `preview_urls = false` and no routes. Routes declared by `release.json`
   (`routes_declared`) are not refused: routes and custom domains are held by OpenTofu, and the journal's `release`
   step records them as a note.

   With `--expect-sums <file>`, the file lists `<sha256>  <name>` for `bundle.tar.gz`, `release.json` and
   `SHA256SUMS` as recorded by the operator's own build. Each fetched file's sha256 must equal its line and all
   three lines must be present; otherwise the run fails at step `release` with
   `release bytes differ from the build journal`.
7. **upload**: runs `<wrangler> versions upload --config wrangler.json --tag <commit[0..12]> --message "<full commit>
   <run>"` in the unpacked directory with a clean environment (only `PATH`, a temporary `HOME`,
   `CLOUDFLARE_API_TOKEN`, `CLOUDFLARE_ACCOUNT_ID`, `WRANGLER_SEND_METRICS=false`,
   `WRANGLER_HIDE_BANNER=true`, `CI=1`, `WRANGLER_OUTPUT_FILE_PATH`). The run is truncated so the whole message is
   at most 100 characters; the full commit stays. The new version id is read only from the
   `"type":"version-upload"` ND-JSON line in that output file. With `--dry-run`, adds `--dry-run`, stops after this
   step with outcome `dry_run`, writes no status and no journal upload, and prints the journal to stdout.
8. **stage** (with a previous version): posts deployment `[{old, 100}, {new, 0}]` so the override header reaches the
   new version.
9. **verify**: with a previous version, sends every check to the new version with
   `Cloudflare-Workers-Version-Overrides: <worker>="<new version id>"`, retrying each check up to 5 times,
   3 seconds apart. Without a previous version the stage is skipped and noted: no zero-percent stage is possible, so
   the new version is deployed first, then verified without the override header (an uploaded version takes no
   traffic until a deployment names it).
10. **promote**: direct posts `[{new, 100}]`; gradual `p` posts `[{new, p}, {old, 100-p}]`, verifies three more times
    without the header, then posts `[{new, 100}]`. A never-deployed Worker is deployed `[{new, 100}]` before its
    checks; if those checks fail the outcome is `failed_no_previous`.
11. **after promote**: with a previous version, verifies again without the override header.
12. **journal**: PUTs `delivery-<target>-<run>.json` to the generic package registry and sets commit status
    `delivery/<target>`.

### Outcomes

- `delivered`: success; status `success` with `<worker> <new id short> live`.
- `awaiting_first_activation`: no approval; status `pending` with that description; exit 0.
- `dry_run`: dry run stopped after upload; no status and no journal upload; journal printed to stdout; exit 0.
- `already_live`: the live version's commit equals this run's commit; status `success` with `<worker> already live`;
  nothing uploaded; exit 0.
- `superseded`: this run's commit is an ancestor of the live commit; status `success` with
  `superseded by <live commit first 12>`; nothing uploaded; exit 0.
- `stopped`: verification failed before promotion; old version restored at 100%, status `failure`.
- `rolled_back`: verification failed during or after promotion; old version restored at 100%, status `failure`.
- `failed_no_previous`: failure with no old version to restore; the journal records that there is nothing to roll
  back to; status `failure`.
- `failed`: earlier refusal or infrastructure failure after the declaration was read; status `failure`.

The journal is always uploaded and the status set on failures too, except on a dry run.

## Rollback by hand

`cidd rollback --forge <url> --repo <owner/name> --commit <commit of the current version> --target <name> --run <id>
--credentials-dir <dir> --state-dir <dir> --forge-token-file <file>`

Reads the deployments, finds the previous deployment whose version differs from the current 100% version, deploys it
at 100%, verifies the target's checks without the override header, and journals outcome `rolled_back_by_hand` with
status success.

## Credentials

`credential = "<name>"` is resolved only as the file `<credentials-dir>/<name>` (systemd's
`$CREDENTIALS_DIRECTORY` on a host, a temp dir in CI). The file is read into memory and one trailing newline is
trimmed. Group- or world-accessible files (`mode & 0o077 != 0`) are refused, for both the provider credential and
the forge token file.

The value is wrapped in a type whose `Debug` and `Display` print `[redacted]`. It never appears in argv, logs,
journals, errors or request URLs; the provider token goes only in the `Authorization: Bearer` header and the forge
token only in `Authorization: token`.

## What it never does

- It never runs repository code or needs a checkout.
- It never puts a credential in argv, a log line, a journal, an error string or a URL.
- It never accepts a credential file readable by group or others.
- It never accepts a bundle with absolute paths, `..`, symlinks, hardlinks or device files.
- It never deploys a release whose checksums, metadata, worker name or `wrangler.json` disagree with the declaration.
- It never overwrites a gradual deployment in progress or verifies only through the override header.
- It never touches another target: one exclusive lock per target.
