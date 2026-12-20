# cidd

<!-- ccid:security:begin (rendered by ccid render; do not edit by hand) -->
**Security and dependencies:** watched by Renovate (with OSV vulnerability alerts); an update is merged only when its tests pass. See the [security policy](SECURITY.md).
<!-- ccid:security:end -->

`cidd` delivers a published release to its target, proves the target serves it, records the run in a journal and
commit status, and rolls back when verification fails. Its first driver is `cloudflare-worker`.

Delivery has **one mode: a host unit that the repository's pipeline starts**, the same shape as publication. The
pipeline job builds, tests and creates the release with the job token; its last step starts a systemd unit on the
delivery host. No provider token is an Actions secret: the unit holds the Cloudflare token (and the package-write
token) as credential files, and `cidd` reads them only after every gate has passed. There is no state directory and
no second ("operator") mode: the unit's own start (one per commit and target) and `cidd`'s comparison with the live
version replace the file lock and the state files of the old design.

(For tests and development, `cidd` also runs in a job with the same checks, reading the tokens from environment
variables instead of files; that is not a delivery path.)

`cidd` downloads the release, verifies it, uploads it and promotes it. It runs no project code: `deliver`,
`rollback` and `probe` never execute anything from the repository or the release (`check` does; see below). The
delivery logic is built over small traits (`cidf::Api`, `guard::ForgeFacts`, `cloudflare::Provider`,
`uploader::Uploader` and `cidf::Http`) so tests run against fakes with no network and no real Cloudflare account.

## The secret-isolation rule

`cidd` works when it is the **only program that sees the Cloudflare token**. It downloads the release, verifies it
against the release job's sums, uploads the version through Cloudflare's API and promotes it; it starts no other
program except one `git fetch` of the declarations repository over SSH (see "The permit"; that git has a cleared
environment, so it never sees a token). No `node`, no `wrangler`, no shell. Everything that builds, tests or runs
repository or dependency code (cargo, npm, build scripts, packing) runs in the pipeline job, which has no provider
token at all: the unit alone holds it.

## Credentials

A delivery unit gets its credentials from systemd (`LoadCredential=`), a directory named by
`$CREDENTIALS_DIRECTORY` (or `--credentials-dir <dir>`). Each credential is the file of that name, which must not be
readable or writable by group or others; one trailing newline is removed.

| File | Holds | Opened |
|---|---|---|
| `cloudflare-token` | the Cloudflare API token | **only after every gate has passed** (the permit, the commit's place on main and its signature, the required statuses, the first activation, the declaration, the sums and release metadata, the bindings): by the provider and the version upload |
| `forge-token` | a forge token that reads the repository and the release, sets commit statuses, and reads branch and signature facts | at start |
| `package-token` (optional) | a forge token that may write generic packages: the journal. The job token cannot. When the file is absent the forge token is used | at start |

With a credentials directory a missing or too-open file is an error: **there is no fallback to the environment**. Only
without a directory (tests and development) are the variables `CIDD_CLOUDFLARE_TOKEN`, `CIDD_FORGE_TOKEN` and
`CIDD_PACKAGE_TOKEN` read. An error names the file or variable, never its value; values are never put in argv, a
log line, a journal, an error string or a URL.

| Other input | Notes |
|---|---|
| `GIT_SSH_COMMAND` | required: the SSH command `git` uses to read the permit, with the read-only deploy key of the declarations repository, `StrictHostKeyChecking=yes` and a pinned `known_hosts` (in a unit `Environment=GIT_SSH_COMMAND=ssh -i %d/<key> ...`, `%d` being the credentials directory). There is no fallback to an ambient ssh |
| `GITHUB_EVENT_NAME`, `GITHUB_REF` | optional: set by a job runner, absent in a unit. When present they are checked (`push` and `refs/heads/main`; `workflow_dispatch` for a rollback). In a unit the commit's place on main, its signature and the required statuses carry the guard |

## The permit

Where a release may go is decided by the **permit**, never by the repository being delivered. It is a TOML file in
the product family's private declarations repository, `delivery/<repository name>.toml` (for `owner/site` the file
`delivery/site.toml`), and `cidd` reads it with git over SSH: a shallow fetch of that repository's `main` into a
scratch repository, the head commit id resolved once, and the file read from that commit (nothing is checked out,
so no hook, filter or submodule runs; only a regular file counts, not a symlink). It uses the read-only fetch key
(`GIT_SSH_COMMAND`, see "Credentials"); no new key, no API token. `git` runs with a cleared environment, no system
or user configuration, no prompt, only the SSH transport and a 60 s limit per call. The declarations repository is
given with `--permit-repo ssh://git@host:port/owner/name.git` (only `ssh://` URLs are accepted). Protection of its
`main` is declared by forge-state, not checked here. A branch of the delivered repository cannot edit the permit:
it is another repository.
Unknown keys are refused at every level (`deny_unknown_fields`).

