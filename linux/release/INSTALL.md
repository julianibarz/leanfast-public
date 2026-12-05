# leanfast @VERSION@ for Linux x86_64

leanfast answers `lean FILE` with the same standard output and exit code as stock Lean 4.33.1, from a
server that keeps Lean's elaborator, imports and results in memory. `bin/lean` is the drop-in.

There is never a stock fallback: when no leanfast server gives a verdict, the client says so on stderr,
files a bug bundle and exits with one of the codes below. It never runs stock Lean.

## Prerequisites

- Linux x86_64 with glibc at least `glibc_min` in `manifest.json`.
- The Lean toolchain 4.33.1, the very build in `manifest.json` (`toolchain.githash`); `install.sh` checks
  `lib/lean/libleanshared.so` against `etc/toolchain.sha256`. Default place:
  `~/.elan/toolchains/leanprover--lean4---v4.33.1`.
- For files that import Mathlib: the Mathlib build they import, on `LEAN_PATH` as for stock Lean (the
  client passes its working directory and `LEAN_PATH` to the server). Name that build with
  `--deps-fingerprint`, and change the name whenever the build changes.
- bash and coreutils; python3 only for `tools/lfprof.py`.

## Install

The release directory is read-only and can live anywhere; nothing in it names a machine or a path.
What is particular to this machine goes to `~/.config/leanfast/@VERSION@/` (`LEANFAST_LOCAL` moves
`~/.config/leanfast`):

    ./install.sh [--toolchain DIR] [--state DIR] [--bug-dir DIR] [--deps-fingerprint ID] [--failover SOCKET]
                 [--share F] [--concurrency N] [--thread-budget N] [--memory-idle-gb G] [--memory-soft-gb G]
                 [--memory-hard-gb G] [--memory-abort-gb G] [--memory-check-gb G] [--memory-solo-gb G|auto]
                 [--force]
    ./selftest.sh

`install.sh` links the toolchain there as `toolchain` and writes `leanfast.json` from
`etc/leanfast.json.template`, sized for the machine it runs on, and prints what it chose:

| Key | Default | Flag |
|---|---|---|
| `concurrency` | online CPUs × F, at least 1, at most 64 | `--concurrency N` |
| `thread_budget` | = `concurrency` | `--thread-budget N` |
| `memory_idle_restart_gb` | MEM × F × 30/64 | `--memory-idle-gb G` |
| `memory_soft_gb` | MEM × F × 40/64 | `--memory-soft-gb G` |
| `memory_hard_gb` | MEM × F × 48/64 | `--memory-hard-gb G` |
| `memory_abort_gb` | MEM × F × 56/64 | `--memory-abort-gb G` |
| `memory_check_gb` | `"auto"`: the shared lane per check, the larger of min(MEM × 0.4, `memory_soft_gb` × 0.6) and min(`memory_soft_gb`, MEM × 0.6 less what the server holds idle) (measured) | `--memory-check-gb G` |
| `memory_solo_gb` | `"auto"`: the solo lane, the abort limit less what the server holds idle (measured) | `--memory-solo-gb G` |

MEM is `MemTotal` rounded up to whole 4 GiB; F is `--share` (default 1). On the 16 vCPU / 64 GB gate box
this gives concurrency 16, thread_budget 16, 30 / 40 / 48 / 56 GB, a shared lane of about 36 GB per check
and the solo lane "auto" (about 54 GB; `status` shows both under `memory.lanes`). Above the soft limit
nothing new starts; growth that would reach the abort limit soon, or growth above the hard limit,
stops the fastest-growing, youngest checks, which run again in the heavy lane, as many at a time as
their measured peaks fit, their clients just waiting. At the abort limit the server leaves at once (its
supervisor starts a new one), and the next one takes the checks that were in flight in again 1, then
2, then 4 at a time. An idle server above the idle limit restarts to give memory back.

