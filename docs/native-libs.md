# Native code for imported library modules

Switch: `LEANFAST_NATIVE_LIBS=DIR[:DIR]` in the server's environment. Unset (the default) nothing
below is active. Linux x86-64 only; needs a server built with `LF_STATIC_LEAN=1` and two patched
archives (section 2). Everything here was run in the container on the stand-in libraries
`native/testlib` (two packages) and `native/testdup`; with Mathlib only the library build has been
run, on a VM (section 2); nothing was run on macOS.

The earlier approach, a per-declaration IR-to-C generator, is recorded in
[native-report.md](native-report.md) (its code is gone); sections 1 and 2 there describe how the
interpreter of 4.33.1 finds native code and are the background for this note.

## 1. What it does

Stock `lean` interprets the tactic code of every library that is not part of the toolchain. Lake
keeps the C of every module next to its `.olean` (`.lake/build/ir/**/*.c`). `linux/build-native-lib.py`
compiles that C into one shared library; the server loads it once, before the first import, and the IR
interpreter then calls a library declaration's machine code where it would have interpreted its IR.

The kernel is not involved: every declaration is checked as before.

Where machine code could give another answer than the interpreter, the server runs the interpreter
instead, in the same process (never stock Lean):

| what | how it runs |
|---|---|
| imports, `[init]` declarations, attribute and extension tables | interpreted ("interpret only") |
| a command with a message that can depend on the mode (section 4, "Messages"): a heartbeat timeout, deep recursion or stack overflow, the memory threshold, an `extern` declaration without machine code | elaborated again, interpreted |
| a command of which one thread (the elaborating thread, or one of its tasks) used more than `LEANFAST_NATIVE_MARGIN` percent (default 50) of the command's heartbeat limit | elaborated again, interpreted |
| a command during which anything read the heartbeat count, or whose text names a heartbeat reader (`LEANFAST_NATIVE_WORDS`) | elaborated again, interpreted |
| a file with more than 32 such commands | the whole check interpreted |
| a check whose imported module files are not the ones the library was built from | the whole check interpreted |
| a check that imports a module that is not in the library and declares a name that a library module of its package declares too (`shadowed` in the manifest) | the whole check interpreted |
| isolated checks | interpreted |
| a declaration that only has the name of a library declaration | interpreted, always |
| a direct call of an `extern` library declaration | fails, as in stock |

An ordinary error (a type mismatch, a tactic that fails) is not run again: with heartbeats below the
margin it is the same message in both modes.

"Elaborated again" uses the engine's ordinary pass loop: nothing of the command or of the commands
after it is stored or reported; the next pass replays the commands before it from the store, waits
for their tasks, marks the check interpret only, elaborates the command, waits for its tasks, and
unmarks.

## 2. Build and run

Three things are needed: two patched archives, a server linked with them, and the library.

### On a VM or the box (prebuilt archives, no Lean source)

Branch `box-nt` is this branch plus `bin/leancpp-native/libleancpp.a` (the toolchain's
`libleancpp.a` with the patched `ir_interpreter.cpp.o`). The runtime archive is
`bin/leanrt-p6/libleanrt.a` (series patches 1 to 6; the interpreter patch needs only the first, the
check tag).

    T=~/.elan/toolchains/leanprover--lean4---v4.33.1
    git fetch origin box-nt && git checkout box-nt
    sha256sum -c bin/leanrt-p6/SHA256SUMS && (cd bin/leancpp-native && sha256sum -c SHA256SUMS)

    # the server with both archives
    LEAN_SYSROOT=$T LF_STATIC_LEAN=1 LF_LEANRT_ARCHIVE=$PWD/bin/leanrt-p6/libleanrt.a \
      LF_LEANCPP_ARCHIVE=$PWD/bin/leancpp-native/libleancpp.a LF_JOBS=16 bash linux/build-server.sh

    # the library, from the workspace whose .lake holds the build of Mathlib and its dependencies
    # (formal-conjectures); the project's own modules change, so they stay out (adjust the pattern
    # to their names: a module file that changes after the build makes the server refuse the library)
    python3 linux/build-native-lib.py --toolchain $T --jobs 16 --cflags=-march=native \
      --exclude 'FormalConjectures*' --out ~/lefttosolve/leanfast/native ~/formal-conjectures
    cat ~/lefttosolve/leanfast/native/report.txt          # what was left out, and why
    # exit code 3 and "REQUIRED MODULE LEFT OUT": a tactic front end is not in the library; no
    # manifest is written, and the line says through which module and for which symbol

    # a gate run: the same server start as always, with the switch and the log in its environment
    LEANFAST_NATIVE_LIBS=~/lefttosolve/leanfast/native \
    LEANFAST_NATIVE_LOG=~/lefttosolve/leanfast/log/native.jsonl \
      nohup bash mac/leanfastd-run.sh linux/leanfast.linux.json >/dev/null 2>&1 &
    leanfastd status --config linux/leanfast.linux.json   # engine.own.native: modules, init_ms, not_loaded