```toml
schema = 1
repository = "owner/name"                       # must equal --repo
allowed_signers = ["SHA256:<43 base64 characters>"]  # SSH key fingerprints (ssh-keygen -l) that may sign a delivered commit
required_statuses = ["<context>"]               # commit statuses that must be success: the release job's, as the forge names it

[[target]]
name = "site"                                   # a target of .ci/delivery.toml
program = "site"
account = "0123456789abcdef0123456789abcdef"
worker = "site"
first_activation = "register 2026-12-18 #123: the site goes live on landing"
sums = "external"                               # optional: "external" (default: --expect-sums is mandatory) or "release" (the release's own SHA256SUMS)
release_authors = ["forgejo-actions"]          # optional, for source = "release": only releases created by these accounts are delivered
source = "spool"                               # optional: "package" (default), "release" or "spool"; see "Where the release comes from"
hosts = ["site.example.com"]                    # hosts the checks may call; hosts[0] serves the identity path

[target.bindings]
plain_text = true
json = true
assets = true
version_metadata = true
ai = false
d1 = ["<database id>"]
kv = ["<namespace id>"]
r2 = ["<bucket>", { bucket = "<bucket>", jurisdiction = "eu" }]   # a plain name: no jurisdiction; a table: exactly that one
services = ["<worker>"]
queues = ["<queue>"]
analytics_engine = ["<dataset>"]

[[target.bindings.durable_objects]]
class_name = "X"
# script_name = "<worker>"
```

Changes from the old operator permit (a JSON file passed with `--permit`): the format is TOML; there is one file
per repository, so `repository` moved from each row to the top and rows are `[[target]]` with `name` (was
`target`); `credential` is gone (the token is the one environment variable above); `allowed_signers` and
`first_activation` are new.

Worker names must match `^[a-z][a-z0-9-]{0,62}$` (the version override header is an RFC 8941 dictionary whose
keys start with a letter). Bindings are read in the exact shape wrangler writes; an unknown key or a second id on a
binding is refused. A service binding's `entrypoint` or `environment` is refused, as are queue consumers. An R2 binding may carry a
`jurisdiction` (`eu`, `fedramp`, `fedramp-high` or `us`) only if the permit names that bucket in that jurisdiction. **The bindings in the upload come only from the permit.**

### First activation

A target goes live on its first landing once the register holds the owner's word for it. The target's
`first_activation` line cites that register entry. A target with a permit row but no `first_activation` is not
delivered: the run records outcome `not_activated`, sets the commit status to pending `awaiting first activation`,
uploads the journal and does nothing else (exit 0). A target with no permit row records `not_permitted` and
`awaiting the permit` the same way.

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
program = "site"                   # must equal the permit's program
identity = "/__release.txt"        # optional, default; proves which version answers

[[target.check]]
url = "https://site.example.com/"  # https, host must be in the permit's hosts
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
repository's code runs anyway. Never run it in the deliver job, and never in a step where the Cloudflare token exists.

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