Per check, only the memory its own threads touched counts. A check over the shared lane's limit is
stopped and runs again alone in the solo lane (the log says `requeued: solo lane` with its figure);
nothing starts beside it, and its client waits on. A check in flight at two memory exits runs there
too. Alone in the solo lane, over its limit or at a memory exit, it is the culprit: its client gets
137 `killed: memory, NN GB, culprit`, a bug bundle is filed with its bytes, and for
`quarantine_hours` (24), by servers of the same release, a request with the same bytes gets the same
answer at once. A file that timed out, or whose check did not stop when cancelled, is never quarantined:
it is checked again next time (after a timeout, in the heavy lane).

The other memory keys are not sized; their template values hold on any machine:

| Key | Template | What it does |
|---|---|---|
| `memory_victim_answer` | `"retry"` | a check over the shared lane's limit, or stopped for the process's sake, runs again (solo or heavy lane), its client waiting; `"killed"` answers it 137 at once |
| `memory_drain_s` | 20 | the escalation: growth toward the abort limit or above the hard limit stops the fastest-growing checks; 0: the soft limit only holds admission and the hard limit cancels one check per `shed_cooldown_ms` |
| `memory_soft_drain` | false (absent) | true brings back the drain at the soft limit of earlier releases, for comparison |
| `cancel_grace_no_memory_s` | 30 (default) | a check cancelled without memory urgency (a timeout, its client left, `cancel ID`, under the soft limit) gets this long to see its cancel before it is stopped by force (`cancel_grace_s`, 10, for the rest); a forced stop keeps the check's memory until a restart. A given-up check whose client had left files no bundle (`memory.client_left_given_up` in `status`) |
| `memory_kill_wait_s` | 0.25 | a check cancelled for memory whose own figure still rises this long after the cancel is stopped by force at once, without `cancel_grace_s` |
| `memory_idle_exit_s` | 1 | above the soft limit, or the idle limit after a check, with nothing running: the server leaves after this long |
| `memory_release_wait_s` | 2 | above the soft limit the engine is asked to give memory back; growth still after this long stops checks |

In `status`, `memory.lanes` shows the lanes (`shared_limit_bytes`, `solo_limit_bytes`, `idle_base_bytes`,
`heavy`, `solo` queued in each, `solo_running`, `solo_wait_reason` and `solo_wait_s` for a solo check
that waits for memory, `stage` for checks in flight at a memory exit before); `memory.touched_scale`
the factor that scales what a check's threads touched to its share of the footprint;
`memory.given_up_checks` the checks whose threads were given up on; each running check its `lane`,
`need_bytes` and `touched_bytes`.

`health.stop_refused` lists the given-up checks whose threads still run and have refused at least 20
of the engine's stop signals over at least 5 s: `refusals`, `by_reason` (from
`engine.own.stop_refusals_by_reason`, which counts for the whole process; `shared_with` above 0 means
other given-up checks had threads at the same time and the counts are theirs too) and `threads`, each
thread's tid, state and the function it was in. Each such check also gets one log line
(`its stop was refused`), again every 5 minutes while it goes on.

When the server shares the machine with other load (the swarm's agents, a stock Lean, another
release), give it its part: `--share 0.5` halves both the CPUs and the memory, or name the numbers
(`--concurrency 8 --thread-budget 8 --memory-soft-gb 20 ...`; explicit flags win over `--share`). Keep
the idle limit above what the server holds with the library loaded (`engine.own.memory_bytes` in `status` after
a first check that imports it), or
every pause ends in a restart. `--force` writes `leanfast.json` again with new values; restart the
server to use them. The state directory (default
`~/lefttosolve/leanfast/@VERSION@`) holds the socket, the spool, the result store and
`log/leanfastd.log`. The store's janitor removes temporary files a write left behind: the engine's
(`NAME.tmp<tag>`) an hour old, Lean's own (`NAME.tmp.<pid>`) a minute old once that process is no
live server (`janitor.tmp_removed` in `status`). Bug bundles go to `--bug-dir` (default `~/lefttosolve/coord/leanfast/bugs`).

