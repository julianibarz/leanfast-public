# Import for one long-lived process: measurements, what was built, what is left

Lean 4.33.1 (pinned toolchain), cloud container (4 cores shared with other jobs, load 5-10 during most runs,
so times are upper bounds). `import Lean` = 2,322 modules, 11,610 files, 1,903 MB, 206,647 constants. Nothing
here was run by me on the Mac or against Mathlib; every Mathlib or macOS figure is marked as an estimate, or as
reported by the lead from the Mac. A synthetic library of Mathlib's shape stands in for it (section D.0).

Code: `lean/Leanfast/Image.lean` (imports only `Lean`). Experiments: `exp/import/` (`build.sh OUT FILES...`,
outputs in `exp/import/build/`; test library `testlib/`, inputs `cases/`). To rebuild what the commands below use:

```
cd exp/import && export LEAN_SYSROOT=/home/claude/tc/lean-4.33.1-linux PATH=$LEAN_SYSROOT/bin:$PATH
./testlib/build.sh
for x in A1 A2 A3 B1 B3 D1; do ./build.sh $(echo $x | tr A-Z a-z) Probe.lean ../../lean/Leanfast/Image.lean $x.lean; done
./build.sh img Probe.lean ../../lean/Leanfast/Image.lean Img.lean
```

Private memory below is `Anonymous` from `/proc/self/smaps_rollup` (heap plus written pages of private file
mappings). `Private_Dirty` is misleading right after a file was written.

## A. A second header in the same process

### A.1 What stock does (`build/a1`)

`lean_compacted_region_read` maps each file at the address stored in it (`MAP_FIXED_NOREPLACE`). When the address
is taken, which is the case for every file a previous import of the same process mapped, it reads the whole file
onto the heap and rewrites its pointers.

| Step, one process | Time | Private memory added | Files copied to the heap |
|---|---|---|---|
| `import Lean` | 548-682 ms | 104 MB | 0 of 11,610 mapped |
| `import Lean.Elab.Command` + `Std` | 1,326 ms | 1,032 MB | 6,600 (971 MB) |
| `import Lean`, other options | 2,752 ms | 1,995 MB | all |
| again | 2,589 ms | 1,997 MB | all |

### A.2 Sharing import (`build/a2`, `build/a3`, `build/img seq`)

`Image.lean` keeps one process-wide module cache. Lean's own import loop (`importModulesCore`) is copied with the
file reads replaced by cache lookups and the search path passed as an argument; Lean's own `finalizeImport`
builds the environment from it. Same four steps: 2nd 186 ms and +58 MB, 3rd 357 ms and +84 MB, 4th 358 ms and
+84 MB, no file copied. `build/a3`: 8 headers (plain, and `module` headers at exported and server level with
public, meta and `all` imports) give the same module order and flags, constant tables, module index per
constant and imported entries as stock: 0 mismatches.

Module identity. A search-path root is static or mutable by the engine's glob patterns, passed per call
(`staticRoots?`). Under a static root a module is cached by root and name and never read again. Under a
mutable root it is cached by the content of its `.olean` (two 64-bit hashes; `.server`/`.private`/`.ir` parts
compared on every hit), hashed again after mapping so a file replaced meanwhile is not taken. Measured
(`img seq - off cases/stmt_use.lean @Lean ov1@Lean,LfT.Stmt! ov3@Lean,LfT.Stmt! ov2@Lean,LfT.Stmt!`): the same
content under another overlay path returns the same environment in 13-18 ms; a rebuilt module under the same
name gets its own identity and the right output (10 against 11); its file wants the address of the first
version, so it is copied to the heap (51 KB).

Holes in the static/mutable notion, both layers:
1. Static roots must not change while the process lives. The engine's generation changes its key, but this
   cache would still serve the old mappings. Rule: restart the process when a static generation changes.
2. A module under a static root that imports a module found only under a mutable root is not followed by the
   engine's fingerprint. It is followed here and reported as `Stats.mutableUnderStatic`.
3. The content hash is not cryptographic. Fine while only the harness builds statement modules.
4. A mutable module with `initialize` declarations: Lean runs initializers once per module name and keeps their
   values by declaration name, so a rebuilt version silently gets the first version's. Reported as
   `Stats.mutableInits`; the engine should decline such a check.

### A.3 What a header still costs without derivation

Every distinct header builds its own constant tables and extension states. `import Lean` plus one small module,
`Lean` already loaded: 466-681 ms and +107 MB; the module files cost nothing more.

## B. Where `finalizeImport` goes, and images

### B.1 Breakdown for `import Lean` (`build/b1`)

Tables only (constants, module index, entry arrays): 167 ms, 25.7 MB. Full: 428 ms, 86 MB. `addImportedFn`s:
234 ms, of which specCacheExt 106, simpExtension 60.5, instanceExtension 21.6, parserExtension 20.7, grindExt
8.2 ms. As a compacted region the whole environment is 71.4 MB: module index 24.2, constant table 10.3, simp
11.5, parser 10.6, header 2.2 MB.

### B.2 Images

An image is the environment after a header written with `CompactedRegion.save (allowClosures := true)`, with the
mapped static module files as dependencies, and mapped back with `CompactedRegion.read`.

| | Time | Private memory | Notes |
|---|---|---|---|
| Stock CLI, plain import | 0.850 s | peak RSS 1,551 MB | |
| Stock CLI, `--incr-header-save` | 2.9 s | peak RSS 1,882 MB | file 74,962,022 bytes |
| Stock CLI, `--incr-load` | 0.183 s | peak RSS 578 MB | |
| In process, import | 250-310 ms mapping + 508-535 ms | +93 MB | |
| In process, write image | 2.3-2.9 s | | 71.4 MB |
| In process, load image, new process | 240-340 ms mapping + 9-11 ms | +16.6 MB | 9.5 MB of it written image pages |
| Same, both processes without address randomisation | same | +8.1 MB | 0 written image pages |

(`img header DIR sync Lean` twice; last row through `python3 cases/noaslr.py`.) Five import sets from images in
one process: 420, 19, 25, 56, 19 ms, 97 MB private in total. Resident set after loading from the image 630-640 MB
against 1,690 MB after importing: the image does not touch most module pages.

What had to be solved to use images in process:
- More than one image. Stock names every snapshot `_snap`; the name decides the address, so a second image is
  copied to the heap (`build/b3`: 138 ms and +50.9 MB against 9 ms and +10.1 MB). Images here get a name of
  their own (`_lfimg_<pid.clock.counter>`).
- Dependencies. The reader takes its fast path only if the image and every region passed as a dependency sit at
  their own address; one that does not makes it rewrite every pointer, and the image becomes private memory.
  The manifest lists static files that were not at their address when the image was written; they are embedded
  and not passed.
