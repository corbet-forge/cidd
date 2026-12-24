# cdpl

Delivery of prebuilt system closures: signed release pointers, receivers and activation. The deployment system's own code,
released as files; the Nix modules that run it on a machine live in the deployer repository `nixdeploy`, which fetches a
release of this repository by version and checksum and compiles nothing.

| Path | What it is |
|---|---|
| `src/`, `tests/`, `Cargo.toml` | `nixdeploy`, publisher and receiver in one binary: `publish` signs a manifest naming what each machine should run; `receive` sizes that change against the machine's OWN store from narinfo metadata and activates, refuses, or routes the refusal to a reimage, reporting a typed outcome; `promote`, `rollout`, `notify`, `watch`, `recover`, `verify-release` around them; `ci-gate` lets nothing be published that CI has not passed; `fleet-render` renders a cluster's configuration from main and publishes it (`nixdeploy --help`) |
| `lib/schema.json` | the manifest schema, compiled into the binary |
| [`publisher/`](publisher/README.md) | the publisher's queue worker (Python) and the build side's descriptor helpers (sh + jq) |
| `contrib/metrics/` | the metrics writer helpers (`nixdeploy-metrics`, `nixdeploy-box-metrics`) and their tests |
| `contrib/selectors/` | the host/plane selector grammar for delivery actions (`nixdeploy-selectors`: allow-lists, deny-list, named selectors) and its test |
| `contrib/guard/` | the fleet-publish no-downgrade guard (`publish_guard`) and unit coalescing (`publish_coalesce`) helpers and their test |
| `contrib/render/` | the landed-revision choice for cluster rendering (`render_source_home`, `render_source_fra`, `render_head_is_landed_source`; the generated tree is declared by the caller) and its test |
| `contrib/pointer/` | the signed `stable.json` pointer reader (`verified_payload`, `revision`, `fetch`, verified through `nixdeploy verify-release`) and its stdlib-only test |
| `contrib/render-to-workloads/` | the sealed one-commit render publisher into the workloads repository; the targets, addresses, host key and commit identity are the deployer's (`WORKLOADS_*`, see the script's header) (signed render with the `Argocd-gpg-seal` step; needs `git`, `gpg`, `rsync`, `ssh`, and takes `COPY_TO_WORKLOADS` as the copy step stand-in point) and its test. It ships inside the `cdpl-contrib-v<version>.tar.gz` asset |
| `contrib/deadman/` | the dead-man switch for hand-driven network changes (`deadman.sh`): arms a countdown (`DEADMAN_STATE`, `DEADMAN_REJECTED_FILE`, `DEADMAN_PLANE`, `DEADMAN_PAUSE`; the `DEADMAN_SYSTEMD_RUN_DIR`, `DEADMAN_CURRENT_SYSTEM` and `DEADMAN_PROFILES_DIR` overrides default to the production paths) that rolls back to the armed generation on expiry and holds the paused timers until `release`, and its hermetic test. It ships inside the `cdpl-contrib-v<version>.tar.gz` asset |
| `contrib/reachability-gate/` | the post-activation reachability health gate (`reachability-gate.sh`): the LAN address and route, the gateway, the LAN peers, the sshd banner and (optionally) the overlay address and peers, all configured through `GATE_*` variables, and its hermetic test. It ships inside the `cdpl-contrib-v<version>.tar.gz` asset |
| `contrib/publish-helpers/` | the fleet publication helpers sourced by host-closure publication jobs: the crash-recoverable heartbeat-directory lease (`fleet-cache-lock`, configured through `FLEET_CACHE_LOCK` and the `FLEET_LOCK_*` variables), the evaluation-receipt cache (`fleet-eval-cache`, schema 1, keyed on the source, lock, client, daemon, system, hosts, planes and exclude inputs), the scheduled-run slot check (`fleet-cron-slot`, the full slot is the quarter holding minute 17) and best-effort phase timings (`fleet-phase-metrics`), and their tests. It ships inside the `cdpl-contrib-v<version>.tar.gz` asset |
| `contrib/publish-phases/` | the two-phase fleet publication transaction (`fleet-build-phases`): phase A realizes every selected installable in one batch and leaves per-run out-links as GC roots; phase B, under the cache-writer lease, audits the union once, publishes to the signed cache once and writes the mirror-spool request. Also batched realization with retention roots in one Nix invocation (`fleet-batched-realization`, a sourced helper that keeps host and retained Cargo outputs referenced until the stable retention roots and the publication transaction have taken their own references). Also the source-freshness helper (`fleet-source-current`): the deployer's `FLEET_BUILD_INPUTS` list of build-relevant paths, whether remote main carries newer build inputs than a checkout, and the last-full-build marker (`fleet_build_record_success`, `fleet_build_is_current`). Also the no-kernel-compile guard (`no-kernel-compile-guard`): never compile a kernel in CI; it reads `nix build --dry-run` output and refuses when a kernel derivation would build locally, allows the `<kernel>-modules` / `-modules-shrunk` repack of a cached kernel, and `nocompile_check` returns 0/1/2. Also the historical gitlink URL rewriting (`fleet-package-sources`): `prepare_fleet_package_sources` sets Git's `insteadOf` for pinned sources that have moved, from the deployer's table (`FLEET_SOURCE_REWRITES`, `FLEET_SOURCE_FORGE`). Sourced libraries (not executable) and their tests. It ships inside the `cdpl-contrib-v<version>.tar.gz` asset |
| `contrib/publish-trigger/` | the publication trigger (`publish-newest-green`): resolves the newest green commit of `main`, refuses anything not newer than the signed pointer, and starts `fleet-publish@<sha>` / `fleet-render@<sha>`; reads `FORGE_TOKEN`, `GITHUB_EVENT_NAME`, `GITHUB_SERVER_URL`, `GITHUB_REPOSITORY` and optional `FLEET_CI_GATE_WORKFLOWS` / `FLEET_CI_GATE_CONTEXT_MAP` (settings stay with the caller), and its hermetic test. It ships inside the `cdpl-contrib-v<version>.tar.gz` asset |

