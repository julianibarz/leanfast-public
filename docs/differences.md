# Known differences from stock `lean`

Cases where the server's answer (stdout bytes, exit code) is not stock's by design, with what a file has to
do to see them. Each entry names the test that shows it.

## `IO.Process.exit` caught by the file

The server runs many checks in one process, so `IO.Process.exit` and `IO.Process.forceExit` in a checked
file do not end the process: `exit` and `_Exit`, called from `lean_io_exit` / `lean_io_force_exit`, throw an
IO error instead (lean/shim.c, embed/shim/lf_shim.c), and the engine turns that error into the check's
answer: the output `lean` would have printed before exiting, and the exit code asked for
(tests/scen/process_exit.txt, tests/test_process_exit.py).

A file that catches that error itself goes on where stock has exited:

```lean
#eval IO.println "a"
#eval (try IO.Process.exit 4 catch _ => IO.println "caught" : IO Unit)
#eval IO.println "b"
```

stock prints `a` and exits with 4; the server prints `a`, `caught`, `b` and answers 0. The same holds for
any code that catches every IO error around the exit (`try ... catch`, `EIO.toBaseIO`, `IO.toEIO`, a
`finally` that runs more IO).

Without a catch the answer is stock's, with two limits:
- Timing: `lean` reports a command's messages a little after the command has run, so stock prints the
  messages of the command just before the exit or not, from run to run (measured: 4 of 6 runs printed
  them). The server always reports them.
- Platforms: the interception is built for Linux x86-64 only (it relies on how `lean_io_exit` calls
  `exit` there). Elsewhere, macOS included, an exit in a checked file still ends the server.

## `-M N` / `--memory=N` are accepted and ignored

`lean -M N FILE`, `-MN`, `--memory N` and `--memory=N` are served, but N is not passed to the server: the
server has no per-request memory cap, only its own limits for every check (`memory_check_gb`, the soft
and hard limits). A file that stock would stop at N MB runs on under leanfast until it ends, or until the
server's limits stop it (137). The options are not part of the request, so a file's cached answer does not depend on them
(rust/leanfast/tests/e2e.rs `thread_count_and_memory_options_are_accepted_anywhere_and_change_nothing`,
tests/test_dropin.py).

## Stack overflow

Stock ends with SIGABRT, for a native overflow ("Stack overflow detected. Aborting.") and for the
interpreter's uncaught "deep recursion" alike. The server answers that check the same way (the client
ends by SIGABRT, 134 in a shell) when it happened on the check's own thread after the header
(tests/test_overflow.py). Differences:
- stdout: stock's unwritten buffer is lost, so it prints only whole 4096-byte blocks of the messages it
  had reported; the server prints nothing. They differ for a file whose messages before the overflow
  exceed 4096 bytes.
- stderr: for the interpreter's "deep recursion" stock prints libc++abi's "terminating due to uncaught
  exception of type lean::throwable: deep recursion was detected at 'interpreter' ..." and the interpreter's
  stack trace, one line per frame (13 MB for `def f : Nat → Nat | 0 => 0 | n+1 => f n + 1` with
  `#eval f 100000000`); the client prints nothing there. The exit (SIGABRT) is the same, and the server
  goes on. Its log names the check and where it aborted ("check N (FILE) ended by abort on its thread
  (at ...)"; the line "Rust cannot catch foreign exceptions" before it is the server catching the
  exception at the check's boundary, not a crash).
- An overflow in a task of Lean's pool (a theorem's proof, `Task.spawn`), in an isolated check (its
  commands run in pool tasks) or during the import ends the server. The next server finds the check in
  its journal; when it crashes again running alone, its bytes are quarantined and answered "killed:
  crashed the server", also by SIGABRT, so a client sees stock's ending, one or two server crashes late.

## Reserved file names

Two file names are the server's own, by the file's name alone in any directory:
- `_leanfast_warm.lean`: the warm-up after a start checks the headers that recent checks needed as
  files of this name (rust/leanfastd/src/warm.rs); the engine waits for that header's index set
  before it answers.
- `_leanfast_indexes.lean`: a check of a file of this name answers only when no index set is queued or
  being built (lean/Leanfast/Engine.lean, `Image.awaitAllIndexes`; tests/test_prime_all.py). It is
  checked as any other file after that wait. Its answer is stored like any other: the same bytes
  asked again, also of a later server with the same store, are answered from the store at once,
  without the wait (measured: 7.7 s the first time, 4 ms the second). It is a wait for tests on a
  fresh store, not a readiness probe.

A user file of either name is checked correctly, but its answer can wait for the server's background
index work. The client gives these names no meaning: it sends them as any file. To see whether a
server is warm, read `indexes.ready` in `leanfastd status`.

## A check that stalls the server

A running check whose threads all wait in a futex (on another thread: a lock, a promise, a task) while
the whole process uses no processor time to speak of (under 50 ms per second: nothing the check could
wait for is working, neither Lean's pool nor index priming, writers or another header's import) for
`stall_s` seconds (default 30; no header pass in progress, none of its threads sleeping or waiting for
I/O or a child) is a stall of the server, not of
the file: stock may well answer it. The server writes every thread's stack to `STORE/stalls/TIME-checkID/`
(`linux/lfprof.py DIR` prints them), answers "internal error" (exit 70, never stock), answers the same
bytes that way at once for `quarantine_hours` on servers of the same release, and drains and leaves for a
fresh process as for memory (tests/test_stall.py). A file that waits for longer than `stall_s` on a
promise it never resolves itself hangs stock too, which a timeout would end; here it ends sooner, with 70.