The result store (`STATE/store`: the cache of answers in `objects/` and the engine's per-command files
in `commands/`) keeps to one budget: at most `store_cap_gb` (100) together, and never less than
`store_floor_gb` (5) free on its volume, so it shrinks when something else fills the disk. Over budget,
the least recently used go first, down to 90% of it. What was not used for `store_max_age_days` (7) is
deleted. A use of a cached answer is the server's own record, kept on disk to within ten minutes; a
use of an engine file is its access time, which a `relatime` volume (Linux's default) keeps to within a
day and a `noatime` volume does not keep, so there the engine's files go 7 days after they were
written. Files younger than five minutes are never touched. Gigabytes here are GiB. When a write
fails (a full disk), the check is answered all the same and the answer is not cached; the log says
`cache write failed`, at most once a minute with the count of failures since the last such line, and `cache write works again` when it does.

`selftest.sh` needs neither `install.sh` nor a running server. It starts a server of its own on a
temporary socket and store and checks three small files (one fine, one with errors, one with `sorry`)
against the answers recorded at build time, and `-j1`. It also checks that an unsupported command line
exits 64, then stops the server. It prints `selftest PASS` (exit 0), or the steps that failed. It does not
run stock Lean; `selftest.sh --stock` compares with stock Lean on this machine too.

## Run

    nohup bin/leanfastd-run >/dev/null 2>&1 &     # start, and start again after a crash
    bin/leanfastd status                          # JSON: health first, then checks, cache, memory
    bin/leanfastd shutdown                        # stop (the supervisor ends too)
    bin/leanfastd bugs                            # the bug bundles filed so far
    bin/lean FILE                                 # in the directory stock would run in

A new server answers correctly at once. It reaches full speed for library-search checks (`exact?`,
`apply?`, `rw?`) about a minute or two after its start, once it has built the search index of every
header state it holds, in the background. `status` shows that progress under `indexes`:
`{"queued": Q, "building": B, "ready": true|false}`. `ready` is true when nothing is queued or being
built. Measure, or route a gate to the server, only when it is ready; checks before that are slower,
never wrong. A header the server meets for the first time queues one more set, so `ready` can go back
to false for a moment. The figures are sampled every 0.2 s while checks run and every 2 s when the
server is idle, so `ready` can lag by that long: right after a check with a new header it can still say
true. Take `ready` as settled when it reads true twice, more than 2 s apart, with no check in between.

`status` starts with `health`, one place for an operator:

| Field | Meaning |
|---|---|
| `release` | version and commit of this binary |
| `uptime_s` | seconds since this server started |
| `indexes` | `{queued, building, ready}`: the background index sets (below) |
| `runtime_tasks` | the Lean runtime's task counters, else null: a static build with the P0b runtime, and the server started with `LEANFAST_TASK_STATS=1`. Null with the Rust task manager runtimes (`rc-p7-once-nat-kc5-reclaim5`, the default of this release, `refs-free-tasks-p7-once`, `refs-free-tasks-p6` and `leanrt-rusttasks`), whose counters this release does not read |
| `stalls` | `{count, watching, last_dir}`: checks found stalled, and the last stack dump (`STORE/stalls/TIME-checkID/`) |
| `crashes` | `{quarantined, answered, suspects}`: files taken to have crashed a server before this one, crash answers given, suspects that still run alone |
| `restarts` | why the servers before this one left: `count` by cause (`idle_memory`, `memory`, `watchdog`, `stall`, ...) and the `last` cause and reason |
| `bug_dir` | where bug bundles go |

A stall and a crash each file a bug bundle: a stall's bundle holds a copy of its stack dump under
`attached/`; a crash's, filed by the next server when it reads the crash journal, holds the file's
bytes and `crash-journal.txt`, the journal's account of the crash.

`bin/leanfastd` uses this machine's `leanfast.json` unless `--config` or `LEANFAST_CONFIG` names
another one. Put `bin/` first on `PATH`, or call `bin/lean` by its full path (a link to it works too),
to use it in place of stock `lean`.

What is served: `lean FILE`, with `-j N`, `-jN`, `--threads N`, `--threads=N`, `-M N`, `-MN`,
`--memory N` or `--memory=N` anywhere. A value that is not a number is answered as stock answers it
(`error: expected numeric argument for option '-M'`, exit 1); an option without its value at the end
of the line exits 64. The thread count does not change the answer; the server uses its own pool. The
memory options are accepted and ignored: the server's own memory limits apply (docs/differences.md in
the source). Everything else exits 64, among it `-o`. A file that cannot be read (missing, a directory,
no permission) is answered as stock answers it: its message on stderr, exit 1, no bug bundle. SIGTERM, SIGINT, SIGHUP and SIGQUIT end the client at
once, with status 128+signal as stock's; the server then cancels the check.