```
cargo test --locked -p nixdeploy
sh cdpl/publisher/nixdeploy-publisher.test.sh
sh cdpl/publisher/nixdeploy-publication.test.sh
bash cdpl/contrib/metrics/nixdeploy-metrics.test.sh
bash cdpl/contrib/metrics/nixdeploy-box-metrics.test.sh
sh cdpl/contrib/selectors/nixdeploy-selectors.test.sh
bash cdpl/contrib/guard/fleet-publish-guard.test.sh
bash cdpl/contrib/render/render-source.test.sh
python3 cdpl/contrib/pointer/test_pointer.py
bash cdpl/contrib/render-to-workloads/render-to-workloads.test.sh
bash cdpl/contrib/deadman/deadman.test.sh
bash cdpl/contrib/reachability-gate/reachability-gate.test.sh
sh cdpl/contrib/publish-helpers/fleet-cache-lock.test.sh
sh cdpl/contrib/publish-helpers/fleet-eval-cache.test.sh
sh cdpl/contrib/publish-helpers/fleet-cron-slot.test.sh
sh cdpl/contrib/publish-helpers/fleet-phase-metrics.test.sh
sh cdpl/contrib/publish-phases/fleet-build-phases.test.sh
sh cdpl/contrib/publish-phases/fleet-batched-realization.test.sh
sh cdpl/contrib/publish-phases/fleet-source-current.test.sh
sh cdpl/contrib/publish-phases/no-kernel-compile-guard.test.sh
sh cdpl/contrib/publish-phases/fleet-package-sources.test.sh
bash cdpl/contrib/publish-trigger/publish-newest-green.test.sh
```

Build: `cargo build --release --locked`. Run: `nixdeploy --help` lists the subcommands; `publisher/` is run as it is (its settings are listed in its own README).

The crate's tests start no external tool: the store, the substituter and the clock are fakes. The publisher tests need
`python3` and `jq`.

## Releases