- Initializers. An image holds extension states but not the process-wide side of `initialize` declarations.
  `loadImage` runs `runInitAttrsForModules` for the modules that have them, then compares the extension table
  with the one recorded: an image written under another registration order is rejected ("other extension
  table") and the import is used. Tested with `testlib/LfT/Ext.lean`.
- Closures. Function pointers in an image are stored relative to their library and patched on load when the
  library sits elsewhere, which writes every page that holds a closure (the 9.5 MB above).

An image is code. It holds function addresses and is mapped without any check of its object graph. Accepting one
from another build or another party means running or corrupting arbitrary memory. Conditions checked before one
is used (manifest next to the file): same executable and Lean libraries (path, size, time), same engine
generation, same header and options, same module files (path and file keys under static roots, content elsewhere),
same file size and pairing nonce, same extension table after the initializers ran. The image directory must be
writable by this server only.

Not done for images: writing one for a derived header (it would be a full copy; a small one needs the base
image as a dependency), choosing the image address so that it avoids module files already mapped (see D),
working-set measurements under elaboration, peak memory of a write at Mathlib scale.

## C. Entry point and derivation

### C.1 Entry point

`Leanfast.Image.processHeaderStats` (and `processHeaderCore` without the statistics) take the arguments of
`Lean.Elab.processHeaderCore` plus `searchPath?` and `staticRoots?`. Order: state already in this process, valid
image, derivation, sharing import (then the image is written per `Config.save`; no image directory, no images).
Each call runs on a dedicated thread; what runs at the same time is in C.5. Settings: `Image.configure` or the
environment variables listed at `ensureConfigured`. The engine uses it since commit d12baf0.

`Stats` fields the engine should act on: `foreignInits` and `mutableInits`, `newInits` (the call ran
initializers), `derive.verify`. For diagnosis: `waitMs` (time behind other headers' full imports), `copied`,
`copiedBytes`, `copiedFiles` (module files of this header that are not mapped at their own address and are
therefore private memory; the second version of a module name is always one). The engine forwards only three
fields; `LEANFAST_IMPORT_LOG=FILE` appends one JSON line with all of them per header state obtained.

Two more functions for the engine (section E): `padExtensions` and `foreignRegistrations`.

### C.2 Derivation (`Config.derive`, default on)

Target: a header whose module list is a loaded header's list plus modules at the end. Detected by a fingerprint
per prefix (names, effective import flags, file identities), then confirmed module by module: same flags, same
part counts, the same mapped data by address. The base is the loaded header with the longest such prefix, as
long as at most a quarter of the modules are appended.

- Constant table and module-index table: the base's hash maps with the new constants inserted. The bucket array
  is copied once, the chains are shared. Stock sizes the table for the total, so when the total crosses a
  power-of-two boundary the table is built in full, to keep the same bucket count and iteration order.
- Header: built as stock builds it.
- Extensions, in stock order, on the environment as built so far: no entries from the appended modules, keep the
  base's state; otherwise `addImportedFn` on all entries. Non-persistent extensions get a fresh initial state.
- `importedEntries` arrays extended by empty slots are cached per base and shared by all states derived from it.
- Not derived (full import): a constant is defined twice, a `module` header, the extension table changes during
  the derivation (outside the import turn). Appended modules with `initialize` declarations were refused too;
  since section H they are derived, in the import turn when their initializers have not run yet.

`Config.autoBase` (default on): when no loaded header is a prefix, the imports of the first module from a mutable
root (or the header without its last import) are imported once as a header of their own, and the target is
derived from that.

Measured, `import Lean` loaded, two runs each (`img seq - off cases/rich_use.lean @Lean ovPlain@LfT.Plain
ov1@LfT.Stmt ov3@LfT.Stmt ovRich@LfT.Rich ovPlain@Lean,LfT.Plain`, with and without `LEANFAST_DERIVE_SCOPED=1`):

| Statement module | Default rule | With `continueScoped` | Full import |
|---|---|---|---|
| Propositions and theorems (`Plain`) | 37-85 ms; 187 kept, 8 rerun in < 20 us | same | 466-681 ms |
| With a `structure` (`Stmt`) | 180-300 ms; simp, instances, grind rebuilt (118-150 ms) | 68-126 ms | |
| Structure, instance, simp lemma, notation, macro (`Rich`) | 340-560 ms; 38 rerun | 117-151 ms; 5 continued in 7-11 ms | |
| Heap, five derived headers together | 190 MB (38 each) | 121 MB (24 each) | 107 MB each |

The plain case costs 16-18 MB, nearly all of it the two copied bucket arrays. Through the engine
(`tests/test_headers_memory.py` with `LF_ENGINE` built from this tree): `import Lean` + small module, first check,
66 ms and +48 MB including the per-base cache, source "derived", output identical to stock.

`Config.continueScoped` (on since d481348; `LEANFAST_DERIVE_SCOPED=0` turns it off): a scoped extension (simp sets, instances, notations, macros) with new entries
continues from the base's state over the new entries only. That equals the full run when the extension's
`finalizeImport` is the identity; this is tested per extension: it must return its argument itself for a fresh
initial state, for the base's state and for the result (the core extensions that are not the identity switch a
staged map and return another object). An extension that fails the test is rerun in full.

Later additions:
- A header with the same module list as a loaded one (another import line, other options) is derived with
  nothing appended: only the header record differs (5-125 ms instead of a second full import).
- Base candidates when nothing loaded is a prefix: everything but the last module when that is the only module
  from a mutable root (statement modules on one library then share the base), the imports of the first module
  from a mutable root, the header without its last import.
- Stock leaves the IR view of a state without slots for the extensions that initializers registered during its
  import. Their entries are collected from the base's modules once per base and shared (c2d9c9a); before, every
  derived state collected them again (D.0 has the numbers).
- A derivation does not set `Lean.initializing` (it runs no initializer and registers nothing).

### C.3 Exactness check (`Config.verify`)

Imports the header in full as well and compares: both constant tables entry by entry in iteration order with
bucket counts, the header, and each extension state (three views) as object graphs, by writing both as compacted
regions against the mapped module files and comparing the bytes. Mismatches are named per extension in
`Stats.derive.verify`, counted in `verifyFailuresRef`, and the full import is returned.

Results: equal in every case above; with `LEANFAST_DERIVE_REBUILD=1` (tables built in full); after another
import set had registered an extension; through the engine (`tests/test_leanpath.py` 8/8, `tests/difftest.py
tests/scen/*.txt` 31/31 with verify on). Two full imports of one header compare equal (`build/d1 build/tmp`),
once four bytes of padding in closure objects, which the runtime never writes, are zeroed.

Not usable with a base that has interpreted modules (Mathlib on the Mac): the interpreter's closures hold the
environment they were created with, so a kept state and a freshly imported one differ in those captured
environments only. The check then reports six extensions as different (attributes, macros, term and command
elaborators, unexpanders, simprocs: `img seq` with `testlib`'s interpreted library) and serialises a whole
environment for each: 45-72 s and 1.6 GB at `import Lean` scale. The kept states are equivalent in behaviour
(the captured environment is used to look up code of base modules), but that is an argument, not a check. A
check that compares modulo captured environments is not written. Until it is, verify is for native bases only;
`exp/import/sample.py` runs it over a list of headers and reports per header source, time, private memory,
result and what differed.

Limits of the check: it does not see a mutable reference inside a kept state (shared with the base from then on;
none is known in core's persistent extensions); a state that cannot be written (external object) is reported
"not comparable"; equal closures with different padding garbage may be merged differently by the compactor and
then show as a false mismatch (not observed). Cost at this scale: 5-15 s and about 0.5 GB heap high-water mark.

### C.4 What derivation cannot do

`import S` where `S` imports only part of Mathlib cannot come from an `import Mathlib` state: other module list,
other indices, and more instances and simp lemmas than stock would see. It comes from the state of `S`'s own
import list (auto base). A header that names the statement module before another large import has it in the
middle of the module list and is imported in full.

### C.5 What runs at the same time

Up to f0916fe every request ran start to end in one queue. Now, per request, on its own thread:

| Step | Concurrent? |
|---|---|
| Walk over the header's modules when all files of static roots are mapped | Yes. Hashing and mapping of files from mutable roots included; one read per content (claims). |
| Walk that has to map files of static roots | One at a time (`walkTail`). Side by side they hand every file from the mapping thread to the waiting ones: 4 walks over 6,500 unmapped modules took 5.6 s each against 0.6 s alone. |
| Answer for a header this process holds | Yes: 19-95 ms, almost all of it the walk. |
| Derivation from a loaded base | Yes. Two requests for one identity share one derivation. |
| Full import, image load | One at a time (`importTail`): initializers and Lean's importing flag are process-wide. |
| Base for a header that has none loaded | Imported inside the turn; the derivation runs outside it. |

Measured with `img par` (rounds of concurrent requests): at `import Lean` scale five cold requests (four
statement headers and `import Lean`) are answered in 1.14 s, the second round in 19-35 ms; D.0 has the large
library. Still queued behind each other: headers that each need a full import of their own (a mutable module
with `initialize`, or a module list that is not a loaded list plus a tail).

`LEANFAST_READ_AHEAD=1` maps a plain header's files from task-pool threads ahead of the walk. Off by default:
it made the walk slower here (669 -> 975 ms, median of 6 alternating runs, 4 busy cores). Not measured on the Mac.

## D. Estimates for Mathlib and macOS

### D.0 Measured on a synthetic library of Mathlib's shape

`biglib/build.sh build/big4000 4000 178 40`: 4,000 `module` files on `Init` (5 output files each), 178 plain
files on `Lean` that stay interpreted (each with an `initialize`d extension, an attribute, a simp set, an
option, a macro, an elaborator, a simproc), one umbrella module, four versions of a statement module under one
name in overlay directories. With core: 6,501 modules, 596k constants, 953 MB of its own, 534 extensions
registered by initializers. Reached through a path of the form `.lake/packages/*/.lake/build/lib/lean`, so
the engine treats it as static. Times vary by about 20% with the load of the container.

| Case | Command | Result |
|---|---|---|
| Cold `import Big`, stock | `lean t.lean` (3 runs) | 3.05-3.26 s |
| Cold `import Big`, engine | `lfengine check - t.lean` (3 runs) | 3.34-3.56 s; header 3.1-3.4 s = walk 0.51-0.68 s + `finalizeImport` 2.5-2.7 s; +246 MB |
| Statement header on the loaded base | `img seq - off /dev/null R@Big ov0:R@BigStmt.S ...` | 89-158 ms derivation (140-300 ms with the walk), +32-71 MB of process growth (four headers: 49, 71, 40, 32; a state itself takes 37 MB, F.2); before c2d9c9a 308-393 ms, +104-140 MB |
| Same header again | same | 44-51 ms, +0 |
| Four cold statement headers at once | `img par - off ov0:R@BigStmt.S ... ov3:R@BigStmt.S` | 4.1-4.5 s for all four (one base import); 7.9-10.0 s before the walk queue |
| The same four again, plus `import Big` | second round of the same command | 44-91 ms each; `import Big` derived with nothing appended in 90-104 ms |

What a derived state still costs is the copy of the bucket arrays of the two constant tables: 24-28 ms and
26 MB here. The cold walk is four system calls per file on the files stock opens too, so the cold import is at
stock's cost and not below it.

Reported by the lead from the Mac (not run by me), engine at 1bd30f6: `import Mathlib` cold 5.1 s (walk 2.9 s,
`finalizeImport` 2.2 s; 10,498 modules, 166 modules with initializers); derived statement header 166 ms (walk
41 ms, derivation 96 ms, 15 extensions rerun, 319 kept).

### D.1 Estimates (none measured)

Inputs: 8,312 modules x 5 files, 6 GB, 718k constants, stock import 3.1 s and about 0.9 GB private (from the
lead). Ratios to `import Lean`: constants 3.5x, files 3.2x, private import memory 8-10x.

| Quantity | Estimate | Basis |
|---|---|---|
| Distinct header, sharing import, no derivation | 1.5-2.5 s, 0.7-0.9 GB | stock figures minus file mapping |
| Derived header, plain statement module | 0.1-0.3 s, 25-35 MB | bucket arrays 8.4 + 8.4-16.8 MB, entry arrays |
| Derived, module with a structure, default rule | plus the simp, instance and grind rebuilds | unknown; measure with `Stats.derive.rerun` |
| Per-base cache, once | 40-80 MB | extensions x modules x 8 bytes x 2 views |
| Image per import set | 0.3-0.7 GB on SSD, 10-25 s to write | 71 MB x 3.5 to 10 |
| Image load | mapping time of the module files + 30-100 ms | page faults and initializers |
| Private memory per loaded image | 40-90 MB; 10-20 MB with fixed load addresses | 13% of the image holds closures |
| Verify, per derived header | 1-2 min, several GB transient | full import plus compaction |

How many import sets fit in 14 GB, with 4-5 GB of that as resident module pages (shared, evictable): stock in one
process 1-2; sharing import about 10; derivation from one base a few hundred plain statement modules, a few
dozen if each rebuilds the simp set; images are bounded by SSD and by the pages touched, not by private memory.

What the host should do before and around the Lean runtime:
1. Start the engine with address randomisation off (`_POSIX_SPAWN_DISABLE_ASLR` when spawning on macOS,
   `personality(ADDR_NO_RANDOMIZE)` on Linux). Then closures need no patching and images stay shared. With 16 KB
   pages each patched closure costs a 16 KB page, so on Apple Silicon the 13% can become much more.
2. Import the largest static set first, before the heap grows. Module files ask for hashed addresses over the
   whole 47-bit space; a file whose range is taken is copied to the heap and every region that depends on it,
   an image included, is rewritten. Linux here: 0 of 11,610 files displaced.
3. No reservation by mapping is possible: the runtime maps without replacing. Addresses can be chosen instead,
   since the address is `hash(name)` modulo 0x7f0000000000 rounded to 64 KB: pick the image name so that its
   range is free of every mapped module file and image. Needed at Mathlib scale: 41,560 files spread over
   127 TiB give a 0.5 GB image about a 15% chance to cover the address of some module file. Not built.
4. Two static files can want overlapping ranges (about one expected pair among 41,560 files of 150 KB). Not
   checked on the real files; a tool reading the address from each file header would settle it.
5. Linux only: `vm.max_map_count` (65,530 by default) is close to 41,560 files plus heap segments.

## E. Process-wide state that initializers write (4.33.1)

One process per file in stock; here many import sets share these. Found with
`grep -rn "builtin_initialize.*IO.Ref" src/Lean` (73 references) and by reading the registration functions.
"Visible" means: a file that does not import the registering module behaves differently from stock.

| Table | Written by | Visible to a file that does not import the module |
|---|---|---|
| `lintersRef`, `moduleLintersRef` | `addLinter` | Yes. Linters run on every command of every file; default-on ones add warnings. Shown with `testlib`. |
| `optionDeclsRef` | `register_option`, `registerOption`, `registerTraceClass` | Yes. `set_option` is accepted where stock says "Unknown option". Shown. |
| `attributeMapRef` | `registerBuiltinAttribute` and what uses it: tag, parametric and enum attributes, `register_simp_attr`, `register_label_attr` | Yes. New environments copy the map, so `@[attr]` is accepted where stock reports an unknown attribute. |
| `simpExtensionMapRef`, `simprocExtensionMapRef`, `symSimpExtensionMapRef`, `labelExtensionMapRef`, grind `extensionMapRef` | simp, simproc, label and grind attribute registration | Yes. `simp [name]`, `simp only [name]` resolve the set (empty) instead of failing. |
| `derivingHandlersRef`, `derivableRef` | `registerDerivingHandler` | Yes. `deriving X` works where stock has no handler. Reproduced: accepted here (exit 0), rejected by stock (exit 1). |
| `reservedNamePredicatesRef`, `reservedNameActionsRef` | `registerReservedNamePredicate`, `registerReservedNameAction` | Yes. Names of that shape resolve, are realized, or are refused as declarations. |
| `envExtensionsRef`, `persistentEnvExtensionsRef`, `scopedEnvExtensionsRef` | every `register...EnvExtension` | Indirectly. Every later environment has the slot with an empty state; that is what makes the rows above work without an error. Also decides whether an image fits. |
| `parserAliasesRef` and its two companions, `formatterAliasesRef`, `parenthesizerAliasesRef`, `parserAttributeHooks` | `register_parser_alias`, `registerParserAttributeHook` | Only to files that declare syntax using the alias. |
| `getEqnsFnsRef`, `getUnfoldEqnFnsRef` | `registerGetEqnsFn`, `registerGetUnfoldEqnFn` | Yes, in a state older than the function's extension: asked for every definition that is unfolded, it reads its extension and Lean prints a panic into the output. Reproduced; cured by `padExtensions`. |
| `inheritedTraceOptions` | `registerTraceClass (inherited := true)` | Only with trace options set. |
| `internalExceptionsRef` | `registerInternalExceptionId` | No (ids only). |
| `attributeImplBuilderTableRef` | `registerAttributeImplBuilder` | No, unless imported entries name the builder. |
| grind `solverExtensionsRef`, `symExtensionsRef` | solver and Sym extension registration | Possibly inside `grind`. |
| Builtin tables (token table, syntax kinds, parser categories, builtin simprocs, propagators, doc strings, declaration ranges, unused-variable ignore functions, missing-docs handlers, doc roles, incremental elaborators) | `builtin_initialize` and `builtin_*` attributes | No: compiled code only, run at start-up in stock too. Interpreted modules do not write them. |
| Values of `initialize` declarations themselves (references, caches) | each module's initializer, once per process and module name | Yes, between any two checks, even under one header: a cache or counter filled by one check is there for the next. |
| `interpretedModInits`, importing and initializer flags | the import itself | `Lean.initializing` is true for every thread while a full import runs (not during a derivation). See below. |
| `exact?` / `apply?` index, star lemmas, `rw?` index, symbol frequencies, sine-qua-non triggers | first use by any file | Yes, and not through initializers: see below. |

Consequences. Filtering is not possible from outside: these are plain references read all over the elaborator.
Either group import sets by process, or accept the differences for files that would be rejected by stock anyway
(unknown option, attribute, simp set, deriving handler) and decline on linters. `Stats.foreignInits` counts the
modules with interpreted initializers that ran in the process and are not imported by the header at hand.

Statement modules: none of this arises if they have no `initialize` declarations. To confirm on the Mac, on
sources: `grep -rlE '^\s*(builtin_)?initialize\b|^\s*register_(option|simp_attr|label_attr|linter_set|builtin_option)\b|declare_aesop_rule_sets|@\[init\b' <statement sources>`;
at run time: `Stats.mutableInits` is the number of modules from mutable roots with initializer entries in their
`.olean`, and a header is not derived when an appended module has any.

### Counts for Mathlib and its dependencies at the 4.33.1 pin

`grep` over the sources of Mathlib, Batteries, Aesop, Qq, Plausible, ImportGraph, LeanSearchClient and
ProofWidgets (not a run): 224 `initialize` lines in 128 files; 37 `addLinter`; 35 `registerBuiltinAttribute`
plus the tag and parametric attributes; 130 `register_option` and 65 `registerTraceClass`; 21
`register_simp_attr`; 1 label attribute; 10 `registerDerivingHandler` (Fintype, Functor, LawfulFunctor,
Traversable, LawfulTraversable, Encodable, Countable, SelectInsertParamsClass, Arbitrary, Shrinkable); 1
`registerGetEqnsFn` (Mathlib.Tactic.Eqns); 2 parser aliases (superscript, subscript); no reserved-name
predicate or action.

### What Image offers the engine for this (2df3442)

`exp/import/foreign_repro.py` shows both differences against stock on the engine as of c997e0c.

- `padExtensions env`: a state has slots only for the extensions registered when it was built, and
  `EnvExtension.getState` panics beyond them. The result has a slot for every extension registered since, in the
  state an import gives an extension no module has entries for; it is `env` itself when nothing is missing.
  States that Image answers from memory are padded. The engine's own kept header states are not: the engine has
  to call it when it takes one for a check. (`img pad`: panic on the state as built, none on the padded one,
  messages as stock.)
- `foreignRegistrations modules`: deriving-handler classes, parser aliases, and counts of equations functions
  and reserved-name hooks that interpreted initializers registered in an import that also initialized a module
  outside `modules`. These tables do not say which module an entry comes from, so an import counts as a whole.

### `Lean.initializing` while another check elaborates

`withImporting` sets the flag for the whole process during a full import. Functions that refuse to run unless
it is set (4.33.1): `registerBuiltinAttribute`, `registerEnvExtension`, `registerOption`,
`registerDerivingHandler`, `registerDerivableClass`, `registerReservedNamePredicate`,
`registerReservedNameAction`, `registerGetEqnsFn`, `registerGetUnfoldEqnFn`, parser alias registration,
`registerBuiltinSimprocCore`, `registerBuiltinCbvSimproc`, the grind propagator and solver-extension
registrations, `registerSymExtension`, and the language server's handler registrations.

What a concurrently elaborating file could do in that window that stock refuses: call one of these from code it
runs at elaboration time (`#eval`, `run_cmd`, an `elab` it defines), and so register something process-wide.
Stock answers "failed to register ..., can only be registered during initialization". A file has to aim for it.
I know of no tactic or command in core or Mathlib that registers outside an initializer, but I have not
searched for one systematically.

Closing the window: derivations no longer set the flag, so it is limited to full imports (one per distinct
static base in normal operation). Closing it completely means that no check elaborates during a full import,
which is the engine's scheduling: full imports are announced by `Stats.newInits` only after the fact, so the
engine would have to hold other checks while a header is not yet known. The alternative, declining files that
can reach a registration function, needs a list of such files that I do not have.

### The library-search indexes

`LibrarySearch.ext`, `starLemmasExt`, `Rewrites.ext`, `symbolFrequencyMapRef`, `sineQuaNonTriggersRef` are
process-wide and filled by the first file that uses the tactic, from that file's imports. Shown
(`img seq - off cases/exactq.lean @Lean! ovPlain@LfT.Plain!`): stock answers `exact helper` for a goal closed by
a statement-module lemma; after a file under `import Lean` used `exact?` in the same process, the same goal
gives "`exact?` could not close the goal". With `LF_RESET_INDEXES=1` (the driver calls `setLibraryIndexes {}`
before each step) the answer is stock's. `Image.getLibraryIndexes` / `setLibraryIndexes` let the engine keep one
set of indexes per header identity. That is sound only if no file of another identity elaborates between the
set and the get. Not built: deriving the index of base plus statement module from the base's index.

Under four concurrent checks the two functions guarantee nothing. Each is a sequence of single reads or writes
of six process-wide references, with no isolation between them, and the tactics themselves do
read / build if empty / look up (which changes the lazily built tree) / write back on the same references. Two
checks of different headers that use `exact?` at the same time can each see the other's index, and a
`setLibraryIndexes` can be overwritten by a tactic that was already running. They are usable only when the
checks that can reach these tactics run one at a time, with set before and get after; otherwise such files have
to be declined (the engine does that now) or the indexes keyed inside Lean, which needs a patched Lean.

## F. Header states are released

Commands: `./build.sh img ../../lean/Leanfast/Image.lean Probe.lean Img.lean` (after a change to `Image.lean`,
`touch Probe.lean Img.lean` first: `build.sh` does not follow dependencies), then `churn.py` and
`engine_release.py` as given. Linux container; nothing in this section was run on macOS.

### F.1 Why nothing was freed, and what is built

Every header state was marked persistent (`finalizeImport (leakEnv := true)`, `Runtime.markPersistent` on a
derived state): reference count 0, which the runtime never frees. With `Config.freeable` (default on;
`LEANFAST_FREEABLE=0` for the old behaviour) a state is marked shared between threads instead
(`Runtime.markMultiThreaded`) and is freed when its last reference goes. The module data stays in the mapped
files and is not counted either way.

| Call | What it does |
|---|---|
| `Image.states : IO (Array StateInfo)` | Every held state: identity, identity of its base ("" for a full import), estimated bytes, whether process growth was measured for it, modules, states derived from it, age, idle time. `Stats.stateBytes` has the estimate of the state a request made. |
| `Image.release (keep : Array String) (budgetBytes : Nat) (unmap := false) (graceMs := 1000) : IO ReleaseStats` | Drops states, least recently used first, until the estimates of the held ones sum to at most the budget. Never: a state in `keep`; a state that a remaining state was derived from, or that a derivation in flight uses; one handed out in the last `graceMs` (its check may not be among the caller's running checks yet). Takes them out of this module's tables (`heapRef`, `basesRef` with the per-base entry arrays). Reports what was freed and what stays, per state, the module files of mutable roots no held state uses, and private memory before and after. |
| `Image.privateBytes`, `Image.setMemoryProbe` | Private memory of the process: the probe if the host installs one, else `RssAnon` from `/proc`, else the macOS physical footprint (`proc_pid_rusage`; written for macOS, never run there). Sizes a full import and fills `ReleaseStats.privateBefore/After`. |

A release runs on a thread of its own beside header requests (one release at a time), and ends with
`mi_collect(true)` on that thread. "Used" for the order means handed out, answered from memory, or derived from.

`unmap := true` also unmaps the module files from mutable roots that no held state uses (the versions of
statement modules) and takes them out of the module cache. It waits for the requests in flight, holds new ones
meanwhile, empties the library-search indexes, and leaves the file of any module with `initialize`
declarations. The caller has to know that nothing in the process still points into such a file: no running
check on a released state, no kept file state or result of one, no cache of an interpreted library. A stray
pointer is a crash, so it is off by default. Without it those files stay mapped and cached: 41 KB per version
of the test statement module, reported as `unusedFiles` / `unusedFileBytes`.

### F.2 The size estimate

Process growth while a state is made does not measure a derived state: the marking pass needs a work list as
large as the tables (24 MB at `import Lean`), freed memory is reused, and other threads allocate meanwhile.

- Derived state: its two bucket arrays (8 bytes per bucket), the entry arrays of rerun extensions, and
  120 bytes per small allocation of the deriving thread (`IO.getNumHeartbeats`). The 120 is fitted to what a
  derived state was seen to cost at the two sizes below.
- Full import: bucket arrays plus 400 bytes per constant; the growth of the process during the import when
  that is more, capped at four times the computed figure (checks that run meanwhile grow the process too).
  `import Lean`: 90 MB computed, 84 MB grown. `import Big`: 251 MB computed, 266-276 MB grown.
- Not counted: the per-base entry arrays made by the first derivation (8 MB at `import Lean`), what
  elaboration later forces inside a state, and what the allocators keep (F.3).

| Library | States | Estimate | Private memory of the process (not states: 31 MB of it, 174 MB at the large size) |
|---|---|---|---|
| `import Lean` + 12 statement headers | 13 | 295-296 MB | 329-335 MB |
| after release to 150 MB | 4 | 141-142 MB | 170-174 MB |
| `import Big` (6,501 modules) + 40 statement headers | 41 | 1,748-1,755 MB | 1,718-1,768 MB |
| after release to 400 MB | 4 | 363-365 MB | 408-415 MB |

(`MALLOC_MMAP_THRESHOLD_=1048576 churn.py --base Lean --count 12 --rounds 4 --budget-mb 150` and
`... churn.py --base Big --root R --count 40 --rounds 4 --budget-mb 400`, R = big4000's library directory.)
Per derived state: 17 MB at `import Lean`, 37 MB at 6,501 modules.

The figure for a full import is the weak one. Releasing everything shows what a base really took: `import
Lean` 90 MB; `import Big` about 130 MB as a state, and 160 MB more that stays with the process when no state
is left (174 MB against 16 MB at start; 31 MB after `import Lean`): presumably the module cache for 32,505
files and what the library's interpreted initializers made. The growth during the first import counts both, so the first
base of a library is estimated high. Per constant a state takes 435 bytes for core and 220 for the synthetic
library; by the lead's figures for stock (0.9 GB private, 718k constants) Mathlib would take about 1,250. So
where process memory cannot be read, a Mathlib-scale full import is estimated about three times too low.

### F.3 Does the memory go back to the system

Linux, measured. Each round: all headers four at a time, `Image.release`, a collect on the test's own threads
(as the engine's `sweepHeaps` does), 300 ms, then `Anonymous` of `/proc/self/smaps_rollup`; then the first
header again and a proof checked on it. `churn.py` exits 1 when the last round is more than 10% + 16 MB above
the first or a proof fails.

| Run (`churn.py ...`) | Held, before release | After release, per round |
|---|---|---|
| `--base Lean --count 12 --rounds 4 --budget-mb 150` | 497-524 MB | 335-369 MB (several runs; within a run +-4 MB) |
| same with `MALLOC_MMAP_THRESHOLD_=1048576` | 329-335 MB | 172, 170, 173, 174 MB |
| `--base Big --root R --count 40 --rounds 4 --budget-mb 400` | 2,000-2,050 MB | 700, 695, 702, 695 MB; 1.30-1.35 GB given back per round in 1.3-1.5 s |
| same with `MALLOC_MMAP_THRESHOLD_=1048576` | 1,718-1,768 MB | 415, 414, 408, 414 MB |
| `--base Lean ... --budget-mb 0` (everything) | 475-486 MB | 174, 176, 176, 175 MB |
| `--base Lean ... --budget-mb 0 --unmap` | 501-512 MB | 29, 31, 31, 31 MB |
| `--base Big ... --rounds 3 --budget-mb 0 --unmap`, with the setting | 1,768-1,934 MB | 174, 175, 176 MB (the base is imported again every round) |
| `--base Lean ... --budget-mb 0 --unmap --beside` (a release beside every four requests) | | 77, 79, 55, 31 MB; no crash, proofs right |
| `--base Big ... --rounds 3 --budget-mb 400 --beside` | | 727, 720, 717 MB |
| `LEANFAST_FREEABLE=0`, `--base Lean ... --budget-mb 150` | 477-486 MB | 473, 474, 474 MB: nothing can be released |

So: flat over the rounds in every run, and the freed states do go back. Three things decide how much:

1. Who frees. Memory is freed on the thread that drops the last reference, and mimalloc gives a thread's freed
   pages back only when that thread allocates again or collects; a thread that has ended leaves them committed
   until some thread collects. Before the collect was added, the same runs stayed at their high-water mark
   (494-534 MB and 1,911-1,937 MB after release). `Image.release` collects on its own thread; what other threads
   free needs their collect (the engine's `sweepHeaps`). Alternative without code: `MIMALLOC_PURGE_DELAY=0` in
   the environment (measured before the collect existed: 734-735 MB after release at the large size).
2. glibc. The runtime's C++ side uses the C library's allocator, and the marking pass's work list (24 MB at
   `import Lean`, grown by doubling) ends in the arena of the thread that marked; glibc raises its own
   thresholds after the first such block and then keeps 24 MB per arena: eight mappings of 24.0 MB each were
   what was left after everything else had been released (`CHURN_MAPS=1`). It is bounded by the number of
   arenas, not growing, and it was there with persistent states too. `MALLOC_MMAP_THRESHOLD_=1048576` in the
   engine's environment avoids it (rows above): 165-290 MB less at any time. Linux only.
3. Statement-module files copied to the heap (a second version of a module name cannot have the first one's
   address) pin glibc arenas until they are freed, which only `unmap` does: 175 against 31 MB above.

macOS: not measured. The collect is the same code; the footprint before and after a release is in
`ReleaseStats.privateBefore/After` (read through `proc_pid_rusage`, which is itself untested), so the first
release on the Mac answers it. By the header of `embed/shim/lf_purge_macos.c` (6b85a11, not mine) the
allocator's decommit does not lower the macOS footprint by itself, so a release is expected to show there only
with that interposer loaded. Point 2 does not apply there; whether the system allocator keeps the work list
is not known. mimalloc's own count of committed bytes is no substitute: on Linux it wrapped around after
forced collects (17,592,186,044,030 MB).

Cost of freeable states for checks: none measurable. `LEANFAST_FREEABLE=0|1 lfengine check -
tests/elab/grind_indexmap.lean` (lean4 test, 3 alternating runs, user CPU): 13.8-15.1 s against 13.5-14.5 s;
`binop_binrel_perf_issue.lean`: 1.80-1.89 s against 1.84-1.92 s.

### F.4 What the engine has to drop as well

`engine_release.py --count 12 --rounds 3` builds a copy of the engine with one more `serve` request (calls
`Image.release`, then `sweepHeapsNow`), checks 12 files that each import another version of a statement module
on `import Lean`, and lets go in steps. With `MALLOC_MMAP_THRESHOLD_=1048576` / without:

| Step | Private memory |
|---|---|
| engine started | 15 MB |
| 12 files checked (13 header states, 296 MB estimated) | 340 / 485 MB |
| `Image.release` alone | 311 / 454 MB: only what the base does not share with the derived states goes |
| and `Engine.headers`, `Engine.fronts` emptied | 311 / 454 MB |
| and `Engine.states` emptied, sweep | 35 / 180 MB |
| three rounds of the same (files again, then all three) | 36, 37, 37 / 204, 204, 227 MB; every output as first checked, the first as stock's |

With `--unmap` (4 rounds, 12 statement files unmapped each time): 35-36 MB after every round with the
setting, 59-83 MB without; no crash.

For the memory of a released header state to return, the engine drops, for that identity
(`Image.Stats.identity`, the key of `Engine.headers`):

1. its `Engine.headers` entry (`HeaderEntry.state`), the `Engine.fronts` entries whose value is that identity,
   and its `Engine.foreign` entry (small);
2. every `Engine.states` entry built on that header: each `StateEntry.state` holds the header's tables, and
   the table above shows the memory does not move until they go. `StateEntry` does not say which header it was
   built on; the engine needs that link to drop only those (today `trimStates 0` drops all);
3. nothing else, once no check on that header runs: the identities of running checks go in `keep`.

Order: the engine's entries first, then `Image.release` (the states are then freed on its thread, which
collects), then `sweepHeaps` for what check threads freed. A state the engine still holds after a release is
alive but no longer known to this module: it is in no later estimate, and the next request for that header
makes a second copy.

## G. Not done, not verified

- Nothing by me on the Mac or with Mathlib: all of D.1, and whether Mathlib's extensions satisfy the two
  assumptions of derivation (state depends on own entries only; scoped `finalizeImport` identity). `verify`
  exists for this but is not usable with interpreted bases (C.3); the rewrite that compares modulo captured
  environments is not done.
- The engine does not call `padExtensions` or `foreignRegistrations` yet; `foreign_repro.py` shows 2 of 4
  checks different from stock until it does.
- `LEANFAST_READ_AHEAD` on macOS; `sample.py`'s macOS path (memory through `mac/realcheck.py`'s helper).
- Headers that each need their own full import still queue (C.5).
- Images: see the end of B.2. Images and derivation are not combined beyond using an image as a base.
- Release (section F): nothing measured on macOS; the engine does not call `Image.release` yet and has no
  link from a file state to its header; `unmap` was run under the test tool and the patched engine only, never
  with checks running on other headers meanwhile; images are not released (never unmapped).
- The size of a full import (F.2): 400 bytes per constant fits core; Mathlib is expected to take about three
  times that, which only the measured growth corrects, and on macOS that reading is untested.
- Address collisions among static files, and the choice of image addresses (D.3, D.4).
- `continueScoped` is tested on three modules only.

## H. A package with initializers on top of the base (FormalConjectures on Mathlib)

On the Mac (lead's log, replay test 5, Mathlib base loaded): `import FormalConjectures.ErdosProblems.«1013»`
(11,295 modules, 12 with interpreted `initialize`) took a full import, 2,185 ms, and `«243»`, which differs in
the last module only, a full import again, 1,724 ms.

### H.1 Why they were not derived (code at 6a90823)

The closure is Mathlib's 10,498 modules in Mathlib's own order plus 797 more: `FormalConjecturesUtil`, which
every problem file imports, starts with `public import Mathlib`, and the walk is a post-order. So the Mathlib
state is found as base (`findBase`; 797 appended is within `maxAppended` = 2,823). The derivation is refused by
this rule in `deriveEnv`:

```
  -- their initializers may register extensions and attributes in the middle of `finalizeImport`
  let hasInit (d : ModuleData) : Bool := d.entries.any fun (n, es) => n == `Lean.regularInitAttr && !es.isEmpty
  if newData.any hasInit || newIr.any hasInit then
    return .error "an appended module has `initialize` declarations"
```

`obtain` then sets `tryDerive := false`, so the import turn imports in full (`loadInTurn`); `inImportTurn`
tries its base candidates only when no base is a prefix at all. The full import of `«1013»` is registered as a
base (`finish` -> `registerBase`), but a base is only used as a prefix (`findBase`, `isPrefixOf`) and `«243»`'s
last module is another one, so the only prefix is Mathlib again, refused again. The candidate "everything but
the last module" (`baseCandidates`) exists only for a last module from a mutable root that is the only module of
its root. Not the reason: the size of the difference, a statement-only rule (there is none), a missing
registration. The log line of such an import says so: `miss` = "not derived: an appended module has
`initialize` declarations" (reproduced on the stand-in below, same text).

### H.2 What is built

1. Derivation over modules with initializers. `deriveEnv` follows stock's `finalizePersistentExtensions`
   loop: the extension table is read again every round; at `regularInitAttr` the appended modules'
   initializers run, at the point where stock runs them; when the table grew, the private view gets slots
   (`ensureExtensionsArraySize`), the new extensions get their entries from all modules (`setImportedEntries`
   from the given index), `updateEnvAttributes` runs, and the new extensions are processed in the same pass
   (stock's own private functions, through `private_decl%`). Initializers that have not run yet in this
   process run only in the import turn with Lean's importing flag set (`deriveState` takes the turn, inside
   `withInitBatch` and `withImporting`, as `importFresh` does); when all of them ran before, nothing is called
   and the derivation runs beside other requests as before. After the initializers' round
   `updateEnvAttributes` always runs: a kept base attribute table lacks what those modules registered when they
   ran in an earlier import. The modules are added to `initModulesRef`, so `foreignInits` counts them for
   other headers exactly as after a full import.
2. The base of a package (`familyOf`, under `Config.autoBase`). When the best loaded base is a prefix but more
   than 8 modules are appended, and the header's last import is the closure's last module (imported in full,
   imported by no other module), the state of "the header with that module replaced by its imports" is made
   first (derived from the loaded base, or found loaded), registered as a base, and the header is derived from
   it with one module appended. Every sibling (another problem file on the same umbrella) then finds it as its
   longest prefix. Without any loaded prefix, the same happens once a sibling's state is loaded (`Base.parentFp`),
   so a header seen once (`import Mathlib` itself) never pays for a second state. The extra state is an
   ordinary held state: listed by `Image.states` with the loaded base as its `base`, estimated in
   `Stats.stateBytes`, and released by `Image.release` after the states derived from it (the existing rule).
3. A bug that only showed with 1. `mainOnly` extensions are read from the private base of an environment,
   `sync` access goes to the checked one, and `updateEnvAttributes` writes the private one only. A derivation
   took a kept state from the checked view, so a header derived from a base whose own initializers had
   registered attributes during a derivation said "Unknown attribute". Kept states now come from each view of
   the base (a no-op when the two are the same object, as after a stock import).
4. `Stats`: `holdMs` (marking the state shared between threads: part of `importMs` for a derived state, after
   it for a full import), `baseSource` and `baseDerive` (the package base this request made first and its
   derivation). Changed meaning of `newInits`: it can now be non-zero for source "derived", namely the
   modules whose initializers ran in this derivation or in the derivation of the base it made first; always in
   the import turn, so "not safe next to a running elaboration" holds as before. `foreignInits` is unchanged in
   meaning and counts a derivation's initializers like a full import's.

### H.3 Stand-in and timings

`famlib/build.sh build/fam BIGLIB 400 12 4` (4 min, -P 3) builds a package on `Big` (D.0, 6,501 modules, 178
interpreted initializers): 12 interpreted modules with `initialize` (extension, attribute, simp attribute,
option, macro, elaborator, one linter), 400 plain modules that tag theorems with those attributes, an umbrella
`FamUtil` that imports `Big` first and then all of them, and four problem files `FamP.P<k>` on `FamUtil`.
Header closure 6,915 modules = `Big` + 414. Both reached as `.lake/packages/*` (static); also run with the
package as a mutable root (same results). `cases/fam_use.lean` uses the package's attribute, option, simp set,
elaborator (which reads the extension's imported state), linter and instances, and a `Big` simproc.

`img seq - off cases/fam_use.lean R@Big R@FamP.P0! R@FamP.P1! R@FamP.P2` (R = both roots), one process:

| Step | 6a90823 | this section |
|---|---|---|
| `import Big` | 3.3-3.6 s, full | same |
| `FamP.P0`, first of the package | 2,822-2,874 ms, full import, 12 inits | 839-1,182 ms: package base derived from `Big` (+413) in 513-657 ms in the turn, 12 inits; then +1 in 94-272 ms |
| `FamP.P1` | 2,363-2,370 ms, full import | 201-256 ms, derived from 6,914 + 1 |
| `FamP.P2` | 2,533-2,681 ms, full import | 191-249 ms |
| private memory at the end | 1,152 MB | 525-529 MB |

Through the engine (`difftest.py --files` on `import Big`, `FamP.P0..2`, `FamUtil`, each with `fam_use.lean`'s
body, `LEAN_PATH` = both roots, `LEANFAST_IMPORT_LOG`): before P0 2,418, P1 2,343 ms (full imports, the miss
above); after P0 1,029-1,064 ms (base 607 ms), P1 197-221, P2 206-289, `FamUtil` 131 ms; 10/10 identical to
stock both times. `img states R@Big R@FamP.P0 R@FamP.P1 R@FamP.P2`: five states (the package base listed
with `Big` as base and 3 derived from it), release to 0 frees all five, private memory 518 -> 255 MB. The
package base's estimate is high: 277 MB, where the process grew by about 150 MB for it (the 120 bytes per
heartbeat of F.2 also count what the initializers and the 68 rerun extensions allocate and drop); a high
estimate only makes `release` free earlier.

### H.4 Same behaviour as a full import

- `fam_check.py` (three orders in one process each: base first; no base loaded; umbrella first), messages per
  header against stock `lean` on the same file: all 10 equal, with derivation and with `LEANFAST_DERIVE=0`.
- `LEANFAST_DERIVE_VERIFY=1 img seq ... R@Big R@FamP.P0!` (4 min, 5.0 GB peak): `FamP.P0` from the package
  base differs from the in-process full import only in the four extensions whose states hold interpreter
  closures that capture the environment (unexpanders, simprocs, macros, term elaborators; C.3 explains why
  these differ for every interpreted base). The package base itself differs in those, in the attribute
  table, and in having 753 instead of 789 extension slots in the IR, public and server views. The last is
  stock's own behaviour: a fresh stock import leaves those views without slots for the extensions that its
  initializers register, and the comparison import ran after the initializers had run. The attribute table
  holds closures too; its entries are inserted in stock's order (base, then what the initializers registered),
  which the in-process full import does not reproduce either.
- `tests/difftest.py tests/scen/*.txt` 39/39, `test_headers_memory.py`, `test_leanpath.py`,
  `test_foreign.py` all ok with the engine built from this tree.

### H.5 The 992 ms of a first statement header

Measured with `IMG_BUSY=3:cases/busy.lean img par - off R@Big -- ov0:R@BigStmt.S -- ...` (three threads
elaborate `omega`/`simp` proofs on the `Big` state while each statement header is asked for; two runs each,
four headers per run):

| | Total | Walk | Derivation (`totalUs`) | `holdMs` | Waited |
|---|---|---|---|---|---|
| alone | 189-370 ms | 30-59 | 72-198 | 52-64 | 0 |
| 3 threads elaborating | 216-882 ms | 35-367 | 55-375 | 58-142 | 0 |

Every part slows down in proportion and nothing waits: contention (here four shared cores), not extra work.
The same with full imports running beside it (old code, `img par`: 820 ms, derivation 554 ms, against 104 ms
alone). The work that remains fixed is the derivation itself and `hold` (marking the new state shared visits
both bucket arrays slot by slot; 50-60 ms here). Not settled from the Mac line as quoted: its 992 ms are 630 ms
more than `closureMs + importMs`, and in this code only `waitMs` (a turn: another header's full import, or now
a derivation that runs initializers) and a second request for the same header (it waits for the first one's
derivation and reports its `importMs`) take time outside those two. The full line's `waitMs`, `miss`,
`holdMs` and `derive.totalUs` decide it.

### H.6 Not done, not verified

- Nothing of this section on the Mac or with Mathlib. One short run there: replay test 5 with
  `LEANFAST_IMPORT_LOG`, then for the two FormalConjectures lines: the first should be `source` "derived"
  with `baseSource` "derived", `baseDerive.appended` about 796, `newInits` 12, `derive.appended` 1; the second
  "derived" with `derive.baseModules` 11,294, `derive.appended` 1, `newInits` 0 and `ms` 100-200. A `miss`
  on either says why not. For the slow statement header, read `waitMs`, `holdMs` and `derive.totalUs`.
- The package base is made only when a loaded base is a prefix or a sibling is loaded; a cold first request
  for a problem file still imports in full (and the second makes the package base by a full import).
- Interpreter closures captured by initializers that ran during a derivation hold the derived environment,
  not a full import's (the same argument as C.3; not checked by a comparison).
- The estimate of a package base (H.3) is too high by a factor of about two on the stand-in.

## I. Library-search indexes at warm-up (`exact?`, `apply?`, `rw?`)

### I.1 How 4.33.1 keeps them

Not in the environment: in three process-global refs, filled by the first check that needs them and
never emptied.

    -- Lean/Meta/Tactic/LibrarySearch.lean:161, :182
    private builtin_initialize ext : IO.Ref (Option (LazyDiscrTree (Name × DeclMod))) ← IO.mkRef .none
    private builtin_initialize starLemmasExt : IO.Ref (Option (Array (Name × DeclMod))) ← IO.mkRef .none
    -- Lean/Meta/Tactic/Rewrites.lean:99
    private builtin_initialize ext : IO.Ref (Option (LazyDiscrTree (Name × RwDirection))) ← IO.mkRef .none

The tree is built from the current environment's imported constants (`createImportedEnvironment`, one
task per 6,500 constants), and later lookups refine its nodes in place. `exact?` and `apply?` share one
tree; `rw?` has its own. So in the engine the index is shared between all checks of the process,
whatever their header: today a second check of another header would search the first header's lemmas.
The lazily built frequency tables beside them (`symbolFrequencyMapRef`, `sineQuaNonTriggersRef`) are
global in the same way.

Measured with the engine (`exp/import/libsearch.py`, `top` field, header `import Lean`, two checks
each): `exact?` 1,594 ms then 37 ms; `apply?` 55 then 16 ms (tree already there); `rw?` 1,923 then 27
ms; an `exact?` on `import Init` after them 4 ms, on the wrong (Lean) tree.

### I.2 What is built (Image.lean, "Library-search indexes per header state")

- `primeIndexes identity` builds the header state's trees once, in a dedicated task, with stock's own
  entry functions (`addImport` of both tactics, reached by `private_decl%`), stock's task chunking and
  key handling (`extractKeys` for the star lemmas, `dropKeys` for `rw?`) and the two frequency tables.
  A derived state primes its base first and adds only the appended modules' entries to the base's
  trees (`overlay`): each new root's entries go after the base root's pending ones, or into a new root;
  then the star-keyed tries are evaluated and taken out again (`evalDropped`, `extractKeys`; the set keeps
  the tree before that step for the next derivation) and the `rw?` keys dropped again; the frequency tables
  are the base's plus the appended modules'. Nothing of the base is re-expanded: copied are the array of
  tries (pointers) and the pending entry arrays of base roots that get new entries. Equal to a full
  build: a trie evaluates its entries as a left fold, so base entries then new ones end in the same
  values, children (inserted in the same order, so iterated in the same order) and star child as all at
  once; only trie numbers differ, which no match result shows. The star list is collected in tree order
  from that tree, the same as stock's (base star-root lemmas, new star-root lemmas, base `Eq ?a ?b`, new).
  The symbol-frequency map is equal as a map (sums commute), not necessarily the same tree; the
  sine-qua-non fold is continued, the same. `tests/test_index_overlay.py`: three levels over Init
  (A over Init, B over A, C over B, each set derived from the one below), 30 `exact?`, `apply?` and `rw?`
  files byte-equal to stock; derived sets 0-13 ms. Before (b606296 and earlier): the base's pre-trees
  appended and the whole tree made and expanded again, as costly as a full build (OMAStatements over
  Mathlib: about 3.4 s each on the box).
- Sets are keyed by the state identity without the written import list (`setKey`): `import Mathlib` and
  `import Init` + `import Mathlib` import the same modules in the same order, have the same fingerprint
  and share one set (box r-box1c: built twice, 58 s and 50 s). `tests/test_index_spelling.py`.
- `installIndexes identity` sets the three refs (and the frequency tables) before a check;
  `starLemmasUnchanged` tells after it whether the check added its own star-keyed lemmas;
  `keepIndexes` keeps the refined trees.
- `headerEnv` starts priming in the background for every state it imports, derives or loads from an
  image (`LEANFAST_PRIME_INDEXES`, 1 by default; 0: never ahead, built when a check first needs them),
  so it comes back by itself after a restart. Every state the process holds is queued once after each
  `headerEnv` (also one answered from memory, a base or family state made on the way, and a state mapped
  from an image, which is not in the heap: before, an image state was never primed and a state first made
  as a base was never primed when asked for later, as "memory"). `LEANFAST_PRIME_THREADS` threads (default
  1) take the queue and build each set chunk after chunk on their own thread, whatever runs, never in
  the shared pool. A check that asks for a set being built sends the remaining chunks to threads of
  their own, at most 4 at once while other checks run, as many as the machine's hardware threads (at most
  16) when the asking check runs alone or for the warm-up (stock starts one pool task per 6,500
  constants, 80 or more for Mathlib, and every other check's tasks queued behind them). The engine's status has `index_sets_queued` and
  `index_sets_building`; a check of `_leanfast_indexes.lean` answers when both are 0. The index log has
  one "prime" line per set (`ms`, `src`, `background`, `entries`, `failures`, or `error`). The server's warm-up check (`_leanfast_warm.lean`) waits
  for it. Releasing a state drops its indexes.
- Memory: 1.3-2.0 KB per entry measured (Lean 145,591 entries, about 292 MB; Big 769,549, 991 MB; the
  BigStmt.S increment 51 MB). Counted in the state's `bytes` as max(1,500 x own entries, measured growth).
  At Mathlib's size this is likely over 1 GB per base.

Invariant: the installed trees are always one header's, and every tree a check sees is a refinement of
that header's tree, which is what stock sees too (its parallel tactics refine the same tree). Checks of
the same header may run concurrently; a check of another header must not run while they do.

Order caveat: stock's first `exact?` in a file puts the file's own star-keyed lemmas before the
imported ones; with installed indexes the imported come first. Equal output whenever the file declares
no star-keyed lemma; otherwise `starLemmasUnchanged` is false and the check has to be run again on its
own indexes (`setLibraryIndexes {}`).

### I.3 Measurements (`img lsearch`, cases/lsearch.lean, cold = own indexes, warm = installed)

| header | prime | entries | check cold | check warm |
|---|---|---|---|---|
| import Lean | 2.4 s | 145,591 | 2.4 s | 0.16-0.19 s |
| import Big | 7.8 s | 769,549 | 8.2 s | 1.35 s |
| BigStmt.S (derived) | 0.9 s incremental | +51 MB | 10.3 s | 1.5 s |
| FamP.P0 / P1 | 2.2 s / 1.06 s | | | |

Output equal between cold and warm in every case; star list unchanged in every case.
`tests/scen/library_search.txt` (5 versions: two headers, a file with its own star lemma, Init only, back
to Lean) is identical to stock with the current engine; difftest 44/44.

Through the engine (`exp/import/libsearch.py`; one check with an `exact?`, an `apply?` and a `rw?`, then
a second with other goals; cold = `LEANFAST_PRIME_INDEXES=0`, the first such command builds them; warm =
after the warm-up check of the header alone, which waits for them; the container was shared and loaded,
stock took 22-30 s for the Big checks that took about 8 s alone earlier):

| header | cold check 1 (indexMs) | cold check 2 | warm-up | warm check 1 | warm check 2 | stock |
|---|---|---|---|---|---|---|
| import Lean | 4.17 s (4,058, built) | 0.05 s | 3.97 s | 0.16 s | 0.10 s | 4.4-5.4 s |
| import Big | 22.98 s (20,306) | 4.38 s | 18.68 s | 2.41 s | 3.73 s | 22-30 s |
| import FamP.P1 (derived) | 13.58 s (12,327, base first) | 3.78 s | 19.56 s | 3.06 s | 2.51 s | 20-29 s |

Every check is identical to stock, with indexReruns 0. Memory: about 1.3-2.0 KB per entry. At Lean size
that is about 300 MB per header state (145,591 entries). A derived header adds its own modules' entries
(BigStmt.S: 51 MB). At Mathlib size (several times Lean's constants) my estimate is 1-2 GB for the base
state. With `LEANFAST_FREEABLE=0` a built set is made persistent (`Runtime.markPersistent`) before
anything can reach it, so the checks that read it count no references on it. It is never given back to
the system, so it is counted in `Image.indexBytes`, not in its state's `bytes`, and no set is built
beyond `LEANFAST_INDEX_MB` (default 4096); a check of a state without a set builds its own, alone, as
stock does. With freeable states (the default) the set stays a counted object and is freed with its
state. It cannot be marked there: it shares names and terms with the environment, and marking walks
into every counted object it reaches (object.cpp `lean_mark_persistent` takes any object with
`lean_has_rc`), objects that other checks count at the same time. The tactics refine a persistent tree
by copying, because a persistent object is never exclusive. The copies are stored with
`IO.Ref.set` into Lean's references, which are persistent, so `lean_st_ref_set` marks them
multi-threaded first (io.cpp:1495-1500), as in stock.

### I.4 Engine integration (Engine.lean: `Engine.finish`, `Engine.pass`, `Engine.check`, `Stats`)

Correct by construction, in `Image.IndexUse` and `lockIndexes`:

- Before a command is elaborated (not when it is replayed), its syntax is scanned for the kinds and words
  of `indexKinds`/`indexWords` and of the registered tables: `exact?`, `apply?`, `rw?`, `exact?%`,
  `suggestions`, `try?`, any identifier `suggestions` (`grind +suggestions`, `simp? +suggestions`),
  Mathlib's `hint` and `observe`. Such a command takes the lock for its header state: shared with other
  checks of that state, exclusive against other states; the first holder installs the state's indexes,
  the last one empties the references. A check of another state that waits stops new holders from
  joining. A cancel ends the wait. The hold ends when every task the command started has ended.
- A command without such syntax takes no lock. Afterwards its info trees are scanned for a node of one
  of those kinds, or a macro expansion whose output names one (`IndexUse.beforeCommand`). Such a node
  is a use without the lock: the command is not stored, and the check runs again with the lock held for
  its whole pass (mode 1). The scan reads only the check's own trees, so the number of passes depends
  on the check's text and header alone.
- Star lemmas: a holder's command whose star list has, beyond the installed entries, a constant of the
  check's own environment (a star-keyed lemma of its own, which stock tries first) makes the check run
  again alone, from empty references, as stock starts a file. Library-search commands are elaborated
  then, never replayed (mode 2), because stock's star list grows with every call in the file. Extra
  entries of other checks of the same state are not in this environment; `tryOnEach` skips them.
- Before this (8e09f1f to 2be6a84), a command without the syntax compared the reference cells before
  and after it, and the holders compared the star list by pointer. Any install, unlock or refinement by
  another check inside the window looked like a use. With 16 checks at once nearly every heavy check
  overlapped one: `indexReruns` 1 on 7-9 checks per run, which ones depending on timing.
  `LEANFAST_INDEX_LOCK=0` (A/B only) is 8e09f1f's engine path: no lock, nothing installed, no rerun;
  every check builds its own indexes as stock does.
- Stats: `indexWaitMs` (blocked on another holder), `indexBuildMs` (waiting for the build), `indexMs`
  (their sum), `indexSrc` (`prebuilt`; `built`/`derived` when the check waited for the build; `own` in
  mode 2: the check builds them for itself alone), `indexReruns`, `indexCause` (the first rerun's
  cause: the kind found, or the star lemma). `LEANFAST_INDEX_LOG=file`: one JSON line per wait of 10 ms
  or more, build and rerun.
- An initializer that creates an `IO.Promise` makes importing its module hang in 4.33.1, so the lock's
  waiters make their promise when they wait. A holder stopped by force while installing (microseconds)
  is let go after 2 s.

Isolated checks (`Engine.checkIsolated`, Lean's own command loop, no hook between commands) are guarded
as a whole. A check whose text contains a word that reaches the indexes (`textUsesIndexes`; comments
count) holds them alone for the whole check, from empty references. Any other check takes no lock and
is not run again.

What stays unprotected (16 checks at once):
- The frequency tables and Batteries-style caches are only read once filled. A command that reaches
  them without the syntax, while another state holds the lock, reads that state's tables unseen. That
  can be a wrong answer (other premises ranked first), not only a rerun. It takes a hidden use: a macro
  or library tactic that turns on premise suggestions without the word `suggestions` in the command,
  at the moment another header holds the lock. In Lean 4.33.1 and Mathlib 0df444a360 I found no such
  tactic. Likely only with user macros.
- A command of another state that refines an installed tree under its own environment, while that
  state's holders run, changes what they find. The command itself is detected and run again. The
  holders can give a wrong answer if keys computed under the other environment differ: reducibility or
  missing constants. That takes a hidden use (a user macro around `exact?` defined in the file; every
  Mathlib path I found has the syntax) overlapping another header's search. Rare, and the key
  difference is rarer still.
- A command that uses them without the syntax, starting from empty references, in a file with star
  lemmas of its own, gets stock's first-call order, not the order stock would have later in the file.
- A cancelled command that ignores its token keeps running after its hold is let go.
- In mode 2, a command that uses them without the syntax may still be replayed.

### I.5 Mathlib's tables (mathlib4 at 0df444a360; Batteries 4488d40d for `DeclCache`)

| table | where | keyed by | reached by | from outside |
|---|---|---|---|---|
| `Mathlib.Tactic.Find.findDeclsPerHead` (`DeclCache`) | Mathlib/Tactic/Find.lean:59 | nothing (imports only; the file's own constants are added per call) | `#find` (command and tactic), `find` | registered in `namedTables`: reset by restoring the unfilled `Cache` cell, field 0 |
| `rwRef`, `grwRef`, `appRef`, `appAtRef` | Mathlib/Tactic/ClickSuggestions/FindPremises.lean:227-236 | nothing | the infoview widget of `#click_suggestions` (RPC), never elaboration | not needed in checks; resettable (`IO.Ref (Option _)`) |
| `importedRewriteLemmasExt` | Mathlib/Tactic/Widget/LibraryRewrite.lean:170 | per environment (an `EnvExtension` holding an `IO.Ref`) | `rw??`, `#rw??` | per header state already. A derived state gets a fresh one (`mkInitialExtStates`). A state loaded from an image holds a compacted `IO.Ref` (not checked) |
| `classProjectionsCache` | Mathlib/Tactic/Linter/OverlappingInstances.lean:99 | class name | a linter, after every command when enabled | cannot be locked by syntax. Wrong only for a class of the same name declared differently in two files |
| core indexes through Mathlib | Observe.lean:46 `librarySearch`; Common.lean:154 `register_hint 600 exact?` | | `observe`, `hint` | in `indexKinds` |

`generatingAttrs`, `reassocImplRef` and `nnrealToRealTransform` are filled by initializers, not from
an environment. Batteries and Aesop sources outside `Batteries/Util/Cache.lean` were not read.
`registerNamedTables` looks the declarations up in the loaded environment (`evalConst`) at the first
check of a header. Not tried here: nothing in this container declares such a table.

### I.6 Other lazily built per-process tables (core)

- Installed per header: symbol frequency and sine-qua-non triggers. `localSymbolFrequencyMapRef` is
  only read by export functions, and is emptied with every install.
- In the header state already (built at import, not lazily): instance and simp discrimination trees,
  aesop rule sets, the `simp?` sets. Nothing per process to warm.
- omega, grind and `decide` caches are per goal or per command (in `Meta.Cache`/the tactic's state):
  nothing survives a check, nothing to warm.

### I.7 Not done, not verified

- `keepIndexes` is not used: refinements happen under the check's transparency settings, not shown equal.
- Nothing on the Mac or with Mathlib. The Mathlib table registration (`evalConst` of an `initialize`d
  declaration, the field of `DeclCache`) is untested.
- The package-base memory estimate (H.3) is about twice the real size; accepted for now.