## Known differences from stock `lean`

`docs/differences.md` in the source lists every case in which the answer is not stock's by design, with
the test that shows it. Two concern what a file can observe about the server being one long-lived
process: `IO.Process.exit` caught by the file, and heartbeat counts that a file prints (lower than
stock's by up to about 1.5 % once the server has checked something else; a `maxHeartbeats` limit moves by
as much, in the accepting direction).

Only with native library code, `LEANFAST_NATIVE_LIBS` in the server's environment (off by default, not
part of this release's configuration; docs/native-libs.md): a command that reports a timeout or
another limit of the runtime, comes within half of its heartbeat limit or reads the heartbeat count is
run again by the interpreter, and these cases still
answer where stock does not:

- **Stack depth.** Library tactic code that recurses deep enough for stock to report "deep recursion"
  (the interpreter checks the stack on every call and uses more of it) can pass.
- **`extern` library declarations.** Stock aborts when library code calls an `@[extern]` declaration of
  a library while a file is elaborated; here the call reaches the C function and the check is answered.
  A direct call from the checked file fails as in stock.
- **Heartbeat limits.** A command whose library code allocates less than half natively of what the
  interpreter allocates (loops over unboxed integers), and that the interpreter would take past its
  limit, passes.

Read these before turning the switch on for a swarm.

## Exit codes of bin/lean

| Code | Meaning |
|---|---|
| 0, 1 | the verdict: what stock Lean would have printed and returned |
| 64 | another command line: not served |
| 70 | internal error: this file could not be checked (`leanfast: internal error: ...`) |
| 75 | no verdict: no server answered within `client_wait_s` (600 s) |
| 124 | killed: timeout |
| 130 | killed: cancelled (`leanfastd cancel`, `leanfastd shed`) |
| 137 | killed: memory, machine capacity, or a file in quarantine; the culprit of the memory limits: `killed: memory, NN GB, culprit` (with a bug bundle) |
| 134 | crash: this file crashed the server; the client ends by SIGABRT |

Every code but 0 and 1 comes with a line on stderr that starts with `leanfast:`. For 70, 75, 124 and
137 (and a cancel answered from the quarantine), a second line says where the bug bundle is:
`leanfast: bug filed: ID (DIR)`. A bundle's ID is the UTC second, its milliseconds,
the filing process's count and a hash of the bytes: `20261129T075201Z-123-0001-0123456789ab`.

## Bug bundles