A release is cut by dispatching the release workflow (`.forgejo/workflows/release-cdpl.yml`) on `main`. The releases are declared once in `.ci/release.toml`; each program is built from the commit the release is dispatched on by its build script in `.ci/` (`cdpl-release-build.sh`), only when a release is dispatched. It carries, with a `SHA256SUMS` file, on the forge's release page:

| Asset | What |
|---|---|
| `nixdeploy-v<version>-x86_64-unknown-linux-musl` | the binary, static (musl), no libraries at run time; `nixdeploy --version` names the release |
| `nixdeploy-v<version>-aarch64-unknown-linux-musl` | the binary, static (musl, aarch64); `nixdeploy --version` names the release |
| `nixdeploy-publisher-v<version>.py` | the publisher's queue worker |
| `nixdeploy-publication-v<version>.sh` | the descriptor helpers |
| `cdpl-contrib-v<version>.tar.gz` | the `cdpl/contrib/` helper scripts (metrics, selectors, publish guard, render source, pointer, render-to-workloads, deadman, reachability-gate, publish-helpers, publish-phases, publish-trigger), entries sorted, owned by 0:0, mtime fixed to the commit time |

The receiver starts `nix`, `nix-store` and the activation commands of the machine by name or by configured path. A deployment consumes a release by pinning its version and the checksum from `SHA256SUMS`; the deployer repository `nixdeploy` fetches the files and verifies them. The changes of each release are in [CHANGELOG.md](CHANGELOG.md).

## Transitions

A state-changing activation is a journaled transition, not one instant. Before it changes anything the receiver writes
`transition-<plane>.json` in its state directory: the target, the predecessor, the deployment set, the phase
(`intent`, `switching`, `switched`, `verifying`, then `completed`, `rolledBack` or `blocked`), the mounts the target expects and the
services that must return. At the start of every run an unfinished journal is finished FORWARD before any publication is read:
`intent` (nothing started) is closed, a later phase has its target activated again (which also completes a switch that was cut
short) and judged by its own gate.

`activation.supervisor` is a command that runs the switch under a unit of its own and waits (for example
`systemctl start --wait <unit>` of a unit whose `ExecStart` is `nixdeploy switch -config <config>`). The receiver then reads the
result from the journal; stopping the receiver stops only the waiting. `activation.pending` is a probe (exit 0 = an interrupted
switch left work behind) that makes the receiver complete such a switch before it accepts any target. Without either option the
receiver spawns `activate` itself, as before, and still journals.

### The gate judges the activation, not the machine

A target's shipped receiver config may carry a `contract` next to `healthGate`. After the gate commands pass, the receiver
checks it: `mounts` must be mounted (`/proc/self/mountinfo`), every unit in `services` (state `active` or `inactive`),
`mustReturn` (stopped on the way, must be back) and `baseline` (indispensable whatever changed) is asked its state through
`stateCommand`, every `readiness` command must exit zero, and the generation about to run must still be able to read a
signed publication from its own sources (a machine that cannot receive its next target cannot be repaired). A failed
required fact fails the gate; a probe that cannot run makes it unavailable (no rollback, as for a broken `healthGate`
command). A unit that is failed after the switch and was not failed before it (`failedCommand`, snapshotted when the transition is decided) is a failure of THAT switch and fails the gate, unless the contract names it or lists it as `informational` or `deferred`. Everything else is only reported, in the log, in `contract-<plane>.json` and in the metric `nixdeploy_contract_notes`: failures that were already there, and `deferred` units, which depend on something the activation restarts and are started with
`startCommand` only once the rest holds, each reporting its own result. With `activation.selectedExitCodes` (NixOS: `[4]`),
a switch that selected the target but reported failed jobs goes on to the contract instead of being rolled back, for targets
that declare one; without a contract nothing changes.

### The floor: the old closure does not come back

Not going back automatically is not enough: a later publication can name the old closure again (a revert under pressure), and
the boot menu can fall back to it. A closure that changes how persistent state is read declares `transition.stateEpoch = N`.
When its transition crosses the point of no return the receiver writes `floor-<plane>.json` (epoch N), durably, BEFORE the
switch can write anything. From then on every closure whose own epoch (0 for one that declares nothing) is below the floor is
refused with stage `floor`: as a new target, on resume, when completing a switch, and as the supersede of a blocked
transition; and an active closure below it is not called current. A target that declares `migratesFrom = N` is the only way
down (it is the procedure that reads the newer layout back); it lowers the floor to its own epoch when it crosses. To lower the
floor by hand remove the file.

