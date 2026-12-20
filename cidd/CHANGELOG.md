# Changelog

## Unreleased

### Changed: an incomplete status list is refused (2026-12-18)

- Both readers of commit statuses (the CI gate and the `release-sums` binding) use `cidf`'s `statuses_listing` and refuse a list
  that `cidf` reports as cut (`truncated`) or whose forge total (`X-Total-Count`) is larger than the rows read. The 1000-row
  refusal stays as a fallback. `cidf` is pinned to the commit that adds the flag.

### Added: the `spool` source (2026-12-18)

- A permit target may say `source = "spool"`: `cidd deliver --bundle-dir <dir> --bundle-owner <account|uid>` reads
  `release.json`, `SHA256SUMS` and `bundle.tar.gz` of one commit and program from the build unit's directory and
  never writes there. The spool is refused unless it, its parents and its files are owned by root or the build unit's
  account and not writable by anyone else, no component is a symlink, and each file has one link. The strictest
  source: no job token can touch what is delivered. `package` stays strict, `release` the declared weaker option.

### Added: the `release-sums` status binding (2026-12-18)

- For `source = "release"`, every status of the context `release-sums` on the delivered commit must carry
  `sha256:<digest of the fetched SHA256SUMS>` and at least one must be `success`; a conflicting or missing one refuses
  the delivery (tamper-evident, not tamper-proof). No asset may be newer than the newest required success status.

### Added: `release_authors` (2026-12-18)

- A permit target may list `release_authors`: with `source = "release"`, a release created by another account is
  refused before anything is downloaded. Empty (default): any creator, recorded in the journal.

### Added: the release can come from a forge release's assets (2026-12-18)

- A permit target may say `source = "release"`: `release.json`, `SHA256SUMS` and `bundle.tar.gz` are the assets of the
  forge release `delivery-<program>-<commit>` of the delivered repository, which the pipeline job can create with its
  own token (it cannot write generic packages). `source = "package"` (the default) is unchanged.
- `SHA256SUMS` is fetched first and compared with `--expect-sums` before the other two files are downloaded; an
  asset replaced afterwards fails its hash. A download address outside the forge's own https origin is refused.
- The journal stays a generic package file written with `package-token`; it is never a release asset.
- The permit decides per target whether the release's own sums are enough: `sums = "external"` (default) makes
  `--expect-sums` mandatory, `sums = "release"` lets a host unit omit it (it has no trusted channel for sums), so a
  caller cannot lower the level by leaving the flag out. The trust is stated in the README and the contract. For a `release`
  source the release must exist and not be a draft, and its creator is recorded in the journal.

### Changed: delivery runs in a host unit with credential files (2026-12-18)

- The Cloudflare token is the file `cloudflare-token` of the unit's credentials directory (`$CREDENTIALS_DIRECTORY`
  or `--credentials-dir`), read only after every gate has passed; the forge token is `forge-token` and the
  journal's package-write token is `package-token` (the job token cannot write packages). The environment variables
  remain as a fallback for tests and development only, used only when there is no directory.
- New gate: the permit's `required_statuses` must all be `success` on the commit (the CI status). The release is
  fetched and verified (sums, metadata, bindings) before the token is read.
- `GITHUB_EVENT_NAME` and `GITHUB_REF` are optional (absent in a unit); checked when present.

### Added: R2 jurisdiction (2026-12-18)

- An R2 binding may carry `jurisdiction` (`eu`, `fedramp`, `fedramp-high` or `us`); it is sent in the version metadata. The permit names
  buckets as `"bucket"` (no jurisdiction) or `{ bucket = "...", jurisdiction = "eu" }` (exactly that jurisdiction).
  A jurisdiction the permit does not name, a missing one, or another one is refused.

### Changed: the Worker size cap follows the platform (2026-12-18)

- The 10 MiB uncompressed cap on `worker/` is replaced by Cloudflare's documented Worker size limit, 64 MiB
  uncompressed (Free and Paid; "there is no compressed size limit"), counting source maps. Per module and in total,
  in the release check and again in the uploader. The 128 MiB release total stays as the generous second bound.

### Changed: delivery has one mode, a job of the repository's pipeline (2026-12-18)

`cidd` is the same program; only its host changes. Delivery runs as a job rendered by `ccid` on a push to `main`
after the release job of the same commit is green.

- Removed: `--state-dir` with its state files, the unfinished-run restore, the `state_conflict` outcome and the
  file lock; `--credentials-dir`, `--forge-token-file` and `--permit <file>`; the `--mode operator|ci` option
  (there is one mode); the `TimeoutStopSec` and unit documentation. Concurrency is the job's `concurrency:` plus
  the existing comparison with the live version (supersede check), which stays.
- Added: the environment contract (`CIDD_CLOUDFLARE_TOKEN`, `CIDD_FORGE_TOKEN`, `GIT_SSH_COMMAND` from the job's
  fetch key, `GITHUB_EVENT_NAME`, `GITHUB_REF`) and `--permit-repo <ssh url>`.
- Added: the guard before the Cloudflare token is opened (push on `refs/heads/main`, the commit is the head of
  `main` or an ancestor of it, the forge reports the signature verified by an SSH key in the permit's
  `allowed_signers`); outcome `refused` (also when the permit cannot be read: no journal for a commit the guard has not accepted).
- Changed: the permit is TOML, read from `delivery/<repository>.toml` at `main` of the private
  declarations repository with git over SSH and the job's read-only fetch key (no new key); `credential` is gone; `allowed_signers` and `first_activation`
  are new; outcome `not_activated` for a target without `first_activation`.
- Changed: `--expect-sums` is the release job's own `SHA256SUMS` of the same commit; the registry's copy must be
  byte-identical and the other two files must match its lines.
- Docs: the secret-isolation rule (`cidd` is the only step that sees the token and runs no project code).
