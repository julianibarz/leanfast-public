# Serving `lake build` (module compiles)

For each module, Lake runs (`Lake.compileLeanModule`, Lean 4.33.1):

    LEAN_PATH=... lean FILE -o M.olean -i M.ilean -c M.c --setup M.setup.json --json

leanfast serves that call. The client takes `-o/-i/-c` (also `-oF`, `--o=F`), `-R/--root`, `--setup` and
`--json`, reads the setup file and sends the compile as one more option before the file
(`proto::COMPILE_ARG`, `-Dleanfast.compile=SPEC`, SPEC the JSON of `CompileSpec.parse`). The server
never answers a compile from its result cache. The engine (`Engine.compileFrom`) takes the imported
environment from its warm header (main module and package from the setup, the setup's options on top
of `-D`), runs Lean's own command loop with none of the engine's reuse (no kept states, declaration
cache, tactic memo or `decide` beside the kernel), reports the messages as `lean --json` does, and, when
no error was reported, writes the `.olean` parts (`.olean.server`, `.olean.private`, `.ir`, `.ir.sig` for
a `module`), the `.ilean` and the C file exactly as `runFrontend`/`shellMain` do, into a directory of its
own. The answer carries them (`proto::compile`); the client writes each next to where `-o/-i/-c` say
(write then rename).

Not served (64): `--plugin`, `--load-dynlib`, `-b`, a setup with plugins or dynlibs or its own imports,
or one whose imported `.olean` files are not the ones `LEAN_PATH` finds (the engine imports by search
path). A `--setup` with `isModule` for a file that is not a `module` is an internal error (70).

During `writeModule`, the calling thread owns a frequency-cache scope (`lf_ix_export_begin/end`,
lean/discrhook.c). Its imported map is the exact stock left fold of
`symbolFrequencyExt.getState env`, using the compiled stock fold also used by `lf_ix_measure_fold`.
Its local map starts empty and stock computes it on demand from the final module environment.
`--wrap=lean_st_ref_get/set` redirects only this thread's accesses to the two frequency refs into
that scope. This also catches getters inlined into stock export callbacks. No global ref is cleared,
swapped or filled, so concurrent checks can retain, install and use other headers' indexes. Nested
scopes restore their predecessor; `finally` releases a scope on both success and exceptions.
There is no export lock (rust/LOCKS.md).

The `symbolFrequency`/`symbolFrequencyMap` wrappers skip `lf_ix_suggestions` in an export scope:
export is not a selector's first use and must not mark or charge either selector map. Other threads
and calls outside export use the existing accounting unchanged. The ref wrappers outside export
forward directly without allocating. `lf_ix_measure_fold` is unchanged. Module output requiring
`.olean` export needs `LF_STATIC_LEAN=1` and the frequency/ref wraps in both link commands
(lean/build.sh and embed/build.rs); an unwrapped/shared-library build rejects export explicitly.

### Export-cache audit

Audited `src/Lean` of Lean commit `819816b2e0a3bf405af45ae5c7af2491d8f5bee6`, including every
`exportEntriesFnEx`/`exportEntriesFnEx?`, the simpler `exportEntriesFn` callbacks and the scoped
`exportEntry?`/attribute `filterExport` callbacks they invoke. Source search:

    rg -n 'exportEntriesFnEx|exportEntriesFn\s*[:=]|exportEntry\?|filterExport\s*[:=]' src/Lean