The bootloader: `switch-to-configuration` installs the boot entry of the target BEFORE it stops anything, so a switch that has
begun boots the target. What the receiver cannot do is stop the boot menu or systemd-boot boot counting from falling back to an
older entry later; the floor then makes the receiver refuse to call that older closure current and keep converging forward, and
the nixdeploy module asserts that boot counting is off on a host that declares a transition. After completion, remove the
pre-change generations from the boot menu.

### The pointer, replay and the receiver's result

`promote --pointer` adds a second channel. `channels/stable.json` stays the bare release in every mode (so a receiver that
predates pointers keeps reading it); `channels/stable.pointer.json` is a signed pointer:
`{ originEpoch, generation, deploymentSetId, predecessorDeploymentSetId, release }`, the release being the immutable release
envelope itself (both signatures verify). The generation rises with every promotion and is never reused, so going back is a new
generation that names an older set. The receiver keeps the newest (epoch, generation) it accepted in `pointer-<plane>.json` and
refuses an older one (replay), another set under the same one (fork) and a publication without a pointer afterwards (downgrade).
The marker is the receiver's memory: delete the file to reset a plane on purpose.

An origin that is restored from a backup counts its generations from further back and would be refused as a replay by every
receiver. The declared recovery is the origin epoch: `promote --pointer --origin-epoch N` (N never goes down; the queue worker's
`NIXDEPLOY_PUBLISH_ORIGIN_EPOCH`) makes the origin's pointers rank by epoch first. Only the holder of the signing key can do it.

Migration, in this order: (1) release v0.2.0 and roll it out WITH the plain channel only, every receiver listing the plain
source; (2) when every host's report shows v0.2.0, turn pointer mode on (the plain channel does not change) and add the pointer
source to the receivers' `manifest.sources`; (3) retire the plain channel only when every host reads pointers. A host that was
offline for a week still reads the plain channel and upgrades.

What became of each generation is written to `result-<plane>.json` (state directory, world-readable): `applied` (the machine runs
the target, judged), `superseded` (a newer generation was applied, or the older one was refused as a replay), `blocked` (past a
point of no return, or waiting for a reimage), `failed`; `appliedGeneration` with `appliedOriginEpoch` is the one-read answer,
since a newer application satisfies every older notification. A hold writes nothing: it decides nothing. This is the receipt of
ARRIVAL; the publisher's read-back of its own origin proves only publication, and the two are kept apart. A remote publisher reads
the same fact from the activation report (`report.rs`), which carries the deployment-set id.

### Rollback is conditional

Going back is only safe while the old software can still run against the state the new one touched. A release can say where
that stops: `promote --no-return HOST/PLANE=switch|gate[:NEEDS]` writes `transition` into the signed plane entry. With `switch`
(a storage-format change: the new writers may run before the switch has ended) the predecessor is never activated once the
switch has been started; with `gate` only once the target is active and being judged. Past that point a failure leaves the
machine as it is, pins nothing and ends as `failed` with stage `blocked`, whose detail says what the transition needs; every
later run continues it forward (activate again, judge again). Without a declaration a failure is pinned and rolled back, as
before.

## Restarts

A live switch cannot replace the running kernel. A publication run records that a restart is owed
(`restart-<plane>.json`, `restartRequired`), with `restart` in the receiver config or where `activation.installForBoot`
is set. Without `restart` that is all: the record waits for whoever restarts the machine, and a switch back to the
running kernel clears it. With it `nixdeploy restart`, started by the machine's own
timer, restarts it: `restartSent` is written before the command runs, `startVerified` once a run in the new boot
passed (and `confirmed`, if given, agrees), `startFailed` when the machine came up with another system. A failed start
pins the target, and its kernel, when the machine came up with another one, is not restarted into again. No restart,
with the reason recorded and printed, when: the running system has not passed this receiver's gate, it changes the
state epoch or passed a point of no return, `armed` (nothing can end a restart that hangs) or `gate` says no, or that
kernel failed before. A new system that starts and then fails its own gate is neither pinned nor rolled back: every run
reports it, and only the machine's own way back to the old boot entry leaves it.