The server's log has one line at start: `leanfast native: N modules run native code from …`, or why
the library was not loaded. The header images of a run without the switch are not used (3.4): the
first check of every header imports again. Compare the gate's non-import time with the same gate
without the two variables; the hand-made library under stock `lean --load-dynlib` gave 1.23x to
1.36x on the nlinarith-heavy checks. Per check, the statistics say how many modules ran natively and
which commands ran twice (`nativeAgain`); `native.jsonl` has every command's heartbeats.

The server and the library must come from the same commit: the manifest is version 3 since the
`shadowed` list, and a server from before refuses it.

What the script found in that workspace on a VM (Mathlib 0df444a360 and its pinned dependencies; the
first run, with the script of c6e6232): 8,699 modules have C; compiling took 3,577 CPU seconds, 281 s
of wall time with 16 jobs; the library is 183 MB; `report.txt` lists no `extern` declaration. Left
out as intended: the 286 modules of the project (`--exclude`), `Cache.Main` (a `main` function),
`Cache.IO` and `Cache.Requests` with four modules that use them (Lake), and
`Mathlib.Tactic.Linter.TextBased` with two modules that use it (`Lake.toUpperCamelCase`).

That run also lost most tactics, to a rule that is gone. `Cache.Lean` and `Mathlib.Lean.Expr.Basic`
both declare `Lean.Name.fromComponents`, in the same package, so both define
`lp_mathlib_Lean_Name_fromComponents`. The script then left out every module that shares a symbol
with another, and with `Mathlib.Lean.Expr.Basic` went everything that calls into it:
`Mathlib.Tactic.Core`, the front end of `linarith`, `abel`, `bound`, `gcongr`, `fin_cases`,
`interval_cases`, `tauto`, `split_ifs`, `fun_prop` and more; 8,646 modules were taken, and of the
tactics only leaves. Now (not yet run on the VM):

* `Cache` and `Cache.*` are left out by default. They are the modules of Mathlib's cache executable,
  which repeat declarations of Mathlib modules, and no check imports them.
* Of the modules that define the same symbol one stays: the one that more modules depend on (the
  modules that would have to go with it, through symbol references). The other is left out with the
  modules that use it. A module that refers to such a symbol means the definer it imports, so the
  users of the module left out are not bound to the other module's code.
* Every such symbol is printed with both modules, `duplicate: SYMBOL: defined by A (stays) and by B
  (left out)`, in `report.txt` and on stderr.
* The script stops with exit code 3, removes the manifest and prints `REQUIRED MODULE LEFT OUT: …`
  with the chain of modules and the reason at its end when one of `Mathlib.Tactic.Core`,
  `Mathlib.Tactic.Linarith.Frontend`, `Mathlib.Tactic.Ring.Basic`, `Mathlib.Tactic.NormNum.Core`,
  `Mathlib.Tactic.Positivity.Core`, `Aesop.Main` is among the selected modules and not in the
  library (`--require MODULE` adds to the list, `--no-require` builds anyway).

**The script decides from the compiled objects, and `report.txt` is the answer.** A module that is
left out is interpreted, as in stock; what matters is whether native code refers to its symbols, not
who imports it (`Mathlib.Init` imports `ImportGraph.Tools`, which reaches
`ImportGraph.Util.CurrentModule`, which imports `Lake.Load.Manifest`: by import, 8,317 of Mathlib's
8,323 modules would go).