`cidd probe` is a hand-run diagnostic, not a pipeline step. It writes to the provider, so it needs the owner's explicit yes before it is run, once, against a scratch Worker; it takes its own `--credential-file` (mode 0600) and never runs in a job. It creates only a Worker named `cidd-probe-*` (the default is `cidd-probe-` plus 8 random lowercase hex characters), proves with a GET first that no Worker of that name exists, and never overwrites or deletes an existing Worker. It never adds a route and never enables workers.dev or preview URLs.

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

All HTTP clients `cidd` builds (deliver, rollback and probe) set `ambient_proxy: false`. The job environment must not set proxy variables or CA-bundle variables (`SSL_CERT_FILE`, `SSL_CERT_DIR`): cidd trusts the platform roots and must not be handed a proxy or CA that can intercept TLS to Cloudflare or the forge. The token never appears in a step detail or the JSON output.

## The unit

The job's last step starts the unit (a template unit, one instance per commit and target; it is not deployed yet,
and how the job starts it is the pipeline's side). The unit supplies the command line and the environment. A sketch:

```ini
[Service]
Type=oneshot
LoadCredential=cloudflare-token:/etc/credstore/cidd/cloudflare-token
LoadCredential=forge-token:/etc/credstore/cidd/forge-token
LoadCredential=package-token:/etc/credstore/cidd/package-token
Environment=GIT_SSH_COMMAND=ssh -i %d/permit-key -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes -o UserKnownHostsFile=/etc/cidd/known_hosts
ExecStart=cidd deliver --forge https://forge.example --repo <owner/name> --commit <sha> --target <name> \
  --run <id> --permit-repo ssh://git@<host>:<port>/<owner>/<declarations>.git
TimeoutStopSec=300
```

`--run` must differ for each start: the journal is a generic package file, which is immutable, so a second start
with the same run id would fail to store its journal. `TimeoutStopSec=300`: one rollback needs at most 300 s (see
"Job timeout and a killed run"). A rollback is `cidd rollback ... --to-version <id>` started the same way.

## Where the release comes from

A permit target says where its release files are fetched from (`source`):

| `source` | Where | Use |
|---|---|---|
| `spool` | a local directory given with `--bundle-dir` (and `--bundle-owner`), holding `release.json`, `SHA256SUMS` and `bundle.tar.gz` for exactly one commit and program | **the strictest source, where a host unit pair exists** (below): no job token can touch what is delivered |
| `package` (default) | the generic package registry, `owner/program/commit/<file>` | strict: only the holder of the package-write token writes there |
| `release` | the assets of the forge release **`delivery-<program>-<commit>`** of the delivered repository, named `release.json`, `SHA256SUMS` and `bundle.tar.gz` | **the declared weaker option, for a deployment without a host unit**: releases created by the pipeline job with its own token, which can write releases but not generic packages. It comes with the `sums` field, the `release-sums/<tag>` status binding and `release_authors` below |

**The pair of units behind `spool`.** A *build unit* holds no credential: it re-checks the gates itself (the commit is on
`main`, signed by an allowed key, with every required CI status green), builds into a spool only it can write, and
exits. The *delivery unit* holds the provider token, checks the gates again, never runs repository code, and runs
`cidd` on the build unit's output. `cidd` reads the spool and never writes there. It refuses a spool unless: the path
is absolute and no component is a symlink; the directory, each of its parents and each of the three files is owned by
root or by `--bundle-owner` (a numeric uid, or a name found in `/etc/passwd`: an account known only through NSS is not
found, and the run fails closed, so give its uid) and is not writable by group or others (a
sticky parent such as `/tmp` is accepted); and each file is a regular file with a single link. The file that was
checked is the file that is read (same device and inode). A spool is trusted by who owns it, so `--expect-sums` is not
required for it (it is honoured when given), and no `release-sums/<tag>` status is needed; the gates, the sums, `release.json`
(commit, program, Worker) and the bindings are all checked before the token is read.