| Cache or callback | Export path and treatment |
|---|---|
| `localSymbolFrequencyMapRef` | [SymbolFrequency.lean](https://github.com/leanprover/lean4/blob/819816b2e0a3bf405af45ae5c7af2491d8f5bee6/src/Lean/LibrarySuggestions/SymbolFrequency.lean): `symbolFrequency` export calls `cachedLocalSymbolFrequencyMap`; `sineQueNon` export also reaches it through `localSymbolFrequency`. Both use the export's private cache. |
| `symbolFrequencyMapRef` | [SineQuaNon.lean](https://github.com/leanprover/lean4/blob/819816b2e0a3bf405af45ae5c7af2491d8f5bee6/src/Lean/LibrarySuggestions/SineQuaNon.lean): `sineQueNon` export calls `prepareTriggers → triggerSymbols → symbolFrequency`. Uses this export environment's imported map, independent of installed indexes. |
| `sineQuaNonTriggersRef` | Read by `sineQuaNonTriggerMap`, used in selection and trigger inspection, never by `prepareTriggers` or either export callback. No export override needed. |
| LibrarySearch `ext`, `starLemmasExt`; Rewrites `ext` and module-tree ref | Search-only IO refs, never read by these export paths; unchanged. |
| Attributes (tag, parametric, enum); scoped entries; instances and matcher info | Export reads the supplied extension state and environment visibility. Scoped/attribute export filters also contain no process-cache reads. |
| Compiler MetaAttr, IR/CompilerM, LCNF PhaseExt (decls/signatures), Main, Specialize, ElimDeadBranches | Export sorts/filters environment extension state. The specialization and function-summary caches are persistent environment state, not IO refs. |
| DocString/Extension, ExtraModUses | Export only serializes extension entries. `builtinDocStrings`/`builtinVersoDocStrings` refs are used by lookup, not export. |
| CollectAxioms | Export uses a fresh `StateM` cache and imported entries from this environment. No process-wide cache. |
| Remaining simpler exports (documentation, lint logs, reducibility, structure/equation information, sparse cases, simprocs and constant folders) | Serialize/filter supplied state; no IO-ref cache reads. |

`Environment.computeExtEntries` enumerates the process's `persistentEnvExtensionsRef` registry;
that registry holds extension descriptors, not a lazily computed index. This change does not replace
registries or arbitrary downstream export callbacks. The audit above covers pinned Lean's callbacks;
Mathlib's source callbacks were not available in this checkout.

## Retention (`no_retention`)

A compile keeps nothing of the module on disk: its answer is never put in the result cache, the
engine writes the files to a temporary directory of its own and deletes it before answering, and with
`no_retention` there is no audit record, spool or engine store and bug bundles hold no file bytes (as
for checks). Only a server killed while it writes a module can leave that directory behind, in the server's
temporary directory (`TMPDIR`, else /tmp; give the unit `PrivateTmp=yes` to have it emptied when the
service stops). The answer itself, `.olean`/`.c` bytes
included, exists only in the socket and in the client, which writes it where lake asked.

## Deploying

`linux/lake-overlay.sh TOOLCHAIN CLIENT DIR` makes a sysroot overlay whose `bin/lean` is the client.
Then

    LAKE_OVERRIDE_LEAN=true LEAN_SYSROOT=DIR LEAN=DIR/bin/lean lake build ...

with the client's `LEANFAST_SOCKET`/`LEANFAST_CONFIG`. Lake's traces keep the toolchain's githash, so
modules stock built stay up to date and the reverse. Rollback: run lake without the three variables.

## Checks

- `tests/lake_ab.sh WORKSPACE OVERLAY MODULE...`: removes the modules' outputs, builds them with stock
  lake, then again through the overlay, compares every file byte for byte and prints both wall times.
- `LEAN=.../bin/lean LF_SERVER=.../leanfastd LF_CLIENT=.../leanfast python3 tests/test_compile_export.py`
  with Mathlib's `LEAN_PATH`: compares six exports against stock, including two concurrent exports
  while a different header's indexes are held. Covers plain `.olean` files and a `module`'s parts/IR,
  imported frequency skew and different local frequency maps. Requires a rebuilt static server.
- `LF_HB_MATHLIB=1 python3 tests/test_index_heartbeats.py` with the same toolchain/client/server and
  `LEAN_PATH`: checks first-use heartbeat charges against stock. Neither VM test was run on the Mac
  for this change; no Lean/Cargo toolchain is available here.
- Measured (container, no Mathlib, 2026-12-06): 8 modules (plain, `module` with server/private parts and
  IR, errors in the header and in commands, a command elaborator, `initialize`, macros, `#eval`,
  `@[export]`): stdout, `.olean` parts, `.ilean` and `.c` identical to stock; a real `lake build` of a
  4-module workspace through `leanfastd`: 16 files identical.