### Building the archives (where the Lean source is)

    T=~/.elan/toolchains/leanprover--lean4---v4.33.1      # the toolchain
    SRC=~/lean4                                           # a lean4 checkout containing 819816b
    LEAN_SYSROOT=$T LEAN4_SRC=$SRC bash embed/runtime/build-leanrt.sh  ~/lf/leanrt
    LEAN_SYSROOT=$T LEAN4_SRC=$SRC bash embed/runtime/build-leancpp.sh ~/lf/leancpp

then as above with `LF_LEANRT_ARCHIVE=~/lf/leanrt/libleanrt.a
LF_LEANCPP_ARCHIVE=~/lf/leancpp/libleancpp.a`.

`build-leancpp.sh` replaces one member of the toolchain's `libleancpp.a`, `ir_interpreter.cpp.o`.
Built unpatched with the same recipe (`LF_CPP_SERIES=/dev/null`) the object's `.text`, `.rodata`,
defined and undefined symbols equal the shipped member's.

`build-native-lib.py WORKSPACE [ROOT...]`:

* takes every module that has C under `WORKSPACE/.lake/build/ir` and
  `WORKSPACE/.lake/packages/*/.lake/build/ir` (`--package DIR` adds a package elsewhere); with `ROOT`
  modules, only their import closure;
* leaves out modules whose C has a `main` function (executables; `Aesop.Main` has none and stays),
  `--exclude GLOB`, and `Cache`, `Cache.*` (unless `--no-default-exclude`);
* after compiling, reads every object's symbol table and leaves out each module that refers to a
  Lean symbol that neither the server defines (the dynamic symbols of the toolchain's
  `libleanshared.so`: `Init`, `Std`, `Lean` and the runtime; Lake is not among them, and stock
  interprets Lake too) nor a module that stays, until nothing changes. A module that only imports a
  module left out stays: the initializer of the one left out becomes an empty function in the
  library;
* of the modules that define the same symbol (the same declaration name in two modules of one
  package, which are never imported together) keeps the one that more modules depend on and leaves
  out the others, each with the modules that use it;
* lists in the manifest, as `shadowed`, every module with C that is not in the library and defines
  a symbol the library has from another module (from its object, or for a module that is not
  compiled from the definitions in its C). In an environment with such a module the symbol's name
  is a declaration of that module, and the interpreter, which finds native code by name, would run
  the code of the library's module: `native/testdup` has three bodies for one name, and without the
  list a check that imports `D.Alt` prints `D.Main`'s numbers. The server runs every check that
  imports a shadowed module interpreted;
* stops when a module of the `--require` list is left out (above);
* checks each module's C and `.olean` against Lake's `.trace` (else `.hash`) and stops when a file is
  not the one Lake built; modules without either stop the build unless `--allow-unverified`;
* compiles with the toolchain's `leanc`: `-O3 -DNDEBUG -DLEAN_EXPORTING -fPIC` (`--cflags` adds, for
  example `-march=native`); objects are kept in `DIR/obj` and reused when C and flags are unchanged;
* links one `DIR/liblfnative.so` (`-Bsymbolic -z now`, no dependency on a Lean shared library and so
  no RUNPATH: the runtime and `Init`/`Std`/`Lean` come from the server executable, which exports
  them);
* writes `DIR/manifest.json` (toolchain commit; library size and hash; per module its files with size
  and hash; the shadowed modules) and `DIR/report.txt` (modules left out; duplicate symbols;
  shadowed modules; `extern` declarations found);
* `--estimate` stops after selection and verification.

The C is changed in one place: in every module initializer the calls of `[init]` declarations are
removed and every initializer the server does not define is renamed `lfk_initialize_…`. **The library is therefore for the server
only**, not for stock `lean --load-dynlib`.

At start the server reads each manifest and refuses the library as a whole (a line on stderr and
`not_loaded` in `status`) when the toolchain commit differs, when the library file or a module file
has another size (another hash, for a file newer than the manifest, or for every file with
`LEANFAST_NATIVE_VERIFY=hash`), when it does not load (every symbol is resolved at load: a missing
one fails here, not in a check), or when the executable lacks the patched interpreter or the runtime
with check tags.