`activation.inhibited` exits 10 for a target the running system cannot be switched to live. It is not switched to:
`activation.installForBoot` makes it the next boot, once, and the machine is `restartRequired` like with a new kernel
(without `restart` it stays so until somebody restarts). An install that fails is tried once more
(`retryFailedActivation`), then the target is pinned. Any other failure of that question is an error and changes
nothing. After any restart, also one this program did not send, the machine has to run what was recorded as its next
boot, and that start is judged like one it sent (a run that passed, `confirmed`); anything else pins that target. The
first run that passes on a target that came this way lifts the pin of an older one, as a live switch does. An installed
target the publication has stopped naming is not restarted into; when the publication names the running system again,
every run makes that one the next boot until it has worked.

After a failed start the loader still names the system that failed. On a machine without boot counting (no
`restart.confirmed`) the system somebody chose instead becomes the next boot, through `activation.installForBoot`, in the
first run in which it passes its own gate, so that the next power cut does not start the failed one again. `holdWhile`
and the floor are asked before, a target past its point of no return keeps its place, and `loaderHolds` in the state
names the failed system until the loader is written; every run tries again.

A kernel that did not start is listed in `failedKernels` of `restart-<plane>.json` in the state directory and is not
restarted into again. It leaves the list when it runs after all, in a boot that passed (and is `confirmed`). To try it
again, remove it from that list (and remove `rejected-target-<plane>.json` if the same target is to be taken).
On a machine without boot counting (no `restart.confirmed`) a target with a listed kernel is not taken at all, neither
live nor for the next boot: a power cut would start that kernel again and nothing would bring the machine back. The run
fails with stage `compatibility` and pins nothing, the reason stands in `restart-<plane>.json`, and the next target with
another kernel is taken as ever. So is one whose kernel runs now, because somebody started it by hand.
`realizeWrapper` puts a command in front of the fetch, to bound its memory.

## The publisher as a subcommand

`nixdeploy publish-queue` (`src/publish_queue.rs`) is the Rust queue worker: the same checks, messages and stdout lines as
`publisher/nixdeploy-publisher.py`, but it calls `promote` in process instead of spawning the configured runtime, so the
publisher container no longer needs Python 3. The Python worker stays for transition compatibility until a later `infra`
switch adopts the subcommand from a published release; the two shell tests in `publisher/` remain the external contract
for both.

What the subcommand carries over, item for item: strict JSON reading that refuses duplicate keys at every nesting level
(a `serde` visitor, not serde_json's default `Value`); immutable `O_NOFOLLOW` descriptor reading (`0444`, at most 1 MiB,
unchanged across the read); the descriptor checks (`requestId` canonical SHA-256, `sha256:` deployment set, token and
plane allow-lists, store-path containment with no symlink escape, exact UTC `builtAt`); the canonical request encoding
(sorted keys, compact separators, Python `json.dumps` string escaping); the drain loop (newest first, one pass or a
watch window polled at an interval); the in-process hand-over to `promote`; and the terminal-result read plus directory
`fsync` before a queue root is removed. Configuration is flags with the Python worker's environment variables as
defaults (`NIXDEPLOY_PUBLISH_QUEUE`, `NIXDEPLOY_PUBLISH_STATE`, `NIXDEPLOY_MANIFEST_SIGNING_KEY`,
`NIXDEPLOY_STORE_ROOT`, `NIXDEPLOY_PUBLISH_POINTER`, `NIXDEPLOY_PUBLISH_ORIGIN_EPOCH`,
`NIXDEPLOY_PUBLISH_WATCH_SECONDS`, `NIXDEPLOY_PUBLISH_WATCH_INTERVAL`).

## Licence

LGPL-3.0-only WITH LGPL-3.0-linking-exception; see [LICENSE.md](LICENSE.md).
