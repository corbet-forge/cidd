# cidd

<!-- ccid:security:begin (rendered by ccid render; do not edit by hand) -->
**Security and dependencies:** watched by Renovate (with OSV vulnerability alerts); an update is merged only when its tests pass. See the [security policy](SECURITY.md).
<!-- ccid:security:end -->

The delivery letter of the forge family `cid`: bring a published package or bundle to its target.

The packages of this letter are the members of one Cargo workspace, each in a directory of its own.

| Package | Kind | What | Where |
|---|---|---|---|
| `cidd` | library and binary | Deliver a published release to its target, prove it, record it, roll back (first driver: a Cloudflare Worker) | [`cidd/`](cidd/README.md) |
| `cdpl` | library, binary (`nixdeploy`), publisher scripts and contrib helpers | Delivery of prebuilt Nix closures: signed release pointers, receiver, delta sizing, activation, rings, rollback, publisher worker and metrics helpers | [`cdpl/`](cdpl/README.md) |

CI is declared once, in `.ci/ccid.toml`.

## Releases

A release is cut by dispatching its release workflow on `main`. It carries, with a `SHA256SUMS` file, on the forge's release page. A deployer consumes a release by pinning its version and the checksum from `SHA256SUMS` and never compiles.

| Program (workflow) | Asset | What |
|---|---|---|
| `cidd` (`.forgejo/workflows/release-cidd.yml`) | `cidd-v<version>-x86_64-unknown-linux-musl` | the binary, static (musl); `cidd --version` names the release |
| `cidd` (`.forgejo/workflows/release-cidd.yml`) | `cidd-v<version>-aarch64-unknown-linux-musl` | the binary, static (musl, aarch64); `cidd --version` names the release |
| `cdpl` (`.forgejo/workflows/release-cdpl.yml`) | `nixdeploy-v<version>-x86_64-unknown-linux-musl` | the binary, static (musl); `nixdeploy --version` names the release and `nixdeploy publish-queue --help` answers |
| `cdpl` (`.forgejo/workflows/release-cdpl.yml`) | `nixdeploy-v<version>-aarch64-unknown-linux-musl` | the binary, static (musl, aarch64); `nixdeploy --version` names the release and `nixdeploy publish-queue --help` answers |
| `cdpl` (`.forgejo/workflows/release-cdpl.yml`) | `nixdeploy-publisher-v<version>.py` | the publisher's queue worker |
| `cdpl` (`.forgejo/workflows/release-cdpl.yml`) | `nixdeploy-publication-v<version>.sh` | the build side's descriptor helpers |
| `cdpl` (`.forgejo/workflows/release-cdpl.yml`) | `fleet-wait-v<version>` | the wait tool |
| `cdpl` (`.forgejo/workflows/release-cdpl.yml`) | `cdpl-contrib-v<version>.tar.gz` | the `cdpl/contrib/` helper scripts (metrics, selectors, publish guard, render source, pointer, render-to-workloads, render-land, deadman, reachability-gate, publish-helpers, publish-phases) |

The releases are declared once, in `.ci/release.toml`; each program is built from the commit the release is dispatched on by its build script in `.ci/` (`cidd-release-build.sh`, `cdpl-release-build.sh`), only when a release is dispatched. The changes of each `cdpl` release are in [`cdpl/CHANGELOG.md`](cdpl/CHANGELOG.md).