For `release`, `cidd` looks the release up by tag (`GET /repos/{owner}/{repo}/releases/tags/<tag>`) before each of
the three files, so the asset list is read afresh each time, then downloads the asset from the forge's own https
address with the forge token (a download address on another host is refused, and the forge token is never sent to
another origin). The size must equal what the release lists. Because `SHA256SUMS` is read and compared with the
release job's own file first, an asset replaced afterwards (by anything that can edit the release) fails its hash
and the run ends `failed` before the token is read.

With `release_authors` in the permit target, a release created by any other account is refused before anything is
downloaded (the creator is read from the forge, `GET /repos/{o}/{r}/releases/tags/<tag>`, and always recorded in the
journal's `source` step). Without it any creator is accepted and only recorded.

**The journal is never a release asset.** A job can write release assets, so a journal there could be forged. The
journal stays a generic package file, written with the unit's package-write credential (`package-token`), which the
job token does not have, and the commit status is set with the forge token.

## What the release's source proves

State the trust plainly: in the host-unit shape there is **no trusted channel from the pipeline run to the unit**.
The request that starts the unit is written by a job, and every job of the runner account can write the request
directory, so anything in a request (including a path to sums, or sums themselves) is an untrusted claim and no
better than the release it describes.

| What | Where it comes from | How far it is trusted |
|---|---|---|
| repository, commit, target | the request | **a pointer only**: the unit then derives and verifies everything it can itself |
| the commit is the head of `main` or an ancestor of it; its SSH signature is verified by an allowed key; the required CI statuses on it are `success` | the forge, read with the unit's own `forge-token` | verified by the unit (gates 2, 4, 5); a request cannot fake them |
| the permit (account, Worker, bindings, hosts, signers, activation) | the declarations repository's `main`, read with git over SSH | verified by the unit (gate 3); not from the request, not from the delivered repository |
| `release.json`, `SHA256SUMS`, `bundle.tar.gz` | the release `delivery-<program>-<commit>` of the delivered repository (or the package registry) | **whoever can write that repository's releases can replace all three consistently, and the unit cannot tell.** That set is wider than the set that can land a commit on `main`: it includes every workflow run of the repository, on any branch, whose job token may write releases (a dependency's build script in a bot's branch run among them), whereas `main` additionally needs a commit signed by an allowed key. The package registry source (`source = "package"`) is stricter: only the holder of the package-write token can write there. The mitigation is `--expect-sums` from something the release does not control, which the permit can make mandatory (`sums = "external"`, the default) |

What the unit does bind, so that a release can only be delivered for the commit it claims:
- `release.json` must name the same **commit**, **program** and **Worker** as the tag, the request and the permit
  (`release program ... does not match`, `release commit ... does not match`);
- the files must agree with each other: `release.json` and the bundle are held to the release's `SHA256SUMS`, and
  every file of the bundle to `release.json`;
- the release must exist, must not be a draft, and its **creator** (the account the forge reports) is recorded in
  the journal's `source` step, so a delivery of a release created by an unexpected account is visible afterwards;
- the bundle is delivered only for a commit that is on `main`, signed, and green.

Whether the sums need an outside copy is **the permit's decision per target, not the caller's**: `sums = "external"`
(the default) makes `--expect-sums <file>` mandatory (a run without it ends `failed` before anything is downloaded),
so a job-mode run that forgets the flag cannot silently downgrade; `sums = "release"` says explicitly that the
release's own `SHA256SUMS` is the reference (a host unit has no channel for outside sums), and the journal says so.
When `--expect-sums` is given it is always honoured, whatever the permit says.

**The tamper-evident binding (`source = "release"` always).** The release job records the digest of the `SHA256SUMS`
it published as a commit status on the delivered commit: context **`release-sums/<tag>`** (the release's own tag, here `release-sums/delivery-<program>-<commit>`), state
`success`, description `sha256:<64 lower-case hex digits of the SHA256SUMS bytes>`. One commit can hold several releases
(several programs, a binary release and a Worker delivery); each is bound under its own tag's context and `cidd` reads only
the context of the tag it delivers, so a status of another release is none of its business. `cidd` requires that **every**
status of that context on the commit carries the digest of the `SHA256SUMS` it fetched, and that at least one is `success`; none, a
conflicting one, or none `success` refuses the delivery (journal step `sums_binding`). Statuses cannot be deleted on
the forge, so a later replacement of the release can only add a conflicting status and the delivery is refused:
this is **tamper-evident, not tamper-proof**, because the same job token can write both the release and the status. A status list that may be incomplete is refused, since a conflicting status could have been pushed off it: `cidf` says so itself (`truncated`, reading stopped with a next page left, and the forge's `X-Total-Count` larger than the rows read), and a list of 1000 entries (the most `cidf` reads) is refused as a fallback.
Further, no asset of the release (`release.json`, `SHA256SUMS`, `bundle.tar.gz`) may have been created after the
newest required status (the deciding status of each of the permit's `required_statuses`) turned `success`: a file
uploaded after the CI went green is not what the run produced. The permit's `release_authors` can name the accounts
whose releases are accepted at all.

## The run

```
cidd deliver --forge <url> --repo <owner/name> --commit <40hex> --target <name> --run <id> \
  --permit-repo <ssh url> [--expect-sums <file>] [--deadline-secs <n>] [--dry-run]
```

`--run` (letters, digits, `.`, `_`, `-`, at most 64) and `--target` are validated before anything else, including
journal names. `--commit` must be exactly 40 lower-case hex characters.

`--expect-sums` is optional. When given, it is the `SHA256SUMS` file the release job of the same commit produced (cidr
writes lines for `release.json` and `bundle.tar.gz`), held by something other than the release (job mode, tests): the
release's `SHA256SUMS` must be byte-identical to it and the other two files must match its lines. Without it the
release's own `SHA256SUMS` is the reference (`release.json` and the bundle are held to it, the bundle's files to
`release.json`), and the journal says so. See "What the release's source proves" for what each case proves.

### Section (a): the gates, before the Cloudflare token is read

`cidd` refuses unless all of these hold; each refusal sets a failure commit status `delivery/<target>` with
`refused: <reason>` (best effort: the token may be read-only), writes no journal, exits 1, and never reads the
`cloudflare-token` file:

1. `GITHUB_EVENT_NAME`, when present, is `push` (`workflow_dispatch` for `rollback`);
2. `GITHUB_REF`, when present, is `refs/heads/main`;
3. the commit is the forge's current `main` head (branches endpoint) or an ancestor of it (compare API through
   `cidf`), so a branch cannot pretend to be main; a commit the forge does not know is refused;
4. the forge reports the commit's signature as verified (`verification.verified`), the signature is an SSH
   signature, and the fingerprint of its key is one of the permit's `allowed_signers`. A GPG signature, including
   the forge's own web-signing key, is refused;
5. every context in the permit's `required_statuses` is `success` on the commit (the newest status of each
   context decides, by its parsed creation time (RFC 3339, any offset); a missing, pending, failed or errored one
   refuses, and so does one whose creation time cannot be read). This is the CI gate: the release job must
   have succeeded. A rollback does not need it.

The permit (section b) is read between 3 and 4, because it holds the allowed keys. A permit that cannot be read
(no such file, a failing fetch or a missing `main` of the declarations repository, a file for another repository, a
parse error) is a refusal too: outcome `refused` with a failed `permit` step, a failure status and no journal
(the signature has not been checked, so the commit is not accepted yet), before the token.

`--commit` is not bound to the job's `GITHUB_SHA` inside `cidd`: the gates accept any signed commit with its required
statuses green that is the head of `main` or an ancestor of it. The starter passes the commit of the release; the
supersede check stops an older commit from replacing a newer live version.

After the permit, the first activation and the declaration, the release is fetched and verified (the sums, the
metadata, the bindings against the permit) **before** the token is read; a bad release ends `failed` with the token
file untouched.

This stops a delivery from a branch. It does not protect the token from a workflow file edited on a branch, which
can read the secret itself: that residual risk is accepted.

Each step is recorded in the journal with time (RFC 3339 UTC), ok flag and detail. Journal steps and status
descriptions name the target or Worker, never the account id.

1. **guard** and **permit**: sections (a) and (b) above, then the first activation (no `first_activation` ends
   `not_activated`).
2. **declaration**: reads and validates `.ci/delivery.toml` at the commit, checks the target against the permit
   (driver, program, check hosts). A missing or unparsable declaration or an undeclared target uploads a failed
   journal (`failed` outcome, failure status); the journal's package name is the permit's `program`.
3. **current**: reads the Cloudflare token file and reads the Worker's deployments; the newest deployment must have
   exactly one version at 100% and no split traffic (a `[old 100, new 0]` staging left by an earlier killed run
   reads as `old` and is fine). Percentages are read as `f64`. A split deployment in progress is refused. A Worker
   with no deployment at all is refused with
   `the Worker does not exist or was never deployed: OpenTofu creates it; delivery only adds versions`.
4. **supersede**: reads the live version's commit from the first word of its `workers/message` annotation when that
   word is 40 hex. If it equals this run's commit, the run stops with outcome `already_live` and status success
   `<worker> already live`; nothing is uploaded. If this run's commit is an ancestor of the live commit, the run
   stops with outcome `superseded` and status success `superseded by <live commit first 12>`, and nothing is
   uploaded. A hand-deployed live version (no commit in its message), or a live commit that is not a descendant of
   this run's commit, continues. An unknown live commit (the forge's compare answers 404) also continues with a
   note and never fails the run. This check, together with the unit's one-start-per-target instance, is what keeps two pushes in
   quick succession from delivering out of order.
