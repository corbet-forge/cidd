# cidd

`cidd` delivers a published release to its target, proves the target serves it, records the run in a journal and
commit status, and rolls back when verification fails. Its first driver is `cloudflare-worker`.

It runs without a repository checkout and holds the provider credential only in memory. `deliver`, `rollback`
and `probe` never run repository code; `check` does run the repository's own wrangler through `node` (see
"Checking declarations in CI" below). The delivery logic is built over small traits (`cidf::Api`,
`cloudflare::Provider`, `uploader::Uploader` and `cidf::Http`) so tests run against fakes with no network and no
real Cloudflare account.

## The operator's permit

Where a release may go is decided by an operator-owned JSON permit passed with `--permit <file>`, never by a
repository. Unknown keys are refused at every level (`deny_unknown_fields`). A permit contains only what the
operator permits: the repository and target, the program, the account, the Worker, the credential name, the
bindings a release may use, and the hosts checks may call.

```json
{"schema":1,"targets":[{
  "repository":"owner/name","target":"site","program":"site",
  "account":"0123456789abcdef0123456789abcdef","worker":"site","credential":"cloudflare-deploy",
  "bindings":{
    "plain_text":true,"json":true,"assets":true,"version_metadata":true,"ai":false,
    "d1":["<database id>"],"kv":["<namespace id>"],"r2":["<bucket>"],"services":["<worker>"],
    "queues":["<queue>"],"analytics_engine":["<dataset>"],
    "durable_objects":[{"class_name":"X","script_name":null}]
  },
  "hosts":["site.example.com"]
}]}
```

Worker names must match `^[a-z][a-z0-9-]{0,62}$` (the version override header is an RFC 8941 dictionary whose
keys start with a letter). The permit entry is the first activation: there is no `approved` field in the
repository's declaration.

A target with no permit entry is not activated: the run records outcome `not_permitted`, sets the commit status
to pending with `awaiting the operator's permit`, uploads the journal, and does nothing else.

Bindings are read in the exact shape wrangler writes; an unknown key or a second id on a binding is refused. A
service binding's `entrypoint` or `environment` is refused, as is an R2 `jurisdiction` or queue consumers.

## Declaration: `.ci/delivery.toml`

`cidd` reads `.ci/delivery.toml` from the forge at the commit. It contains only what the product owns: per target
`name`, `driver`, `program`, optional `identity` (a path, default `/__release.txt`), and `checks` (`url`, `expect`,
`contains`). Unknown keys are refused, including the old operator keys `account`, `worker`, `credential`,
`approved` and `ring`. `schema` must be `1`, names match `[a-z0-9-]+`, check URLs must be `https`, and every
target needs at least one check.

```toml
schema = 1

[[target]]
name = "site"                      # commit status "delivery/site", journal file names
driver = "cloudflare-worker"
program = "site"                   # must equal permit.program
identity = "/__release.txt"        # optional, default; proves which version answers

[[target.check]]
url = "https://site.example.com/"  # https, host must be in permit.hosts
expect = 200
contains = "<title>"
```

Before any release work, the run requires: `permit.program == target.program`; `release.json`'s `worker_name ==`
`wrangler.json`'s `name == permit.worker`; every binding in `wrangler.json` is permitted (`permitted_bindings`
returns the filtered binding sections the uploader receives, and names any binding not in the permit); and every
check URL's host is in `permit.hosts`.

## Checking declarations in CI

A product repository can check its declarations in ordinary CI without a credential or network access to any
provider:

```sh
cidd check --repo-root .
```

**`cidd check` runs repository code.** `cidr::worker::resolve` runs `node read-config.mjs` in the program
directory, and that script resolves and imports the repository's own `wrangler` from `package.json` /
`node_modules`. The child keeps the environment except for six Cloudflare variables, so any other token in that
environment is readable by the repository's JavaScript. Run `cidd check` only in the product's own CI, where the
repository's code runs anyway. Never run it on a delivery host, and never where the Cloudflare token or the
operator's forge token exists.

