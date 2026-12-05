# Library tactic code as native code

**Record of the first approach.** This report describes a per-declaration IR-to-C generator whose
libraries also worked with stock `lean --load-dynlib`. The server does not use it: it takes the C that
Lake already keeps, see [native-libs.md](native-libs.md). Sections 1 and 2 (how the interpreter picks
native code, module initializers) still hold. The generator and its scripts (`native/LfNativeGen.lean`,
`LfEmitC.lean`, `build.sh`, `build-native.sh`, `native/tests/*.py`, `*.sh`, `GuardTest.lean`) are
removed; they are in the history up to commit 60cde01. `tests/test_native.py` tests what replaced
them.

Everything below was run in the container with Lean 4.33.1 (819816b2) on Linux x86-64. Nothing was run
on macOS. Source references are to `lean4/src` of that commit.

## 1. How 4.33.1 chooses between interpreting and calling native code

### 1.1 Symbol lookup (`library/ir_interpreter.cpp`)

`interpreter::lookup_symbol(fn)` (l.827-869) decides, per declaration **name**:

1. the interpreter instance's own cache, then the process-wide `g_native_symbol_cache` (l.375-378:
   "caches native symbol lookup successes _and_ failures; we assume no native code is loaded or unloaded
   after the interpreter is first invoked"). The key is the Lean name only: not the environment, not the
   options, not the module the name comes from.
2. on a miss, if `interpreter.prefer_native` is set, or the declaration is `extern`, or it has an
   `[init]` attribute (l.848): `stem = getSymbolStem env fn` (`Lean/Compiler/ModPkgExt.lean`: the name
   mangled with `lp_<package>_` of the declaring module, `l_` without a package); first
   `dlsym(RTLD_DEFAULT, stem ++ "___boxed")` (l.851; `mkMangledBoxedName`), then the `@[export]` name
   or the plain stem (l.857-862). `lookup_symbol_in_cur_exe` is `dlsym(RTLD_DEFAULT, …)` (l.341-362).
3. the answer, found or not, is stored in both caches (l.866).

`interpreter.prefer_native` defaults to **true** (l.54-55, registered l.1219, read per instance l.1047;
`src/CMakeLists.txt:131` passes `false` only while building Lean itself). The option is read on a cache
miss only, so in a long-lived process the first asker decides for everybody.

### 1.2 Calls and constants

* `call` (l.935-981). Native callee: every argument is boxed with `box_t` (l.273-293: an allocation
  for `Float`, `Float32`, `UInt64`, `USize`; none for smaller integers on 64-bit), borrowed parameters
  are retained when the boxed variant was chosen, the result is unboxed and released. An `extern`
  declaration without a symbol throws "Could not find native implementation of external declaration"
  (l.967). Interpreted callee: arguments are copied to the stack unboxed, the body is evaluated.
* `load` (constants, l.881-932), in this order: the instance's constant cache; `g_init_globals`
  (process-wide, by name; values of `[init]` declarations run in the interpreter); a native symbol,
  read as `*(T*)addr` and assumed initialized; otherwise an `[init]` declaration is an error ("cannot
  evaluate `[init]` declaration … in the same module", l.922) and anything else is evaluated from IR and
  kept in the instance's cache. An interpreter instance (`with_interpreter`, l.431-444) lives for one
  outermost entry into interpreted code with a given environment and options object, so interpreted
  constants are re-evaluated at every such entry.
* Partial applications: of a native function, a closure of its address; of an interpreted one, a stub
  closure holding environment, options and declaration (`mk_stub_closure`, l.474-483), entered through
  `stub_m_aux` (l.996-1002).
* `eval_body` calls `check_system("interpreter")` (l.627-642) at every function body: stack overflow is
  an exception there and the cancel token is polled. Native code does neither.

### 1.3 Initializers

* `Lean/Compiler/InitAttr.lean`, `runInitAttrForMod` (l.159-197), for each imported module: first
  `runModInit` (l.40) = `lean_run_mod_init_core` (`ir_interpreter.cpp:1193-1207`): `dlsym` of the
  module's initializer (`initialize_<pkg>_<Module>`; for a `module` importer `runtime_initialize_…` and
  `meta_initialize_…`, l.166-171) and call it with `builtin = 0`; if a symbol was found the module is
  done. Otherwise, unless the module is in `interpretedModInits` (l.48, 178-180), its `[init]`
  entries run in declaration order (the attribute is registered with `preserveOrder := true`, l.56):
  `evalConst (IO Unit)` for `initialize do …`, `runInit` for `initialize x : T ← …` (l.196).