Settings (environment of the server):

| variable | meaning |
|---|---|
| `LEANFAST_NATIVE_LIBS` | library directories; the switch |
| `LEANFAST_NATIVE_MARGIN` | percent of a command's heartbeat limit above which it is elaborated again (default 50) |
| `LEANFAST_NATIVE_WORDS` | space-separated words; a command whose text contains one is interpreted at once. Default: `exact? apply? rw? rw?? try? observe? hint says count_heartbeats #count_heartbeats useHeartbeats getNumHeartbeats getRemainingHeartbeats` |
| `LEANFAST_NATIVE_LOG=FILE` | one JSON line per elaborated command of a check that has library code: `file`, `line`, `mode` (`native`/`interp`), `hb`, `limit`, `rerun` (why it is elaborated again, or null). A command elaborated again has two lines: both counts |
| `LEANFAST_NATIVE_SHADOW=1` | measuring: every command is elaborated natively and again interpreted, one command at a time; the answers are the interpreter's |
| `LEANFAST_NATIVE_VERIFY=hash` | hash every module file at start |

A check's statistics carry `nativeMode` (`""`, `native`, `interp`), `nativeModules`, `nativeReruns`
(commands elaborated again), `nativeRerunMs` (the time of the passes that followed a pass which found
such commands: the second runs, the replay of the commands before them and the elaboration of the
commands after them), `nativeWhy`, `nativeHbMax`, and `nativeAgain`: for every command elaborated
again its line, the reason and the heartbeats of the native and of the interpreted run; the server's `status` has `engine.own.native`: `libs`, `modules`,
`modules_initialized`, `init_ms`, `fingerprint`, `not_loaded`.

## 3. Mechanism

### 3.1 The interpreter patch (`embed/runtime/lean-819816b-interp-native-lib.patch`)

Stock's lookup is per declaration name, cached process-wide: `dlsym` of the mangled name (boxed
variant first), and a hit is called instead of interpreting. Loading a library with `RTLD_GLOBAL` is
therefore enough for native code to be picked up; no patch is needed for that. The patch is what
makes it safe in one process that holds many environments and must be able to interpret:

* three weak hooks, defined in `lean/nativehook.c`: is this address inside a loaded library; is this
  thread or check "interpret only"; note that the heartbeat count is read;
* an interpreter instance (one per outermost entry into the interpreter) asks once, when it is made,
  whether it is interpret only. If so, a symbol inside a library is a miss for it;
* otherwise a symbol inside a library counts only when it is the symbol of this environment's
  declaration (`dlsym` of the symbol name computed in this environment, package prefix included,
  gives the same address). The process-wide cache is keyed by name alone, so without this a file that
  declares `TL.burnData` itself would run the library's `TL.burnData`
  (`native/tests/guard/g_subset.lean`);
* the boxed wrapper of an `extern` library declaration never counts: stock has no symbol for it and
  the call fails ("Could not find native implementation of external declaration"), so it fails here;
* `[init]` declarations: the value an interpreted initializer returns is stored where stock stores it
  and, for a library declaration, also in the library's variable (unboxed where the C type is a
  scalar), which is what native code reads.

Without the library loaded the patched interpreter makes the same decisions as the stock one.

### 3.2 Interpret only

A section is marked on the calling thread and, through the runtime's check tag (inherited by tasks,
`lean-819816b-task-check-tag.patch`), on every task started inside it, on whatever thread. Imports
run that way, so that the closures stored in attribute tables and extension states are the
interpreter's stubs, as in a process without the library: a header state does not depend on the
switch except through the image identity (3.4).

What is not covered: a closure made by natively running code and kept in a state (an environment
extension entry added by a command, a simproc registered by a command). A later command that is
elaborated again interpreted calls that closure natively. Not seen in the tests; it needs a command
that both stores library closures and is followed by a command near its limit.

### 3.3 Initialization