It reads only files under the repository root and reports every problem it finds, one line each, exiting 1 if
there are any, 0 if there are none. On success it prints `ok: <n> targets, <m> programs`; a repository without
`.ci/delivery.toml` prints `ok: no delivery targets` and exits 0.

It checks:

1. `.ci/delivery.toml` exists and parses with `decl.rs` (schema, unknown keys, names, `https` checks and at least
   one check per target).
2. `.ci/release.toml` parses with `cidr`'s reader.
3. Every target's `program` is declared in `.ci/release.toml` with kind `"worker"`, and target names are unique.
4. For every such program, `cidr::worker::resolve` succeeds (`workers_dev` and `preview_urls` off, no unknown keys
   with values) and the resolved worker name matches `^[a-z][a-z0-9-]{0,62}$`. If a program has no assets and uses
   the default identity path, the target must declare an explicit `identity`.
5. Delivery's own gates on the resolved configuration: `permitted_bindings` with a permit that allows every
   resource but still refuses unknown keys, binding shapes and Worker settings (so `observability`, `triggers`,
   `limits`, `placement`, `upload_source_maps`, `rules`, `preview_id`, `preview_database_id`, a Durable Object
   `environment`, a service `environment` and the like fail here as they do at delivery); the upload shape
   (`main`, `compatibility_flags`, the assets configuration); the requirement that `compatibility_date` is present;
   and the dotfile rule over the program's configured assets directory (for example `assets` or `public`,
   which cidr copies to `assets/`), with `.well-known` allowed.
6. Migrations are not checked yet: the declaration schema does not have `[[target.migration]]`; that check will
   require the named file to exist and record its sha256.

## Probing Cloudflare's API

```
cidd probe --account <32 hex> --credential-file <path> [--name cidd-probe-<8 hex>]
```

`cidd probe` writes to the provider, so it needs the owner's explicit yes before it is run, once, against a scratch Worker. It creates only a Worker named `cidd-probe-*` (the default is `cidd-probe-` plus 8 random lowercase hex characters), proves with a GET first that no Worker of that name exists, and never overwrites or deletes an existing Worker. It never adds a route and never enables workers.dev or preview URLs.

The scratch Worker holds a small module. Its subdomain state is read with a GET before the disabling POST (recording the default after create) and read again with a GET after the POST (recording the disabled state). The probe receives two uploaded versions (the second with two static assets to exercise the assets upload session), and is deployed at `[v1 100]` and then `[v1 100, v2 0]`. If zero percent is refused, the refusal is recorded and the probe continues without staging; it never falls back to a fractional 99.99/0.01 split. The probe reads back the version annotations and deployment percentages to record:

- whether a 0% stage is accepted, or its Cloudflare error; a refusal is recorded and the run continues without a fallback stage;
- for `deploy_v1` and `stage_zero`, the POST `/deployments` answer and the newest entry of the next GET `/deployments` side by side, with `same_representation` comparing the ids, the versions as a set, and the `created_on` strings;
- Cloudflare's error code for a GET of the missing script, from the preflight 404 and from the post-delete verifying GET;
- where the tag and message annotations appear in the version JSON and whether `Cloudflare::version_commit` finds the message;
- what the assets upload session accepted, which buckets it asked for, and whether the completion JWT came back;
- whether deployment percentages come back as integers or fractions;
- the workers.dev and preview state before and after the disabling POST.

The interrupt flag is checked between steps and between the requests inside a multi-request step, including the session, bucket upload and version upload requests of `upload_v2`. It always deletes the scratch Worker it created, on success, on a failed step, and on SIGINT/SIGTERM, with a plain `DELETE` (no `?force=true`: the scratch Worker has no Durable Objects or references) followed by a GET that must answer 404. A panic is caught around the probe steps and separately around the delete, so a panic during delete still produces the report and the loud exit 3 line. DELETE and the verifying GET are each retried three times with waits of 1, 3 and 6 seconds; a 404 on DELETE counts as deleted only when the verifying GET also answers 404.