* `run_init` (`ir_interpreter.cpp:1127-1148`) calls the initializer and stores the value **in the
  native variable if the declaration has a symbol, else in `g_init_globals`** (l.1135-1140). It stores
  an object pointer whatever the declared type.
* `runInitAttrs` (l.199) walks all modules during `finalizePersistentExtensions`
  (`Lean/Environment.lean:1994`); `runInitAttrsForModules` (l.212) walks given modules and is what
  `Leanfast.Image` calls.
* C emitted by `lean -c` (`Lean/Compiler/LCNF/EmitC.lean`): the module initializer first calls the
  initializers of all imports, then assigns every non-static constant of the module eagerly and runs
  `[init]` and `[builtin_init]` declarations (`emitDeclInit`, l.986-1005; the `builtin` argument is not
  consulted in 4.33.1). The interpreter never runs `[builtin_init]` declarations.

### 1.4 `--load-dynlib`, `--plugin`, Lake `precompileModules`

* `--load-dynlib=F` (`Lean/Shell.lean:428`) is `Lean.loadDynlib` (`Lean/LoadDynlib.lean`):
  `dlopen(F, RTLD_LAZY | RTLD_GLOBAL)` (`library/dynlib.cpp:85`), nothing else. Symbols become visible
  to 1.1; no initializer runs.
* `--plugin=F` (`Shell.lean:423`) is `Lean.loadPlugin`: the same `dlopen`, then
  `initialize_<file stem without lib/_shared>` with `builtin = 1` (`dynlib.cpp:117-119`).
* Lake with `precompileModules` builds one dynlib per module and passes them in the module's setup file
  (`lake/Lake/Build/Module.lean`); `Lean/Elab/Frontend.lean:296` loads `setup.dynlibs`,
  `Lean/Environment.lean:2446` loads `setup.plugins` inside `withImporting`, before the import. During
  the import `runModInit` then finds each module's initializer and runs it natively.

### 1.5 What follows for one process with many environments

* A name that has a native symbol means that native code in every environment of the process, also in
  one where a different declaration has that name (demonstrated: 4. "name guard").
* Native initializers and interpreted initializers of the same module must not both run (extension and
  attribute registration fails the second time); and a module initializer emitted by `lean -c` runs the
  initializers of all imports, which a process that already initialized some of them in the interpreter
  cannot allow.
* A library loaded after the interpreter asked for a name is not seen for that name. Libraries have to
  be loaded before the first import.

## 2. C for a compiled module without elaborating it again