Lean runs a module's initializer when it finds `initialize_<pkg>_<Module>` in the process; the
library has none under that name, so nothing changes in what an import runs: `[init]` declarations
are interpreted, in the import turn, as before, and the engine's bookkeeping of them is unchanged.
What remains of each module initializer assigns the module's constants (closed terms are lazy in
4.33.1 and need nothing). `Leanfast.Native.ensureConstants` calls it once per process and module, in
import order, for the modules of the import set that has just been imported, inside the import turn
(the engine's one-at-a-time section for imports) and before any check uses the environment. So
initialization is per import closure, not at start, and cannot race: only the import turn writes,
and no check holds an environment that contains a module whose constants are not assigned.
`status` reports `modules_initialized` and `init_ms`; on the stand-in: 13 modules, 0 ms. **The time
for Mathlib's closure is to be measured on the box** (it is what a `lean_exe` that links Mathlib
spends at start, minus the `[init]` declarations).

A constant's initializer runs library code natively at that point, for every module of the import
set, used or not; stock evaluates a constant when interpreted code first uses it. A constant whose
evaluation panics prints to stderr here where stock stays silent unless it is used.

### 3.4 Header images

`Image.computeToolchainId` appends `native:<fingerprint>` (the mix of the loaded libraries' manifest
hashes) to the identity every image is stored under. An image written without the library, or with
another one, has another identity: it is not mapped, the header is imported, and the image is
written anew (`tests/test_native.py`, part 9). Nothing is patched in an image.

### 3.5 Shared state, locks

No lock is added. `lean/nativehook.c`: the library ranges are written once at start; the
interpret-only table and the per-check heartbeat cells are arrays of atomics, written when a check
starts or ends, when a command is elaborated again, and when a thread's check tag changes (a task
starts or ends: one atomic add to the cell of its own check, and only while a check with library
code runs). Each interpreter instance reads the table once. With the switch off the cost is one
atomic load per interpreter instance and per tag change.

`Leanfast.Native` keeps its state in `IO.Ref`s written at start and in the import turn.

## 4. Heartbeats

A heartbeat is a small allocation, counted per thread. The interpreter allocates where compiled code
does not, so native code uses fewer heartbeats for the same work and can pass a `maxHeartbeats`
limit that stock hits. Measured with `LEANFAST_NATIVE_SHADOW=1` (each command natively, then
interpreted, alone), `tests/test_native.py` part 6, heartbeats native / interpreted per file:

| file | what the library code does | native / interpreted |
|---|---|---|
| p_models | bit loops over `UInt64` | 30,525 / 38,566,099 = 0.001 |
| p_burn_data | `UInt64` hashing loop over arrays | 404,373 / 33,606,209 = 0.012 |
| p_burn_meta | `MetaM` loop building and reducing terms | 4,825,982 / 9,799,707 = 0.49 |
| p_macro | macro expansion, syntax | 8,802,798 / 9,578,389 = 0.92 |
| p_simproc | simprocs called by `simp` | 6,622,723 / 6,769,631 = 0.98 |
| p_tauto | case-splitting tactic | 2,400,795 / 2,402,277 = 0.999 |
| p_burn_expr (from its statistics) | building and hashing `Expr`s | 143,708,287 / 156,431,910 = 0.92 |