Human progress lines go to stderr, one per step. Stdout carries exactly one JSON line:

```json
{"probe":"cidd-probe-0a1b2c3d","account":"<32 hex>","at":"<RFC 3339 UTC>","facts":{"zero_percent":{},"annotations_paths":[],"version_commit_found":false,"assets_session":{},"workers_dev_after_create":{},"workers_dev_after_disable":{},"deployments_representations":{"deploy_v1":{"post":{},"get":{},"same_representation":true},"stage_zero":{"post":{},"get":{},"same_representation":true}},"missing_script_error_codes":{"preflight":10007,"delete_verify":10007},"percentages":"integer|fraction"},"steps":[{"step":"create","ok":true,"detail":"..."}],"deleted":true}
```

Exit codes: `0` when the Worker was deleted (even if a fact was negative, such as a refused 0% stage), `2` when a step before the facts failed or the name was refused but no Worker was left behind, and `3` when deletion failed; in that last case a loud stderr line names the Worker so the operator deletes it by hand. The credential is read with `Secret::from_file` (group- or world-readable files are refused) and the HTTP client uses the same settings as delivery: https only, no redirects, 60 s timeout and `ambient_proxy: false` (never reads `HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY`).

All HTTP clients `cidd` builds (deliver, rollback and probe) set `ambient_proxy: false`. The systemd unit or host environment must not set proxy variables or CA-bundle variables (`SSL_CERT_FILE`, `SSL_CERT_DIR`): cidd trusts the platform roots and must not be handed a proxy or CA that can intercept TLS to Cloudflare or the forge. The token never appears in a step detail or the JSON output.

## The run

```
cidd deliver --forge <url> --repo <owner/name> --commit <40hex> --target <name> --run <id> \
  --permit <file> --credentials-dir <dir> --state-dir <dir> --forge-token-file <file> \
  --expect-sums <file> [--deadline-secs <n>] [--dry-run] [--mode operator|ci]
```

`--run` (letters, digits, `.`, `_`, `-`, at most 64) and `--target` are validated before anything else, including
lock paths and journal names. `--commit` must be exactly 40 lower-case hex characters (an upper-case commit is
refused at input). `--expect-sums` is required in every mode, including `--mode ci`; the default mode is `operator`.

The sums file must come from a source the repository cannot write, because a package that agrees only with itself
proves nothing about who published it. On the operator's side that is the release builder's own journal (the
`SHA256SUMS` written when the release was built, kept by the operator); for a buyer, it is their own build step's
output. The three fetched files are checked against each other and against those expected sums.

Each step is recorded in the journal with time (RFC 3339 UTC), ok flag and detail:

1. **lock**: takes the exclusive blocking lock `<state-dir>/<account>__<worker>.lock`, built only from validated
   permit values. This locks per account and Worker, not per repository target. Journal steps and commit status
   descriptions name the target or Worker, never the state file path, state directory or account id; a lock error
   prints its full path to stderr and records `cannot take the exclusive lock for target <target>` in the journal.
2. **declaration**: reads and validates `.ci/delivery.toml` at the commit, checks the target against the permit
   (driver, program, check hosts). A missing or unparsable declaration, an undeclared target, or a lock error after
   the permit was found uploads a failed journal (`failed` outcome, failure status) instead of returning without a
   trace; the journal's package name is the permit's `program`. The same trace is written when a target has no
   permit entry and its declaration is missing, unparsable or undeclared, using the target name as the package.