`lean -c` emits C from LCNF "impure" declarations (`LCNF/EmitC.lean`), which are not saved. What a
module file keeps is `Lean.IR.Decl` (`IR/CompilerM.lean:120-140`, `.ir`; for a file that is not a
`module`, the `.olean`), produced from LCNF by `IR/ToIR.lean`. It has the same statements. Lost are:
binder names, variables bound to `erased`, the object count hint of `dec`, the order of prototypes
(hash map order in `lean -c`), and for files that are not a `module` the order of declarations
(a `module`'s `.ir` lists it, reversed, in `extraConstNames`, `Environment.lean:1898`). Not lost but
recomputed: which constants are static data (`LCNF/SimpleGroundExpr.lean`, ported to IR) and which are
extracted closed terms (by name, `_closed_<n>`).

`native/LfEmitC.lean` is `EmitC.lean` over `IR.Decl`; `native/LfNativeGen.lean` is the command line
(`lfnativegen stock OUT MODULE...` writes what `lean -c` writes). Built by `native/build.sh`.

Check, `native/tests/compare_core.sh` (re-runs `lean -c` on the toolchain's sources, runs the generator
on the toolchain's shipped `.ir`, compares with `native/tests/cnorm.py`):

    bash native/tests/compare_core.sh /home/claude/build/native/core /home/claude/leanprover/lean4/src $(cat all_src.txt)
    modules compared: 2322, differing: 1, C lines: 11168907      (401 SAME, 1920 EQUIV, 1 DIFF; 30 min)

* SAME: byte-identical.
* EQUIV: identical after four meaning-preserving rewrites of both texts: locals and labels renamed by
  first occurrence per function (`v_<binder>_<n>_` vs `x_<n>`); a local assigned `lean_box(0)` exactly
  once replaced by `lean_box(0)`; `lean_dec_ref_known(x, n)` read as `lean_dec_ref(x)` (same effect,
  `lean.h:783`; the hint only shortens the free path); prototypes compared as a set.
* The one DIFF, `Lean.Elab.App`: the toolchain's shipped `.ir` and a fresh `lean -c` run disagree
  about one shared closed term (`…elabNamedPattern…_closed_0..2` vs reuse of `elabAppFn._closed_11`).
  Against the `.ir` written by that same fresh run the generator's output is EQUIV (checked).
* Lake's own C for the test library (package prefix `lp_tb_`, `lp_tl_`): 10 modules EQUIV, 3 SAME; the
  file that is not a `module` (`TN.Basic`) is equal as a set of declarations (`cnorm.py --unordered`),
  its order is the generator's (callees first).

So emitting from `.ir` is sound; byte identity is not reachable because of the lost names.

## 3. What is built and loaded

### 3.1 The deployed C differs from `lean -c` on purpose (`lfnativegen c`)

* **No initializer functions.** Without an `initialize_…` symbol `runModInit` finds nothing and the
  interpreter runs the `[init]` declarations exactly as today, once per process, in the same order,
  under `Leanfast.Image`'s existing bookkeeping. A valued `[init]` declaration is an exported variable;
  `run_init` stores the value there (1.3) and native code reads it. Nothing about initialization
  changes, so nothing has to be made equal. `[init]` declarations of scalar type are left interpreted
  (`run_init` would store a pointer into them), as are modules with `[builtin_init]`.
* **Other constants are computed on first use** (`lean_obj_once`), with unexported storage: interpreted
  code keeps evaluating them from IR, native code keeps its own copy, other modules of the libraries
  call an accessor (`_lfg_<stem>`). No constant depends on an initializer having run. Static data
  stays static.
* **Heartbeats.** Every small allocation is a heartbeat (`lean.h:483`), `maxHeartbeats` counts them,
  and interpreted code allocates where native code does not: the boxes of 1.2. Before and after each
  call from library code to a toolchain function that has a `_boxed` variant, the C adds the
  heartbeats the interpreter's boxing would have cost (`_lf_hb(n)`, n known from the callee's
  signature). Measured need and remaining difference: 5.2.
* **Selection** (`OUT/plan.txt` lists it): with policy `meta` (default) the declarations that can run
  while a file importing the library is elaborated: `meta` declarations and `[init]` declarations of
  `module`s, every declaration of other files, and everything these reference, plus the `_boxed`
  variant of each. Policy `all`: every compiled declaration. Left interpreted, with every user:
  `extern` declarations of the libraries (stock has no symbol for them and fails the call; verified,
  4.), declarations with an `@[export]` name, references to toolchain declarations without a symbol
  in the toolchain's shared libraries (checked with `dlsym` at generation time). A selected declaration
  never references an unselected library declaration.

### 3.2 Libraries: one per package (`native/build-native.sh`)

One object file per module (resumable, parallel), one shared library per package, `liblf_<pkg>`.
Symbols are already unique per package (`lp_<pkg>_…`), so libraries cannot collide; a package's
library references the packages it calls and the Lean runtime, resolved in the process; load order is
package dependency order (`OUT/packages.tsv`). Per-module libraries would mean thousands of `dlopen`
calls and symbol scopes; one library for everything would be rebuilt whenever any package changes.
Linux: `-Wl,-z,now`, so a missing symbol fails `dlopen` instead of a later call (the script loads the
finished libraries once, `lfnativegen tryload`, and removes the manifest if that fails).
`OUT/lib/manifest.tsv`, written last: toolchain commit, policy, roots, per library its size, hash and
the packages it calls, per module the `.ir` file it was generated from with size and hash.

### 3.3 Loader: `lean/Leanfast/Native.lean`

`Leanfast.Native.load dir searchPath`, once, at start-up, before any import:

1. reads the manifest; wrong version or toolchain: nothing is loaded;
2. per package: library hash, every module file's size and (if newer than the manifest, or with
   `LF_NATIVE_VERIFY=hash`) hash; a package that fails, or calls one that failed, is not loaded;