5. **release**: fetches `SHA256SUMS`, `release.json` and `bundle.tar.gz` (in that order) from the source the permit
   names for the target (see "Where the release comes from"), when `--expect-sums` is given requires `SHA256SUMS`
   to be that file before downloading anything else, verifies the other two against it and each other, and verifies the release metadata (`kind`, `program`, `commit`,
   `worker_name`, bundle hash and size). Before unpacking anything it caps the declared files: at most 10000 files,
   128 MiB total (a generous second bound), 25 MiB per asset, and 64 MiB for the uncompressed files under `worker/`
   (per file and in total). The 64 MiB is Cloudflare's documented Worker size limit on the Free and the Paid plan
   ("Worker size (uncompressed): 64 MiB"; "There is no compressed size limit. Only the uncompressed bundle size
   counts"; the gzip size is shown for reference only), see https://developers.cloudflare.com/workers/platform/limits/
   (read 2026-12-18). That page does not say whether source maps count, so every file under `worker/`, `.map`
   files included, counts against the 64 MiB. A SvelteKit Worker of 11.9 MB of code and 16.5 MB of maps passes. It then unpacks into a fresh temp dir
   refusing absolute paths, `..`, dot-prefixed path components (except the component `.well-known` exactly under
   `assets/`), symlinks, hardlinks and device files. Only regular-file tar entries count against `release.json`'s
   file list; directory entries may be empty or outnumber the files, as long as each is a sanitized relative path
   inside the bundle, and there are at most `files.len() + 1000` of them. Reading stops as soon as a regular entry
   exceeds its declared size, and the regular-file count must equal the file count. Every file is hashed while
   streaming and verified against `release.json`. `wrangler.json`'s `name` must equal the permit's Worker, with
   `workers_dev = false`, `preview_urls = false`, no routes and no migrations. Routes declared by `release.json`
   (`routes_declared`) are not refused: routes and custom domains are held by OpenTofu, and the journal's `release`
   step records them as a note.
6. **bindings**: `permitted_bindings` checks every binding in `wrangler.json` against the permit and produces the
   filtered binding sections; any binding not in the permit refuses the run naming it.
7. **upload**: calls the injected `Uploader` with an `UploadRequest` carrying account, worker, the unpacked release
   directory, main module, compatibility date and flags, the permitted bindings, the assets config section, tag
   (commit first 12 characters) and message (`<full commit> <run>`, at most 100 characters). The binary's uploader
   talks to Cloudflare's API directly through `cidd::upload` (assets upload session and version upload); tests use
   a fake. The uploader refuses a module over 64 MiB, modules that add up to more than 64 MiB (source maps included), and an asset over 25 MiB. With `--dry-run`, stops after this
   step with outcome `dry_run`, writes no status or journal upload, and prints the journal to stdout.
8. **stage**: sets commit status pending `delivering <short commit>`, then with compare-and-swap posts deployment
   `[{old, 100}, {new, 0}]` so the override header reaches the new version.
9. **verify**: requests `https://<permit.hosts[0]><identity>` with
   `Cloudflare-Workers-Version-Overrides: <worker>="<new version id>"` until the body contains the run's full
   commit OR the new version id. The deadline (default 120 s, `--deadline-secs`) is measured with a monotonic
   clock over real elapsed time, including each request; attempts wait at intervals 1, 2, 4, 8, 15, 15, ... s,
   each sleep in slices of at most 1 s that check the interrupt flag. Redirects are not followed; a 3xx is a
   failure. Because `cidf`'s request has no per-request timeout, the checks client in the binary has a 10 s
   timeout, so a wait can overrun its deadline by at most one 10 s request. At the deadline the run deploys
   `[old 100]` and ends with outcome `stopped` and reason `the new version did not answer within <n> s`. Then the
   declared checks run through the override, and a failed check is retried within the remaining deadline on the
   same interval schedule before the run fails.
10. **promote**: direct posts `[{new, 100}]` with compare-and-swap. There is no gradual ring.
11. **verify_promoted**: the same identity wait and retried checks WITHOUT the override header (until the body names
    the new version or commit), deadline then rollback with outcome `rolled_back`.
12. **journal**: PUTs `delivery-<target>-<run>.json` to the generic package registry BEFORE setting commit status
    `delivery/<target>`.

### Compare-and-swap and signals

Before every deployment write (stage, promote, rollback, manual rollback), the run re-reads the deployments and
compares deployment ids only. The newest deployment's id must equal the id this run last wrote (or the snapshot it
started from); otherwise the run stops with `the Worker changed under this run` and does not write. If a POST
answer has no id, the run re-reads the list and adopts its newest entry only when its versions, as a set of
`(version_id, percentage)`, equal what was just written. After a failed deployment write, the run re-reads the
list; if the newest deployment is exactly what was requested and is not the previous head, it adopts that
deployment as head (the write was applied and the answer lost).