3. **restore**: if an unfinished-run state file `<state-dir>/<account>__<worker>.run.json` exists
   (`{run, repository, commit, old, new, step}`), it is restored only when the newest deployment contains
   `state.new` (what the unfinished run left): a run deploys `[old 100]` with compare-and-swap, journals a `restore`
   step, removes the state file, and continues normally. If the newest deployment already serves `state.old` at
   100 %, nothing is left to restore: the run journals `restore`, removes the state file and continues. Otherwise
   the run refuses with outcome `state_conflict`, failure status and a failed `restore` step naming the target and
   requiring an operator decision; it does not deploy and it keeps the file. The state file is written atomically:
   a temporary file in the same directory, `fsync`, rename, then `fsync` of the directory.
4. **current**: reads the Worker's deployments; the newest deployment must have exactly one version at 100% and no
   split traffic. Percentages are read as `f64`. A split deployment in progress is refused. A Worker with no
   deployment at all is refused with
   `the Worker does not exist or was never deployed: OpenTofu creates it; delivery only adds versions`.
5. **supersede**: reads the live version's commit from the first word of its `workers/message` annotation when that
   word is 40 hex. If it equals this run's commit, the run stops with outcome `already_live` and status success
   `<worker> already live`; nothing is uploaded. If this run's commit is an ancestor of the live commit, the run
   stops with outcome `superseded` and status success `superseded by <live commit first 12>`, and nothing is
   uploaded. A hand-deployed live version (no commit in its message), or a live commit that is not a descendant of
   this run's commit, continues. An unknown live commit (the forge's compare answers 404) also continues with a
   note and never fails the run.
6. **release**: fetches `release.json`, `SHA256SUMS` and `bundle.tar.gz` from the forge's generic package registry
   (through `cidf`), verifies the sums (against `--expect-sums` as well) and the release
   metadata (`kind`, `program`, `commit`, `worker_name`, bundle hash and size). Before unpacking anything it caps
   the declared files: at most 10000 files, 128 MiB total, 25 MiB per file, and 10 MiB total for the uncompressed
   files under `worker/` (Cloudflare's compressed code limit is 10 MiB; the uncompressed total is a conservative
   check, documented here because it can refuse a very compressible worker that Cloudflare itself would accept).
   It then unpacks into a fresh temp dir refusing absolute paths, `..`, dot-prefixed path components (except the
   component `.well-known` exactly under `assets/`), symlinks, hardlinks and device files. Only regular-file tar
   entries count against `release.json`'s file list; directory entries may be empty or outnumber the files, as long
   as each is a sanitized relative path inside the bundle, and there are at most `files.len() + 1000` of them.
   Reading stops as soon as a regular entry exceeds its declared size, and the regular-file count must equal the
   file count. Every file is hashed while streaming and verified against `release.json`.
   `wrangler.json`'s `name` must equal the permit's Worker, with `workers_dev = false`, `preview_urls = false`,
   no routes and no migrations. Routes declared by `release.json` (`routes_declared`) are not refused: routes and custom domains are
   held by OpenTofu, and the journal's `release` step records them as a note.
7. **bindings**: `permitted_bindings` checks every binding in `wrangler.json` against the permit and produces the
   filtered binding sections; any binding not in the permit refuses the run naming it.
8. **upload**: resolves the permit's credential as `<credentials-dir>/<name>` (checked before upload), then calls
   the injected `Uploader` with an `UploadRequest` carrying account, worker, the unpacked release directory, main
   module, compatibility date and flags, the permitted bindings, the assets config section, tag (commit first 12)
   and message (`<full commit> <run>`, at most 100 characters). The binary's uploader talks to Cloudflare's API
   directly through `cidd::upload` (assets upload session and version upload); tests use a fake. The uploader
   refuses a module over 10 MiB and an asset over 25 MiB. With `--dry-run`, stops after this step with outcome
   `dry_run`, writes no status, journal upload or state file, and prints the journal to stdout.
9. **stage**: sets commit status pending `delivering <short commit>` (the first 12 characters of the commit), writes
   the state file atomically before staging, then with compare-and-swap posts deployment `[{old, 100}, {new, 0}]`
   so the override header reaches the new version.