3. imports the manifest's roots once with `loadExts := false` (no initializer runs, nothing is
   evaluated) and drops packages whose modules the search path finds elsewhere;
4. `dlopen`s the remaining libraries in order;
5. calls `evalConst` once for every declaration the libraries define, with a copied name: this makes
   the interpreter's process-wide lookup (1.1) positive for every such name before any check can ask,
   so a check cannot turn a library name negative for the others;
6. unmaps the modules again and returns a fingerprint (hash of the manifest and of what was left out;
   0 = nothing loaded).

Guards, because of 1.5:

* `Native.checkImports env oleanOf` per import set: `full` (every library module is imported, from
  the recorded file: no file can declare a library name again), `subset n` (some are not imported),
  `mismatch why` (a library module name resolves to another file, or a module outside the libraries
  declares a name the libraries define: decline), `inactive`.
* `Native.checkNames env`: the first compiled declaration of the checked file whose name the libraries
  define. For `subset` environments only.

## 4. Tests (all in the container)

Test library `native/testlib` (built with Lake into a private copy): package `tb` (plain definitions
with `UInt64`/`Float`/`USize`, `@[implemented_by]`, `@[extern]`; `initialize` IO refs, a persistent
extension with an attribute, an option, a trace class) and package `tl` depending on it (`elab` tactics
doing `Expr`/`MetaM` work, a hand-written tautology prover that builds proof terms, `simproc`,
`dsimproc`, `simproc_decl`, a simp attribute, macros, a syntax category, a term elaborator, an
unexpander; `public`, `meta` and `public meta` imports), plus `TN`, a file that is not a `module`.

    LF_JOBS=2 bash native/build-native.sh /home/claude/build/native/tl-out TL TN
      13 library modules, 9 with native code (989 of 1140 declarations), 924 kB of C, 2 libraries, 448 kB