SIGTERM/SIGINT (a cancelled job) are caught with `signal-hook`. The interrupt flag is passed into the identity wait
and checks, so a signal during a wait is observed within one second (or after the in-flight request returns); at
the next step boundary the run rolls back to `[old 100]` and ends with outcome `interrupted`. An interrupt between
upload and staging ends `interrupted` without any deployment write.

A failed rollback is retried 3 times, waiting 1, 4, 10 s; a compare-and-swap mismatch during rollback is re-read
and retried within the same budget instead of stopping at once. If all fail, the run re-reads the deployments and
ends with outcome `rollback_failed` and status failure; both status description and journal name the version that
actually serves. If Cloudflare refuses a rollback because a secret changed since the old version (error code 10220
or a "secrets have changed" message), `cidd` does not pass `force`; it ends `rollback_failed` with a reason saying
a secret changed and a person must decide.

### Job timeout and a killed run

One rollback needs at most 300 s (four attempts of at most three 10 s Cloudflare requests, the 1, 4 and 10 s waits,
one 10 s read, and the journal upload plus commit status at most 2 x 60 s), so set `TimeoutStopSec=300` in the unit
and allow the run at least 300 s beyond its delivery deadline; systemd sends SIGTERM and waits before SIGKILL.

There is no state file. A run killed hard (SIGKILL, a lost host) between stage and promote leaves
`[old 100, new 0]`, which the next run reads as `old` and continues from; between promote and the end of
`verify_promoted` it leaves the new version live and unverified until the next delivery or a rollback.