## Positions held by replayed declarations

A command whose stored result and state are replayed brings the environment of the check that elaborated
it, so what that environment holds about positions is from the line the command had then. A blank line or a
comment added above it, or (with `LEANFAST_NEUTRAL_REPLAY=1`) a `#check` or `#print` added or removed above
it, moves the command without elaborating it again. Messages are stored relative to their command and are
not affected. Two things in the environment are absolute:
- the declaration ranges (`declRangeExt`, `findDeclarationRanges?`). Lean's own commands do not print them.
  A file whose text names `DeclarationRange` or `declRangeExt` keeps every declaration at its line (the line
  is part of the chain), so code of the file that reads them sees stock's. A command of a library that
  reads and prints them in a file that does not name them would see the old line.
- `panic!` (and `assert!`, `unreachable!`, which expand to it) puts its line into the term. A command that
  uses one is kept at its line. A macro that expands to `panic!` is not seen; a declaration made with one
  keeps the line it was first elaborated at in what `#print` and the panic message show.

`tests/scen-neutral/neutral_ranges.txt` checks a deprecated declaration, `#print` of a private theorem, an
`open … in` proof, `#print` of a `panic!`, and `findDeclarationRanges?` after such moves.

## Replay under other counters (`LEANFAST_NEUTRAL_REPLAY=1`, off by default)

Lean's counters of fresh names (`ngen`, `auxDeclNGen`) move with every command, including those that leave
the environment alone. With the switch a command whose result is not found under the counters before it
is looked up without their two indices and replayed with the counters shifted by what it consumed then.
Refused (and elaborated): results whose messages show a counter (`?m.`, `?u.`, `_uniq`, `_hyg`); results
that added a constant named by the file's own generator of auxiliary names; results with a message above
the command once the command has moved; commands that run code of the file (`#eval`, `run_cmd`, commands
it or a library defines; only declarations and Lean's printing and scope commands qualify, `neutralKind`).
The stats count each case (`neutralReplays`, `neutralRefused*`, `neutralMisses`); the scenarios are in
`tests/scen-neutral` (run with the switch on).

## Heartbeat counts that a file prints

A file that prints how many heartbeats something used (`count_heartbeats`, `IO.getNumHeartbeats`) gets a
number that is not stock's when the server has checked something before: it is lower, never higher, by
well under 2 % in what was measured (`omega` 28,888 for stock's 28,983; `#eval` 18,778 for 18,850; a
library tactic 65,934 for 66,944). A `maxHeartbeats` limit is reached that much later, so a command that
stock stops within that distance of its limit passes here.

Part of what a command allocates is paid once per process, and stock pays it in every file because every
file is a new process. Stock shows it inside one file: the same `omega` goal three times uses 28,983,
28,877 and 28,861 heartbeats, so the number depends on what ran before in the file, and for commands that
derive constants on demand it differs from run to run. Two things are paid once:

- The interpreter's symbol cache (`g_native_symbol_cache` in `ir_interpreter.cpp`): the first lookup of
  a declaration name in a process builds its symbol name, about 10 heartbeats per name; later lookups,
  by any interpreter of the process, find the entry. This is the larger part for interpreted code, that
  is for the tactics of every library outside the toolchain.
- The closed terms of compiled code (`lean_obj_once`): allocated when first used and kept for the
  process.

Both are process-wide: they do not depend on the header state, nor on what was replayed. Nothing is done
about it. `tests/hb_warm.py` prints the measurements.

## Native library code (`LEANFAST_NATIVE_LIBS`, off by default)

With the switch the tactic code of imported libraries runs as machine code (docs/native-libs.md). What
could answer differently is run by the interpreter in the same process: a command that reports a
timeout or another limit of the runtime, that came near its heartbeat limit, or that read the heartbeat
count is elaborated again interpreted. These
differences from stock remain:

- **Heartbeat limits.** Native code allocates less than the interpreter. A command that natively stays
  under `LEANFAST_NATIVE_MARGIN` percent (default 50) of its limit is not run again; if the interpreter
  would have exceeded the limit, stock reports a timeout and the server does not. That needs a ratio of
  native to interpreted heartbeats below the margin: measured 0.92 to 0.999 for tactic-like code, 0.49
  for a `MetaM` loop, 0.001 to 0.012 for loops over unboxed integers. Also: searches of the toolchain
  that budget by the heartbeats left are run interpreted only when the command's text names them
  (`LEANFAST_NATIVE_WORDS`), and library code that gives part of its work a heartbeat budget of its own
  and catches the timeout is not seen at all.
- **Stack depth.** The interpreter checks the stack on every call and uses more of it. A command whose
  library code recurses deep enough for stock to report "deep recursion" (or abort) can pass here. The
  reverse cannot happen.
- **`extern` library declarations.** Stock has no machine code for an `@[extern]` declaration of a
  library and aborts when one is called while a file is elaborated. A direct call from interpreted code
  fails here too; a call from library code that runs natively reaches the C function and answers
  (`native/tests/files/t_extern.lean`). The library's `report.txt` lists these declarations.
- **Closures kept by a command.** A function that natively running code stores in a state (an
  environment extension entry, a simproc) stays machine code when a later command is elaborated again
  interpreted.
- `set_option profiler true` has no "interpretation of …" lines for library code. A library constant
  whose evaluation panics prints the panic when its module is first imported, used or not.

