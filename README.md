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