### Outcomes

- `delivered`: success; status `success` with `<worker> <new id short> live`.
- `not_permitted`: no permit row for the target; status `pending` with `awaiting the permit`; journal
  uploaded, nothing else; exit 0.
- `not_activated`: a permit row without `first_activation`; status `pending` with `awaiting first activation`;
  journal uploaded, nothing else; exit 0.
- `refused`: the guard refused (section a) or the permit could not be read (section b); failure status
  `refused: <reason>`; no journal; exit 1.
- `dry_run`: dry run stopped after upload; no status and no journal upload; journal printed to stdout; exit 0.
- `already_live`: the live version's commit equals this run's commit; status `success` with `<worker> already live`;
  nothing uploaded; exit 0.
- `superseded`: this run's commit is an ancestor of the live commit; status `success` with
  `superseded by <live commit first 12>`; nothing uploaded; exit 0.
- `stopped`: verification (identity wait or checks) failed before promotion; old version restored at 100%, status
  `failure`.
- `rolled_back`: verification failed during or after promotion; old version restored at 100%, status `failure`.
- `rollback_failed`: rollback failed after its retries or was refused because a secret changed; status failure,
  description and journal naming the serving version or requiring a decision.
- `interrupted`: SIGTERM/SIGINT at a step boundary or during verification; old version restored at 100%, status
  failure. An interrupt between upload and staging deploys nothing.
