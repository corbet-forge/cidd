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
worker = "site"                    # must equal release.json worker_name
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

## The run

`cidd deliver --forge <url> --repo <owner/name> --commit <40hex> --target <name> --run <id> --wrangler <path>
--credentials-dir <dir> --state-dir <dir> --forge-token-file <file> [--dry-run]`

Each step is recorded in the journal with time (RFC 3339 UTC), ok flag and detail:

1. **lock**: takes the exclusive blocking lock `<state-dir>/<owner>__<name>__<target>.lock`.
2. **declaration**: reads and validates `.ci/delivery.toml` at the commit, finds the target, requires driver
   `cloudflare-worker`.
3. **first activation**: no `approved` means outcome `awaiting_first_activation`, pending status, exit 0, nothing else.
4. **release**: fetches `release.json`, `SHA256SUMS` and `bundle.tar.gz` from the generic package registry, verifies
   the sums and the release metadata (`kind`, `program`, `commit`, `worker_name`, bundle hash and size), unpacks into
   a fresh temp dir refusing absolute paths, `..`, symlinks, hardlinks and device files, verifies every file against
   `release.json`, and requires `wrangler.json` with `workers_dev = false` and no routes.
5. **current**: reads the Worker's deployments; the newest deployment must have exactly one version at 100% and no
   split traffic. A gradual deployment in progress is refused. No deployments means the Worker has never been
   deployed.
6. **upload**: runs `<wrangler> versions upload --config wrangler.json --tag <commit[0..12]> --message <run>` in
   the unpacked directory with a clean environment (only `PATH`, a temporary `HOME`, `CLOUDFLARE_API_TOKEN`,
   `CLOUDFLARE_ACCOUNT_ID`, `WRANGLER_SEND_METRICS=false`, `WRANGLER_HIDE_BANNER=true`, `CI=1`,
   `WRANGLER_OUTPUT_FILE_PATH`). The new version id is read only from the `"type":"version-upload"` ND-JSON line in
   that output file. With `--dry-run`, adds `--dry-run`, stops after this step with outcome `dry_run`, writes no
   status and no journal upload, and prints the journal to stdout.
7. **stage**: with a previous version, posts deployment `[{old, 100}, {new, 0}]` so the override header reaches the
   new version. Without a previous version the stage is skipped and noted: no zero-percent stage is possible.
8. **verify**: sends every check to the new version with
   `Cloudflare-Workers-Version-Overrides: <worker>="<new version id>"` (or without the header when there is no
   previous version), retrying each check up to 5 times, 3 seconds apart.
9. **promote**: direct posts `[{new, 100}]`; gradual `p` posts `[{new, p}, {old, 100-p}]`, verifies three more times
   without the header, then posts `[{new, 100}]`.
10. **after promote**: verifies again without the override header.
11. **journal**: PUTs `delivery-<target>-<run>.json` to the generic package registry and sets commit status
    `delivery/<target>`.

### Outcomes

- `delivered`: success; status `success` with `<worker> <new id short> live`.
- `awaiting_first_activation`: no approval; status `pending` with that description; exit 0.
- `dry_run`: dry run stopped after upload; no status and no journal upload; journal printed to stdout; exit 0.
- `stopped`: verification failed before promotion; old version restored at 100%, status `failure`.
- `rolled_back`: verification failed during or after promotion; old version restored at 100%, status `failure`.
- `failed_no_previous`: failure with no old version to restore; status `failure`.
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

## Note on `cidf`

The current `cidf` branch has no generic package `package_get`/`package_put` methods and no blocking feature, so
`cidd` defines a small local `Store` trait with the same two operations, an in-memory fake in tests and an HTTP
implementation over `cidf`'s ureq-backed `Http` client.