Native never used more in any of 124 commands. Extreme ratios come from code that computes on
unboxed scalars (`UInt64`, `USize`, `Float`, also `Int64` and the like): the interpreter calls every
such operation through its boxed wrapper and allocates a box per argument and result; a tight loop of
them allocates nothing natively. Code that spends its time in the toolchain's own compiled functions
(`MetaM`, `simp`, unification, `omega`) allocates the same there in both modes and differs only by
the glue. On the box, Mathlib's `nlinarith` file used 17 % fewer natively and a `decide` file the
same number (the lead's measurement, stock with the library loaded).

The policy does not try to make the counts equal. It uses three facts: native ≤ interpreted for the
same command; a command that reports a timeout is elaborated again interpreted, so a timeout
natively never stands; and a command that used less than the margin of its limit natively is taken
as it is. The last is where it can go wrong: a command that stays under 50 % natively and would
exceed 100 % interpreted, a ratio below 0.5, passes here and times out in stock. That needs library
code of the scalar-loop kind dominating a command that is also near its limit.

**The count a command is judged by** is what Lean compares with the limit: the heartbeats of one
thread. Lean counts from the point where the command's elaboration began on a thread, and a task that
carries the elaboration on (the proof of a theorem, which is elaborated in a task while the next
commands are read) starts with what its parent had used (`Core.wrapAsync` adds it to the task's
thread). So the figure is the largest of: what the elaborating thread used for the command, and what
any one task used from its start to its end. `lean/nativehook.c` records every task run of at least
65,536 heartbeats when it ends, which is before the task's result is visible, with the number of the
last command that had begun when the run began; a command takes the largest run recorded between its
start and the end of its own tasks that began after the command did. Its own tasks are all among
those. A task of another command that began and ended in that time is among them too, so the figure
can be too large and never too small; that costs a second run only when the other command's task is
over this command's margin and not over its own (another limit).

The first version summed the heartbeats of all threads of the check while the command ran. That is
not what a limit is compared with, in two ways, and both showed in the first gate run on a VM
(24 of 24 outputs identical in six runs, and 61 % slower with the switch on: 13 of 20 checks ran
commands twice). The sum charged a heavy proof's task to every command elaborated while it ran, and
it counted the heartbeats a task inherits from its parent once per task: in the stand-in three times
the real figure for a proof (431 M reported where the proof's task used 144 M). With it went the rule
that every command with an error runs twice.

**Messages that cause a second run.** A command with one of these texts in a message is elaborated
again interpreted, whatever its heartbeats; each can differ between the modes for the reason given:

| text | why it can differ |
|---|---|
| `(deterministic) timeout`, `maximum number of heartbeats` | the limit is on small allocations of a thread, and the interpreter allocates where machine code does not: natively the limit is reached later, in another place of the proof, or not at all. The text names the place (`whnf`, `isDefEq`, `«tactic execution»`), so even a timeout in both modes need not be the same message |
| `deep recursion` | `check_stack` compares the machine stack with the thread's limit; an interpreter frame is several times a native one, and the interpreter adds its own stack trace to the message. The same text comes from the kernel's depth counter, which is the same in both modes; the two cannot be told apart by the text |
| `tack overflow` (stack overflow) | the machine stack again, where it is not `check_stack` that finds it |
| `excessive memory consumption` | `check_memory` compares the process's memory with the threshold once in so many calls of `check_system`; the interpreter calls it for every function body it runs, machine code does not, and the interpreter allocates more |
| `native implementation` (of an external declaration) | the interpreter has no machine code for an `extern` declaration and fails; natively, library code that calls such a declaration before succeeds, so the failure reported can be a later one than stock's first |

Not in the list, because the count is the same in both modes (read in the sources of 819816b):

* `maximum recursion depth has been reached`. Raised in three places, all Lean code that compares a
  depth kept in a context value: `withIncRecDepth` (`Lean/Exception.lean`, `Core.Context.currRecDepth`
  against `maxRecDepth`), `MacroM`'s `withIncRecDepth` (`Init/Prelude.lean`, `Macro.Context`), and
  the compiler's inlining (`LCNF/Simp/SimpM.lean`). No C++ code has this text. The same Lean code
  increments the same field whether it runs compiled or interpreted. `native/tests/rerun/r_recdepth.lean`:
  a recursive macro of the library under `maxRecDepth 60`, stock's message, no second run.
* `(kernel) deterministic timeout`. The kernel counts its own steps (`check_heartbeat`, called from
  the type checker only: `type_checker.cpp` 330, 470, 1173); the interpreter's `check_system` does
  not advance that counter, and the kernel is machine code in both modes.
* Every other error (a type mismatch, a tactic that fails, an unknown identifier): the same Lean
  code on the same terms.

The limit is the smallest of: every number that follows the option name `maxHeartbeats` in the
command's text, and the option before and after the command, unless the whole command stands under
`set_option maxHeartbeats n in` (then `n` and the numbers inside). `synthInstance.maxHeartbeats` is
not a limit in this sense: that budget is counted inside the toolchain's own code, the same in both
modes.

Reading the count: the library is compiled with `lean_io_get_num_heartbeats` renamed to a hook in
the server, and the patched interpreter notes when interpreted code looks up `IO.getNumHeartbeats`.
Either marks the command ("heartbeat count read"). Code of the toolchain itself that reads the
count natively is not seen: `exact?`, `apply?`, `rw?` budget their search by the heartbeats left,
and the profiler's `useHeartbeats`. Those are what `LEANFAST_NATIVE_WORDS` is for.

Not covered by anything: library code that gives part of its work a smaller heartbeat budget of its
own (not written in the command's text), catches the timeout and carries on with another result.

**Printed counts are not stock's in a server that has run other checks, with or without the
library.** `native/tests/heartbeat/h_*.lean` print the heartbeats of one tactic call. With the switch
off, a process that has checked something else before prints less than stock (h_tauto 65,934 for
stock's 66,944, h_meta 1,764,300 for 1,764,997). With the switch on these commands are elaborated
again interpreted and print the same kind of number (within 3 % of stock's; `tests/test_native.py`
part 3). Where it comes from (`tests/hb_warm.py` prints all of this; switch off, stock interpreter):

* Part of what a command allocates is paid once per process, and stock pays it in every file because
  every file is a new process. Stock itself, the same `omega` goal three times in one file: 28,983,
  28,877, 28,861 heartbeats; `#eval` of the same term: 18,841, 18,751, 18,739.
* Two things are paid once. The interpreter's symbol cache (`g_native_symbol_cache`): the first
  lookup of a declaration name in a process builds its symbol name, about 10 heartbeats; later
  lookups, by any interpreter instance of the process, find the entry. Measured in stock: 200
  functions each called once cost 2,332 more the first time than later, one function called 200 times
  338 more: 10.0 per name. This is the larger part for interpreted code, so for everything Mathlib's
  tactics do: every library function a check is the first to touch. And the closed terms of compiled
  code (`lean_obj_once`): allocated at first use, kept for the process; a compiled program with no
  interpreter uses 156 heartbeats for its first call of a JSON function and 154 for each later one.
* It is process-wide, not in the shared header state: a warm-up under another header, imported
  separately, lowers the counts exactly as a warm-up under the same header (omega 28,983 → 28,888,
  simp 6,822 → 6,809, `#eval` 18,850 → 18,778 in both). The realizations of imported constants are
  per check already (`ownImportRealizations`).
* It is not the replayed prefix: a prefix is replayed only from states in memory, so by a process
  that has elaborated it and paid already.
* The direction: a warm server prints less than stock, never more, from these two causes. Apart from
  them a fresh engine process is within a few heartbeats of stock, on both sides: −5 on a `def`,
  +2 on an `#eval`, and +16 of 15,123 on a `simp` that derives equation lemmas (not explained; stock
  itself varies by ±10 from run to run on such commands).

Neither can be reset between checks: the symbol cache is one map for the process (it could be
charged per check, by keeping per check the names already charged), the closed terms are tested
inline in compiled code.

**Could native code report the interpreter's count ("virtual heartbeats")?** Partly, and not from
Lake's C. The first approach did it: the generator added, at every call from library code into a
toolchain function with a boxed variant, the boxes the interpreter would have allocated (known from
the callee's signature in the IR). That brought the native count to within 900 to 1,700 heartbeats
of stock's per tactic call on these files (native-report.md 5.2), always below. The rest is
constants, which the interpreter evaluates again in every interpreter instance, and stub closures;
both depend on where interpreter instances begin and end at run time, which native code cannot see.
So it is a bound that gets closer, not equality, and it needs C generated from the IR instead of
Lake's C: every module compiled again by our own emitter, kept equal to Lean's. In Lake's C the
scalar operations are plain C operators and cannot be told from other arithmetic. Not cheap; the
margin and the interpreted second run cover the same ground.

## 5. Stack depth

The interpreter checks the stack on every call and its frames are several times larger than native
frames, so stock reports "deep recursion" (or aborts) at a recursion depth that native code passes.
Nothing detects that: a command whose library code recurses deep enough to exhaust the stack in the
interpreter, and not natively, gets an answer here and an error in stock. The reverse cannot
happen. `maxRecDepth` is counted by Lean code and is the same in both.

## 6. Differences from stock that remain

1. Heartbeats, as in 4: a command with a native/interpreted ratio below the margin that stock times
   out; budgeted searches in the toolchain not named in `LEANFAST_NATIVE_WORDS`; library code with its
   own caught budget.
2. Stack depth, 5.
3. `extern` library declarations called from library code: stock aborts (the interpreter has no
   symbol), the library calls the C function. `native/tests/files/t_extern.lean` prints an answer
   here. `report.txt` lists the `extern` declarations the library contains; the first approach left
   out every declaration that uses one, which Lake's C does not allow per declaration.
4. Library closures kept in a state by a natively elaborated command, 3.2.
5. `set_option profiler true`: no "interpretation of …" lines for library code.
6. A constant that panics when evaluated, 3.3.

Independent of this work and unchanged: a file that sets `interpreter.prefer_native false` changes
lookups for the whole process; `IO.Ref`s of libraries live as long as the process.

## 7. Tests

`tests/test_native.py` (engine built with `LF_STATIC_LEAN=1` and both archives; `LF_SERVER`,
`LF_CLIENT` for the server part) builds the library from `native/testlib` and checks: the modules
left out for calling Lake; output equal to
stock for `native/tests/files`, `perf`, `guard` with the switch on, in one process; the reasons for
elaborating again (`native/tests/rerun`: none in a file with two heavy proofs under the margin and ten
cheap commands, none under a limit raised with `set_option maxHeartbeats n in`, none in a file with ten
ordinary errors, none for the maximum recursion depth, one for a heartbeat timeout; one, and only that
command, for a command over the margin); the name guard; heartbeat files; interpreted and native time; four first imports
at once, three times; shadow mode and the log; margin 0; a manifest that does not fit; header
images; the duplicate rule on `native/testdup` (which module stays, the report and stderr lines, the
default exclusion of `Cache.*`, `--require`, and checks that import a shadowed module: interpreted,
stock's output); the same through `leanfastd` with `status`.

`tests/difftest.py tests/scen/*.txt` (the scenarios import the toolchain only, so the library is
loaded and not used): 89 of 91 with the switch off and with it on in the last full run. The two are
`process_exit.txt` scenarios with one text, and the difference is in stock: the one stock run kept as
the answer ended at `IO.Process.exit` before it had printed the line of the command before. That file
alone against fresh stock answers: 9 of 9, off and on, twice each.

Check time in a fresh engine process, switch off → on, import included (4 shared cores, load about
25; the order of magnitude is the result, not the digits):

| file | interpreted ms | native ms |
|---|---|---|
| p_burn_data | 19437 | 2543 |
| p_models | 4077 | 140 |
| p_burn_meta | 2326 | 588 |
| p_tauto | 1186 | 457 |
| p_simproc | 1171 | 898 |
| p_macro | 3149 | 1501 |
| p_burn_expr | 14465 | 26687 |

`p_burn_expr` is the cost of the margin: its command uses 72 % of the default limit natively (144 M
heartbeats; 156 M interpreted), so it runs twice, natively and interpreted.

Through `leanfastd` and the client (wall time of the client, same conditions): p_burn_data 16486 →
310 ms, p_models 5172 → 248 ms; p_tauto and p_simproc, about 1 s each, moved by less than the
run-to-run noise (three runs: faster twice, slower once).

## 8. Not verified

* At Mathlib's size only the library build has run (section 2), and not yet with the duplicate rule
  as it is now: which module the rule keeps there, how many modules are shadowed, and whether the
  definitions read from the C of modules that are not compiled agree with the objects (the script
  prints a warning when they do not) are to be read from `report.txt`. Not measured: load time,
  constant initialization time, how often real files are elaborated again. The server's symbols are
  taken to be those of `libleanshared.so`; where the static server lacks one of them the library
  does not load, and says which.
* Other duplicates than `Lean.Name.fromComponents` in Mathlib: the first run's report names one
  symbol per module, so there may be more pairs.
* Real tactics. The stand-in exercises tactic, macro, simproc, attribute, extension and `initialize`
  code paths, not Mathlib's.
* macOS: the loader (`dl_iterate_phdr`, ELF program headers), the link line and `build-leancpp.sh`
  are Linux only.
* More than one library directory at once (the code allows 16; one was tested).
