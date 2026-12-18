# The deliver and rollback job: contract for the ccid builder

This is the exact contract between `ccid` (which renders the job) and `cidd` (which the job runs). The behaviour
of `cidd` itself is in the README.

## Command line

```
cidd deliver  --forge <https url> --repo <owner/name> --commit <40 lower hex> --target <name> --run <id>
              --permit-repo <ssh://git@host[:port]/owner/name.git> --expect-sums <file>
              [--deadline-secs <n=120>] [--dry-run]
cidd rollback --forge <https url> --repo <owner/name> --commit <40 lower hex> --target <name> --run <id>
              --permit-repo <ssh url> --to-version <version id> [--deadline-secs <n>]
```

| Argument | Value in the rendered job |
|---|---|
| `--forge` | `$GITHUB_SERVER_URL`. Must be https and a forge `cidf::known`/`cidf::detect` recognises as Forgejo (or Gitea); the guard's branch and signature calls speak Forgejo's API only |
| `--repo` | `$GITHUB_REPOSITORY` |
| `--commit` | deliver: `$GITHUB_SHA`. rollback: the job's own `$GITHUB_SHA` (a `workflow_dispatch` on main, so main's head); it names where the journal and status are written, not the version rolled back to |
| `--target` | the target name of `.ci/delivery.toml` |
| `--run` | `"$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT"`: unique per attempt, because the journal is an immutable generic package file |
| `--permit-repo` | the product family's private declarations repository as an `ssh://` URL (only that form is accepted) |
| `--expect-sums` | the release job's own `SHA256SUMS` of the same run, as a file |
| `--to-version` | a rollback input of the `workflow_dispatch` (`${{ inputs.version }}`) |

## Environment

| Variable | Set by | Notes |
|---|---|---|
| `CIDD_CLOUDFLARE_TOKEN` | the cidd step's `env:` only, from the Actions secret | the one Cloudflare variable; read only after the guard, the permit and the first activation passed |
| `CIDD_FORGE_TOKEN` | the same step, `${{ github.token }}` | see "Job token permissions" |
| `GIT_SSH_COMMAND` | `ccid job-run` from `fetch_keys` | read-only deploy key of the declarations repository, `StrictHostKeyChecking=yes`, pinned `known_hosts`; `ccid` must strip `CCID_FETCH_KEY_*` from cidd's environment; cidd refuses to start without it and has no ssh fallback |
| `GITHUB_EVENT_NAME`, `GITHUB_REF` | the runner | `push` and `refs/heads/main` for deliver; `workflow_dispatch` and `refs/heads/main` for rollback |

## Job shape (deliver; one job per target)

```yaml
deliver-<target>:
  runs-on: linux
  needs: [release]                         # the release job of this run, green
  if: github.event_name == 'push' && github.ref == 'refs/heads/main'
  timeout-minutes: <deadline + 300 s, rounded up>
  concurrency: { group: deliver-<target>, cancel-in-progress: false }
  steps:
    - cidd:   # no secret: the pinned release from the channel, sha256 checked -> $RUNNER_TEMP/cidd
    - sums:   # no secret: the SHA256SUMS artifact of the release job of THIS run -> $RUNNER_TEMP/SHA256SUMS
    - deliver:                              # the ONLY step with a secret
        env:
          CIDD_CLOUDFLARE_TOKEN: ${{ secrets.<name> }}
          CIDD_FORGE_TOKEN: ${{ github.token }}
          CCID_FETCH_KEY_<READ_KEY>: ${{ secrets.<READ_KEY> }}
        run: <started through ccid job-run> "$RUNNER_TEMP/cidd" deliver --forge "$GITHUB_SERVER_URL" \
               --repo "$GITHUB_REPOSITORY" --commit "$GITHUB_SHA" --target <target> \
               --run "$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT" --permit-repo <ssh url> \
               --expect-sums "$RUNNER_TEMP/SHA256SUMS"
```

The rollback job has the same shape without `needs:` and the push condition, on `workflow_dispatch` (restricted to
main), running `cidd rollback ... --to-version ${{ inputs.version }}`.

## What `ccid render --check` must enforce (golden cases)

1. The Cloudflare secret appears only in the `deliver` step's `env`: not at job level, not in another step, not in a
   step that runs project code. A golden case that injects it into a build step must be refused.
2. The job has no checkout and runs no project or dependency code; no `set -x`.
3. The job declares `fetch_keys` and the top-level `known_hosts`.
4. The `sums` step takes the artifact of the release job of the same run (`needs: release`), never the registry
   copy: the check proves nothing if both come from the registry. The `cidd` step fetches the pinned release by
   sha256 as `ccid` does for its own channel.
5. `--run` includes the run attempt.
6. The job timeout covers the delivery deadline plus 300 s, and the runner gives SIGTERM time before SIGKILL (a
   hard kill between promote and the end of verification leaves the new version live and unverified until the next
   delivery or a rollback).

## Job token permissions (a render requirement)

The job token (`CIDD_FORGE_TOKEN`) must be able to: write commit statuses on the delivered repository; read its
branches, commits (with the signature verification) and compare; read and write generic packages of the
organisation (the release is read, the journal `delivery-<target>-<run>.json` is written); read the repository's
`.ci/delivery.toml` at the commit.

## Exit codes and the run summary

| Outcome | Exit | Job |
|---|---|---|
| `delivered`, `already_live`, `superseded`, `dry_run`, `rolled_back_by_hand` | 0 | green |
| `not_permitted`, `not_activated` | 0 | green, but nothing was delivered: the commit status `delivery/<target>` is `pending` with `awaiting the permit` or `awaiting first activation`; ccid should surface that description in the run summary |
| `refused`, `failed`, `stopped`, `rolled_back`, `rollback_failed`, `interrupted` | 1 | red |
| bad arguments or a missing environment variable | 1 | red, nothing written |

## Open for ccid

The exact `ccid job-run` invocation that wraps a step command (cidd only needs `GIT_SSH_COMMAND` in its
environment and no `CCID_FETCH_KEY_*`).