10. **verify**: requests `https://<permit.hosts[0]><identity>` with
    `Cloudflare-Workers-Version-Overrides: <worker>="<new version id>"` until the body contains the run's full
    commit OR the new version id. The deadline (default 120 s, `--deadline-secs`) is measured with a monotonic
    clock over real elapsed time, including each request; attempts wait at intervals 1, 2, 4, 8, 15, 15, ... s,
    each sleep in slices of at most 1 s that check the interrupt flag. Redirects are not followed; a 3xx is a
    failure. Because `cidf`'s request has no per-request timeout, the checks client in the binary has a 10 s
    timeout, so a wait can overrun its deadline by at most one 10 s request. At the deadline the run deploys
    `[old 100]` and ends with outcome `stopped` and reason `the new version did not answer within <n> s`. Then the
    declared checks run through the override, and a failed check is retried within the remaining deadline on the
    same interval schedule before the run fails.
11. **promote**: direct posts `[{new, 100}]` with compare-and-swap. There is no gradual ring.
12. **verify_promoted**: the same identity wait and retried checks WITHOUT the override header (until the body names
    the new version or commit), deadline then rollback with outcome `rolled_back`.
13. **journal**: PUTs `delivery-<target>-<run>.json` to the generic package registry BEFORE setting commit status
    `delivery/<target>`. The state file is removed when the run ends and the old version is confirmed at 100% (or
    the new version is confirmed delivered), and when a stage failure is known not to have taken effect (the re-read
    still shows the previous deployment, no deployment write was attempted, or the newest deployment already serves
    the old version at 100%); it is kept on `rollback_failed`, on a compare-and-swap mismatch after staging, and
    whenever the stage outcome is unknown or the new version may be serving.

### Compare-and-swap, lock and signals

Before every deployment write (stage, promote, rollback, restore, manual rollback), the run re-reads the
deployments and compares deployment ids only. The newest deployment's id must equal the id this run last wrote (or
the snapshot it started from); otherwise the run stops with `the Worker changed under this run` and does not
write. If a POST answer has no id, the run re-reads the list and adopts its newest entry only when its versions,
as a set of `(version_id, percentage)`, equal what was just written. After a failed deployment write, the run
re-reads the list; if the newest deployment is exactly what was requested and is not the previous head, it adopts
that deployment as head (the write was applied and the answer lost).

SIGTERM/SIGINT are caught with `signal-hook`. The interrupt flag is passed into the identity wait and checks, so a
signal during a wait is observed within one second (or after the in-flight request returns); at the next step
boundary the run rolls back to `[old 100]` and ends with outcome `interrupted`. An interrupt between upload and
staging ends `interrupted` without any deployment write. The journal's `lock` step names only the Worker.

A failed rollback is retried 3 times, waiting 1, 4, 10 s; a compare-and-swap mismatch during rollback is re-read
and retried within the same budget instead of stopping at once. If all fail, the run re-reads the deployments and
ends with outcome `rollback_failed` and status failure, keeping the state file; both status description and
journal name the version that actually serves. If Cloudflare refuses a rollback because a secret changed since
the old version (error code 10220 or a "secrets have changed" message), `cidd` does not pass `force`; it ends
`rollback_failed` with a reason saying a secret changed and an operator must decide.

### systemd `TimeoutStopSec`

One rollback needs at most 300 s (5 minutes), so set `TimeoutStopSec=300` in the unit. This covers the worst
case with the new timeouts: up to 10 s to observe the signal during a checks request (1 s during a wait); four
rollback attempts, each at most three 10 s Cloudflare requests (the deployments GET, the deployment POST and the
re-read after a failed write: 4 × 30 s = 120 s), plus the 1, 4 and 10 s waits (15 s); one 10 s read in
`serving_now`; and the journal upload plus commit status on the forge client, at most 2 × 60 s = 120 s. That is
10 + 135 + 10 + 120 = 275 s, rounded up to 300 s. Set
`StateDirectory=` with mode 0700 for the state and lock files.

