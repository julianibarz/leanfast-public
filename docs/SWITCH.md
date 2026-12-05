# Switching Left to Solve to a new leanfast release

One page for the swarm side. `PATH` is the new release directory (`path` in its `release.json`), `OLD`
the release in use now. Details: `PATH/INSTALL.md`, "Switching a swarm to this release".

## Run

1. `cd PATH && sha256sum --quiet -c SHA256SUMS` prints nothing.
2. `PATH/install.sh --failover OLD_STATE/run/leanfastd.sock` (add `--share F` if the machine has other
   load). Bundles go to `~/lefttosolve/coord/leanfast/bugs` unless `--bug-dir` says otherwise.
3. `PATH/selftest.sh` prints `selftest PASS`.
4. `nohup PATH/bin/leanfastd-run >/dev/null 2>&1 &`, then wait until `PATH/bin/leanfastd status` shows
   `health.indexes.ready: true` twice, more than 2 s apart.
5. Put `PATH/bin` first on the swarm's `PATH` (or link its `lean` to `PATH/bin/lean`). Leave the old
   server running: it is the failover and the way back.

## Watch during the first hour

Every few minutes: `PATH/bin/leanfastd status` and `PATH/bin/leanfastd bugs`.

| Where in `status` | Fine | Act |
|---|---|---|
| `healthy`, `lost_threads` | `true`, 0 to 2 | `false` for more than a few minutes |
| `health.restarts.count` | empty, or one restart (by cause) | several within the hour, or `watchdog`: roll back |
| `health.crashes.suspects`, `.answered` | 0 | a crash answer (134) on a file stock checks: report it |
| `health.stalls.count` | 0 | above 0: a stall dump is in `health.stalls.last_dir` |
| `health.stop_refused` | `[]` | a check listed for minutes: send its row (reasons, threads) |
| `memory.lanes` | `solo_running` mostly `null`, `heavy` and `solo` small | `solo_wait_reason` set for minutes while small checks still flow is expected; queued checks that never start are not |
| `memory.given_up_checks` | empty or short | growing steadily |
| `admission` | `"open"` most of the time | `"memory"` for long stretches: lower the load or `--share` |
| `answers.error`, `answers.crash` | 0 | any: `leanfastd bugs` has the bundle |

`leanfastd bugs` lists bundles with their `kind`. Expected with any Lean, as with stock: `timeout`,
`memory-culprit`, `given-up` (files that ran away). Ours to look at: `crash`, `stall`, `internal-error`,
`watchdog`, `memory-victim`, `quarantine`, `no-answer`. Pass those bundle ids to the leanfast side.

A client's exit code is stock's, plus 124 (timeout), 130 (cancelled), 137 (memory), 134 (the file crashed
the server twice) and 70 (internal error, with a bundle); 75 means no server answered.

## Roll back

1. Point the swarm's `lean` at `OLD/bin/lean` again (restore `PATH` or the link).
2. `PATH/bin/leanfastd shutdown`. Clients already waiting fail over to the old server.
3. Keep `PATH`'s state directory (`log/leanfastd.log`, the store) and the bundles for the report.