Every answer without a verdict but a cancel someone asked for (130) and a machine-capacity stop, and
every failover, leaves a directory in `bug_dir`: 70, 75, 124, 137, a check whose thread did not stop
and was given up, and each check that was running when the watchdog ended the server before (filed
by the next server at its start, exit 75). It holds the file, `bug.json` (argv, cwd, `LEAN_PATH`,
toolchain and Mathlib ids, release and commit, answer and reason, ids, and `kind`) and, from the
server, `server.log` (the lines about the check, then the last 200). `kind` tells a file that ran away
from a defect of ours: `timeout`, `memory-culprit` (its own threads went over its limit, or it ran
alone and the server died of memory), `memory-victim` (stopped for memory without evidence against
it), `given-up` (its thread did not stop; the exit code is what its client got), `watchdog`, `crash`,
`stall`, `internal-error`, `quarantine`, `no-answer` (the client's). A file gets one bundle per server
life: a later reason for the same bytes is a `seen-*` file in it (exit code, reason), and an answer
from the quarantine names the bundle and writes nothing. At most `bug_max_per_hour` (20) bundles are
filed an hour, and `bug_max_mb` (200) in all.

## Switching a swarm to this release

`release.json`, written beside the release directory, says what the swarm needs: `path` (the release
directory), `entry` (`bin/lean`, the drop-in; `sha256` is that of the file it links to), `version` and
`git_commit`, `link_mode` and `runtime` (for a static build, the Lean runtime linked in: its name, such
as `rc-p7-once-nat-kc5-reclaim5`, its sha256, build line and features), `leancpp` (the runtime's own `libleancpp.a`, which carries the marker `lean_lf_reclaim_safe_v1` that tag reclaim needs: `leanfastd status` shows reclaim enabled), `features` (native library code and the
kernel cache, both off), and the commands below. `manifest.json` in the release has the same and every
file's sha256. The runtime keeps closed terms' once-locks out of forced stops and parks
(`once-defer`); `LEANRT_ONCE=stock` in the server's environment uses object.cpp's own functions inside
the same bracket instead (for comparison; the default is `rust`).

1. Check the release: `cd PATH && sha256sum --quiet -c SHA256SUMS`.
2. Install it beside the release the swarm uses now, failing over to that one's server:
   `PATH/install.sh --failover OLD_STATE/run/leanfastd.sock` (with `--share F` if the machine has other
   load; the bug directory stays the shared `~/lefttosolve/coord/leanfast/bugs` unless `--bug-dir` says
   otherwise).
3. `PATH/selftest.sh` prints `selftest PASS`.
4. Start it: `nohup PATH/bin/leanfastd-run >/dev/null 2>&1 &`. Wait until `PATH/bin/leanfastd status`
   answers with `health.indexes.ready` true, twice, more than 2 s apart.
5. Point the swarm's `lean` at `PATH/bin/lean` (put `PATH/bin` first on its `PATH`, or link to it). Leave
   the old release's server running: it is the failover, and the way back.
6. Bundles: `PATH/bin/leanfastd bugs` lists what was filed, with each bundle's `kind`. `timeout`,
   `memory-culprit` and `given-up` are files that ran away (as they do with stock); `crash`, `stall`,
   `internal-error`, `watchdog`, `memory-victim`, `quarantine` and `no-answer` are ours to look at.
7. Back: point `lean` at the old release's `bin/lean` again, then `PATH/bin/leanfastd shutdown`.

## The previous release beside this one (failover)

Release N can hand a request to release N-1 while N has a bug: on an internal error (70), or when N
gives no answer within `failover_wait_s` (20 s). Stopped checks (124, 130, 137) and verdicts are answers
and are not sent on. The other server's answer is the answer. The client says so on stderr
(`leanfast: answered by SOCKET after ...; bug filed: ID`) and files a bug against N.

A file that crashed or stalled N (a crash answer, where the client ends by SIGABRT, 134; a stall
answer, 70 `internal error: the check stalled`; or a request that N kept dying with) goes to the first
failover server once, as a suspect: the client sets `LEANFAST_SUSPECT=1` in the request, and that
server runs it alone and isolated, so that if it crashes that server too, nothing else is lost and the
file is quarantined there as well. It never goes further, and never to stock. Its verdict is the
answer (`leanfast: answered by SOCKET as a suspect after ...; bug filed: ID`); without one, N's answer
stands (`leanfast: handed over to SOCKET as a suspect: ...`). A server from before RC2 does not know
the variable and runs the file as any other, beside other checks.

    N-1/install.sh                                         # its own state directory, socket and store
    nohup N-1/bin/leanfastd-run >/dev/null 2>&1 &
    N/install.sh --failover ~/lefttosolve/leanfast/N-1/run/leanfastd.sock
    nohup N/bin/leanfastd-run >/dev/null 2>&1 &

Both servers run their own supervisor and use their own memory. Their memory limits together must fit
the machine, so lower both from the 64 GB sizing. N-1 stays cold until a request reaches it: its first
check loads the library (Mathlib: seconds to a minute), and later ones are as fast as N's.

## Profiling

Start the server with `LEANFAST_PROF=1000,262144` in its environment. Then
`bin/leanfastd profile --out DIR` writes the samples taken since the last dump, and
`python3 tools/lfprof.py DIR` reports them.

`manifest.json` lists every file with its size and SHA-256 (`SHA256SUMS` too), the commit it was built
from, and what it needs.