### Outcomes

- `delivered`: success; status `success` with `<worker> <new id short> live`.
- `not_permitted`: no permit entry for repository and target; status `pending` with
  `awaiting the operator's permit`; journal uploaded, nothing else; exit 0.
- `dry_run`: dry run stopped after upload; no status and no journal upload; journal printed to stdout; exit 0.
- `already_live`: the live version's commit equals this run's commit; status `success` with `<worker> already live`;
  nothing uploaded; exit 0.
- `superseded`: this run's commit is an ancestor of the live commit; status `success` with
  `superseded by <live commit first 12>`; nothing uploaded; exit 0.
- `stopped`: verification (identity wait or checks) failed before promotion; old version restored at 100%, status
  `failure`.
- `rolled_back`: verification failed during or after promotion; old version restored at 100%, status `failure`.
- `rollback_failed`: rollback failed after its retries or was refused because a secret changed; status failure,
  description and journal naming the serving version or requiring an operator decision; the state file is kept.
- `state_conflict`: an unfinished-run state file does not match the newest deployment (or cannot be read); status
  failure, failed `restore` step naming the target and requiring an operator decision; nothing is deployed and
  the state file is kept.
- `interrupted`: SIGTERM/SIGINT at a step boundary or during verification; old version restored at 100%, status
  failure. An interrupt between upload and staging deploys nothing.
- `failed`: earlier refusal or infrastructure failure after the declaration was read; status `failure`. A
  compare-and-swap mismatch after staging keeps the state file; a stage failure whose re-read shows the previous
  deployment unchanged removes it.

The journal is always uploaded before the status is set, on failures too, except on a dry run.

## Rollback by hand

```
cidd rollback --forge <url> --repo <owner/name> --commit <commit of the current version> --target <name> \
  --run <id> --to-version <version id> --permit <file> --credentials-dir <dir> --state-dir <dir> \
  --forge-token-file <file>
```

`--to-version` is required. Reads the deployments (accepting a split newest deployment), deploys `[to-version 100]`
with compare-and-swap, verifies the identity path without the override header answers with that version id or the
commit in its message, runs the checks (retrying failures within the deadline) without the header, clears the
unfinished-run state file of that Worker after the confirmed rollback and records a `state` step naming the target
(never the state path or account id), and journals outcome `rolled_back_by_hand` with status success
`<worker> <version first 8> live`.

## Credentials

`credential` is a name in the operator's permit, resolved only as the file `<credentials-dir>/<name>` (systemd's
`$CREDENTIALS_DIRECTORY` on a host, a temp dir in CI). The file is read into memory and one trailing newline is
trimmed. Group- or world-accessible files (`mode & 0o077 != 0`) are refused, for both the provider credential and
the forge token file.

The value is wrapped in a type whose `Debug` and `Display` print `[redacted]`. It never appears in argv, logs,
journals, errors or request URLs; the provider token goes only in the `Authorization: Bearer` header and the forge
token only in `Authorization: token`.

## What it never does

- `deliver`, `rollback` and `probe` never run repository code and none of them needs a checkout. `check` does
  run the repository's own wrangler through `node` and must only run in the product's own CI (see above).
- It never lets a repository choose the account, Worker, credential, program or approval; the operator's permit
  decides.
- It never puts a credential in argv, a log line, a journal, an error string or a URL.
- It never accepts a credential file readable by group or others.
- It never accepts a bundle with absolute paths, `..`, dotfiles (except `.well-known` under `assets/`), symlinks,
  hardlinks or device files, more files or larger files than `release.json` declares, or more than the declared
  caps (10000 files, 128 MiB total, 25 MiB per file, 10 MiB uncompressed `worker/`).
- It never deploys a release whose checksums, metadata, worker name, bindings or `wrangler.json` disagree with the
  permit.
- It never writes a deployment without re-reading and comparing the newest deployment first.
- It never follows redirects when checking the live target.