Four set-ups, `native/tests/modes.py --modes stock,dynlib,engine,engine-native` (stock `lean`; stock
with `--load-dynlib` of the two libraries; the engine interpreting; the engine with the libraries):
`t_basic.lean` (60 lines covering every feature above, including failing tactics and `#eval` of
library functions) and the seven workload files of 5.1: **stdout and exit code identical in all four
set-ups, 8 of 8 files.**

    LF_NATIVE_DIR=…/tl-out/lib python3 tests/difftest.py tests/scen/*.txt     37/37 identical to stock
    … difftest.py --files t_basic.lean (libraries loaded / not loaded)        2/2 and 2/2 identical
    … difftest.py --fresh-each --files p_*.lean (libraries loaded)            14/14 identical

(`tests/scen` at the time: axioms, cancel, cancel_async, cancel_tasks, kernel_reject,
realize_two_modules, snapshot_options, sync_theorem, trace_info.) The engine used is a private build
of the repository's sources with the start-up call added to a copy of `Main.lean`
(`native/tests/build_engine.sh`). The four set-ups (8 of 8), the scenarios (37/37) and the file mode
(16/16 with `t_basic.lean`) were run again with the engine sources of commit c997e0c.

Name guard, `native/tests/guard` with `native/tests/GuardTest.lean`: `g_subset.lean` imports only
`TB` and defines its own `TL.burnData`; stock prints `42`; with the libraries in the process the same
file prints `10831867491643687281` (the library's function ran) and the guards report
`imports: subset 6`, `names: some TL.burnData._boxed`. `g_full.lean`: `full`, `none`.

Fallback: five damaged copies of the library directory (other toolchain in the manifest, a module
size changed, a module hash changed with a newer file, a truncated library, no manifest): the affected
packages and their dependents are not loaded, the notes say why, output unchanged.

`t_extern.lean` (a tactic calling a library `@[extern]` function): stock aborts with an uncaught
exception (exit by SIGABRT), with and without the libraries, identically. Not run in the engine: the
same abort would end the server process. That is independent of this work.

## 5. Measurements

### 5.1 Time of one check in a running engine (import already paid)

`python3 native/tests/measure.py --repeat 3 files/warm.lean perf/p_*.lean`, best of 3, 4 shared cores
under load from other agents (±20 %); "stock" is the whole `lean FILE` process including its import.

| file | work | stock s | engine interpreted s | engine native s | gain |
|---|---|---|---|---|---|
| p_burn_data | 4e5 elements: arrays, sort, hash map, `UInt64`/`Float` | 7.36 | 5.75 | 0.24 | 24x |
| p_models | truth table over 18 atoms (2.6e5 rows) | 3.74 | 3.00 | 0.21 | 14x |
| p_burn_meta | 1e5 x (mvar, assign, `instantiateMVars`, `inferType`) | 2.10 | 1.25 | 0.53 | 2.4x |
| p_tauto | tautology prover, 4096 cases with proof terms | 1.73 | 0.60 | 0.34 | 1.8x |
| p_simproc | 1200 simproc calls from `simp` | 1.86 | 0.92 | 0.67 | 1.4x |
| p_burn_expr | 3e5 x (build, `headBeta`, `foldConsts`, hash) | 9.39 | 7.94 | 7.24 | 1.1x |
| p_macro | 1600 macro expansions, 600 syntax-category rewrites | 2.27 | 1.28 | 1.28 | 1.0x |
| t_basic | feature test | 1.18 | 0.15 | 0.15 | 1.0x |

The gain is the share of time spent in library code itself. Where the library only drives compiled
Lean functions (`simp`, `headBeta`, `instantiateMVars`, the parser and macro expander) there is little
or nothing to gain. Start-up cost of `load` in this set-up (roots import all of `Lean`): about 0.45 s
of CPU once per process.

### 5.2 Heartbeats

`native/tests/heartbeat/h_*.lean` print the heartbeats one tactic call used
(`lean FILE` vs `lean --load-dynlib=… FILE`):

| file | stock | native | native without `_lf_hb` |
|---|---|---|---|
| h_data | 4202267 | 4201077 | 50240 |
| h_expr | 10548124 | 10546713 | 9584308 |
| h_meta | 1764997 | 1763948 | 947335 |
| h_models | 406713 | 405816 | 312 |
| h_tauto | 66944 | 65256 | 65249 |
| h_simproc (two calls) | 17655, 13359 | 16783, 12337 | 16783, 12337 |
| h_macro | 19398 | 11990 | 11990 |

Without the emulation native code uses up to 1300 times fewer heartbeats than stock: a file that stock
rejects with a `maxHeartbeats` timeout would pass. With it the native count is lower by about 900 to
1700 per tactic call here (185 per macro expansion). The rest is constants: the interpreter evaluates
each constant again in every interpreter instance (1.2), native code once per process. That part is
not emulated (an instance boundary is not visible to native code). In every measurement native ≤ stock.

### 5.3 Compiling

`leanc -O3 -DNDEBUG` on 12 generated files of the toolchain itself, 19.8 MB of C: 90 CPU seconds
(0.22 MB of C per CPU second), objects 13.6 MB. `-O2` takes 86 CPU seconds (objects 13.5 MB), `-O1`
76 (14.0 MB): the optimisation level is not where the time goes, so the default stays `-O3`. The toolchain's own numbers: 348 MB of `.ir` are
466 MB of C and 231 MB of shared libraries (0.5 bytes per byte of C). The generator writes about
12 MB of C per second. One small file: 0.42 s to compile, 0.12 s to link.

## 6. Where native code does not behave like stock

1. **Heartbeat counts are slightly lower than stock's** (5.2). A command that stock times out can pass
   when its use is within that margin of the limit; a timeout can be reported at another place;
   `count_heartbeats` prints another number; code that budgets by remaining heartbeats can stop at
   another point. Needed in the engine: decline every check whose output contains a heartbeat timeout,
   and every check in which a command comes within a margin of its limit. The margin must be measured
   on the Mac with real tactics (8.).
2. **Names** (1.5): handled by `checkImports`/`checkNames`, which the engine must call. In a `subset`
   environment the declaring command itself can already have run the wrong code before `checkNames`
   sees it; a signature mismatch there is undefined behaviour. Declining `subset` checks avoids it.
3. **Stack overflow** in library code: an error message in stock, a crash of the process natively.
4. **Cancellation**: interpreted code polls the cancel token at every call, native code only where the
   Lean code itself calls `checkSystem`/`checkInterrupted`.
5. `set_option profiler true` output loses its "interpretation of …" lines.
6. Independent of this work, seen on the way: `interpreter.prefer_native false` in one check changes
   lookups for the whole process (1.1); a tactic that calls an `extern` library function aborts the
   process (4.); `IO.Ref`s of libraries live as long as the process.

## 7. Integration

Engine start-up (`lean/Main.lean` after `Lean.initSearchPath`, and the corresponding place for the
hosted engine), before the first import:

    let fp ← Leanfast.Native.load dir (← Lean.searchPathRef.get)

with `dir` = `OUT/lib`; add `Leanfast/Native` to `lean/build.sh` (compile before `Leanfast/Image`,
link `Leanfast/Native.o`). Then:

* `fp` (also `Native.fingerprint`) into every key under which results or images are stored outside the
  process (next to `LEANFAST_GENERATION`/toolchain in `Leanfast.Image`'s manifest and in the result
  store's key). In-process keys do not need it: it cannot change while the process runs.
* per import set: `Native.checkImports env oleanOf`; `mismatch` → decline; `subset` → decline, or run
  and call `Native.checkNames env` after every command and decline on `some`.
* the heartbeat rule of 6.1.
* no change in `Leanfast.Image`: initializers run as before.

## 8. Mac

    cd <project with Mathlib>            # LEAN_PATH is taken from `lake env` there
    LF_ESTIMATE=1 bash native/build-native.sh ~/lf-native Mathlib     # C only; prints size and cost
    bash native/build-native.sh ~/lf-native Mathlib                   # nice 10, 4 jobs, resumable

Writes only under the given directory. Not run on macOS; untested there: the generator's link line
(`leanc`), `-Wl,-bind_at_load`, linking a package's library against the libraries it calls.
"Modules that matter" = modules with at least one selected declaration (3.1); the script prints the
count and `plan.txt` lists every module with selected/total declarations and every declaration left
out with the reason.

Cost: unknown until the estimate has run, because the share of Mathlib's `.ir` that policy `meta`
selects is unknown here. From 5.3: CPU seconds ≈ bytes of C / 0.22 MB (this container's cores; the
Mac's are faster), libraries ≈ half the bytes of C. If the selected code is the size of a third of the
toolchain's (150 MB of C) that is about 11 CPU minutes and 75 MB.

Heartbeat margin: run a sample of real files with `lean` and with `lean --load-dynlib=…` (the
libraries work in stock, 4.), with `count_heartbeats in` on the heavy declarations, and compare.

## 9. `#eval` and `native_decide` on the checked file's own definitions

Not built. Assessment:

* In one process it cannot go through the interpreter's own lookup: that is keyed by name for the
  whole process (1.1), and two checks routinely define the same names. Unique symbol prefixes per
  check do not help, the cache would still hand check B the address found for check A.
* A safe design needs process isolation: a worker process per such check (started from a template
  that has the imports mapped), which compiles the file's IR with `lfnativegen`'s emitter, `dlopen`s
  it and exits afterwards; its symbol cache dies with it. Cost per check at least 0.55 s (5.3), so
  only worth it for evaluations above about a second.
* What agents' proofs evaluate with `native_decide` is mostly library code (decidability instances,
  `Nat`/`Finset` functions). That is covered by building the libraries with `LF_POLICY=all`, with the
  same guards as above, and no per-check compilation.

## 10. Not done

* macOS run; Mathlib-scale run (no Mathlib here); the heartbeat margin for real tactics.
* The engine does not call the guards yet (owner's files); `checkImports`/`checkNames` are tested
  through `GuardTest.lean` only.
* Charging constants per use (would make the native heartbeat count an upper bound of stock's instead
  of a lower one) and per-check native code (9.).