- `failed`: a refusal or infrastructure failure after the guard passed (declaration, release, bindings, upload, a
  compare-and-swap mismatch); status `failure`.

The journal is always uploaded before the status is set, on failures too, except on a dry run and on `refused`.

### Exit codes

| Outcome | Exit | Job |
|---|---|---|
| `delivered`, `already_live`, `superseded`, `dry_run`, `rolled_back_by_hand` | 0 | green |
| `not_permitted`, `not_activated` | 0 | green, but nothing was delivered: the commit status is `pending` (`awaiting the permit`, `awaiting first activation`) and the journal says why; ccid should surface the status description in the run summary |
| `refused`, `failed`, `stopped`, `rolled_back`, `rollback_failed`, `interrupted` | 1 | red |
| bad arguments or a missing environment variable | 1 | red, nothing written |

## Rollback

```
cidd rollback --forge <url> --repo <owner/name> --commit <commit of the current version> --target <name> \
  --run <id> --to-version <version id> --permit-repo <ssh url>
```

The same environment contract and the same guard, except that the event must be `workflow_dispatch`. `--to-version`
is required. Reads the deployments (accepting a split newest deployment), deploys `[to-version 100]` with
compare-and-swap, verifies the identity path without the override header answers with that version id or the
commit in its message, runs the checks (retrying failures within the deadline) without the header, and journals
outcome `rolled_back_by_hand` with status success `<worker> <version first 8> live`.

## What it never does

- `deliver`, `rollback` and `probe` never run repository or release code, and none of them needs a checkout.
  `check` does run the repository's own wrangler through `node` and must only run in the product's own CI (see
  above), never in the deliver job.
- It never lets the delivered repository choose the account, Worker, program, bindings, signers or activation; the
  permit in the declarations repository decides.
- It never reads the Cloudflare token before every gate (guard, permit, required statuses, first activation,
  declaration, sums, release metadata, bindings) has passed.
- It never puts a credential in argv, a log line, a journal, an error string or a URL.
- It never accepts a bundle with absolute paths, `..`, dotfiles (except `.well-known` under `assets/`), symlinks,
  hardlinks or device files, more files or larger files than `release.json` declares, or more than the declared
  caps (10000 files, 128 MiB total, 25 MiB per asset, 64 MiB uncompressed `worker/`).
- It never deploys a release whose checksums, metadata, worker name, bindings or `wrangler.json` disagree with the
  release job's sums or the permit.
- It never writes a deployment without re-reading and comparing the newest deployment first.
- It never follows redirects when checking the live target, and its HTTP clients never read `HTTP_PROXY`,
  `HTTPS_PROXY` or `ALL_PROXY`.

## Licence

LGPL-3.0-only WITH LGPL-3.0-linking-exception (see `LICENSE` and `LICENSES/`).
