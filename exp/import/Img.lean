/-
Driver for the image experiments (B2..B5), going through Leanfast.Image as the engine would.

  img header DIR MODE SET...     one process, the given import sets in order. MODE: off | sync | background.
                                 SET is a comma-separated module list, e.g. Lean  or  Lean.Elab.Command,Std
                                 A set may be repeated. Prints time, memory and where the state came from.
  img elab DIR MODE SET FILE     gets the header state for SET and elaborates FILE's commands on it
                                 (FILE has no header); prints the messages. For comparing image and import.
  img churn ROUNDS BUDGET_MB UNMAP ROOTS@SET...
                                 rounds of: all the headers, then `Image.release` down to the budget
                                 (UNMAP 1: unused module files of mutable roots are unmapped too; 0c or 1c:
                                 a release also runs beside every four headers), then the first header again
                                 with a proof checked on it; memory after every step (CHURN_MAPS=1: also
                                 the mappings that hold the private memory). Driven by churn.py, which
                                 builds the statement modules.
  img states ROOTS@SET...        the headers in order, then `Image.states`, a release of everything, and
                                 the last header again (what a release leaves of a package's base).
  img lsearch FILE ROOTS@SET...  library-search indexes built ahead per header: FILE on them and on its own.
  IMG_BUSY=N:FILE img par ...    N threads elaborate FILE on the first state while later rounds run.
  img pad ROOTS FILE SET1 SET2   FILE on SET1's state after SET2's initializers registered an extension
                                 that SET1's state has no slot for: as built, padded, and asked for again.
-/
import Probe
import Leanfast.Image
open Lean Leanfast

def parseSet (s : String) : Array Import :=
  #[{ module := `Init }, { module := `Init, isMeta := true }] ++
    ((s.splitOn ",").filter (· ≠ "")).toArray.map fun m => ({ module := m.toName } : Import)

def parseMode : String → Image.SaveMode
  | "sync" => .sync
  | "background" => .background
  | _ => .off

unsafe def setup (dir mode : String) : IO Unit := do
  Lean.enableInitializersExecution
  let sysroot ← Lean.findSysroot
  Lean.initSearchPath sysroot
  Image.configure {
    dir? := if dir == "-" then none else some dir, save := parseMode mode
    derive := (← IO.getEnv "LEANFAST_DERIVE") != some "0"
    verify := (← IO.getEnv "LEANFAST_DERIVE_VERIFY") == some "1"
    autoBase := (← IO.getEnv "LEANFAST_AUTO_BASE") != some "0"
    continueScoped := (← IO.getEnv "LEANFAST_DERIVE_SCOPED") != some "0"
    log? := (← IO.getEnv "LEANFAST_IMPORT_LOG").map System.FilePath.mk
    freeable := (← IO.getEnv "LEANFAST_FREEABLE") != some "0"
    tmpDir? := (← IO.getEnv "LEANFAST_TMP").map System.FilePath.mk } sysroot

def elabText (env : Environment) (opts : Options) (text : String) : IO String := do
  let ictx := Parser.mkInputContext text "<t>"
  let st ← Elab.IO.processCommands ictx {} (Elab.Command.mkState env {} opts)
  let mut out := ""
  for m in st.commandState.messages.toList do
    out := out ++ (← m.toString)
  return out

@[extern c inline "({ extern void mi_collect(_Bool) __attribute__((weak)); if (mi_collect) mi_collect(#1); lean_box(0); })"]
private opaque collectThread (force : Bool) : BaseIO Unit

/-- What the engine's `sweepHeaps` does after a check: this thread and the idle worker threads give
the memory they have freed back to the system. -/
def sweep : IO Unit := do
  collectThread true
  for _ in [0:4] do
    let ts ← (List.range 16).mapM fun _ => IO.asTask do
      collectThread true
      IO.sleep 3
    for t in ts do discard <| IO.wait t

unsafe def main (args : List String) : IO UInt32 := do
  match args with
  | "header" :: dir :: mode :: sets =>
    setup dir mode
    Probe.report "start" 0
    let mut keep : Array Environment := #[]
    for set in sets do
      let before ← Probe.mem
      let ((env, stats), ms) ← Probe.timed <| Image.headerEnv (parseSet set) false {}
      let after ← Probe.mem
      Probe.report s!"[{set}] {stats.source}" ms
      IO.println s!"    closure {stats.closureMs} ms, load {stats.loadMs} ms, import {stats.importMs} ms, save {stats.saveMs} ms, image {Probe.mb (stats.imageBytes / 1024)} MB, relocated {stats.relocated}, miss '{stats.miss}', modules {stats.modules}, foreign inits {stats.foreignInits}"
      IO.println s!"    heap growth {Probe.mb (after.anon - before.anon)} MB, written pages inside images {Probe.mb (← Probe.cowIn ".lfimg")} MB, inside module files {Probe.mb (← Probe.cowIn ".olean")} MB; constants {env.constants.fold (fun n _ _ => n + 1) 0}"
      keep := keep.push env
    Image.waitPending
    Probe.report "end (background writes done)" 0
    IO.println s!"module cache: {repr (← Image.cacheStatsRef.get)}"
    let _ := keep
    return 0
  | ["elab", dir, mode, set, file] =>
    setup dir mode
    let (env, stats) ← Image.headerEnv (parseSet set) false {}
    IO.eprintln s!"source {stats.source} miss '{stats.miss}'"
    let env := env.setMainModule `_stdin
    IO.print (← elabText env {} (← IO.FS.readFile file))
    Image.waitPending
    return 0
  | "elabseq" :: dir :: mode :: file :: sets =>
    -- the given sets in order; FILE is elaborated on every set whose name ends in `!`
    setup dir mode
    for set in sets do
      let run := set.endsWith "!"
      let set := if run then (set.dropEnd 1).toString else set
      let (env, stats) ← Image.headerEnv (parseSet set) false {}
      IO.println s!"[{set}] source {stats.source} miss '{stats.miss}' foreign inits {stats.foreignInits}"
      if run then
        IO.print (← elabText (env.setMainModule `_stdin) {} (← IO.FS.readFile file))
      Image.waitPending
    return 0
  | "seq" :: dir :: mode :: file :: steps =>
    -- steps in one process, each `ROOTS@SET`: ROOTS (colon-separated, may be empty) are put in front of
    -- the search path for that step only, as the harness does with its overlay directory. FILE is
    -- elaborated on every step whose SET ends in `!`.
    setup dir mode
    let base ← searchPathRef.get
    let mut stepNo := 0
    if (← IO.getEnv "LF_RESET_INDEXES").isSome then IO.println "(library indexes are reset before every step)"
    for step in steps do
      if (← IO.getEnv "LF_RESET_INDEXES").isSome then Image.setLibraryIndexes {}
      let (roots, set) := match step.splitOn "@" with
        | [r, s] => (r, s)
        | _ => ("", step)
      let run := set.endsWith "!"
      let set := if run then (set.dropEnd 1).toString else set
      let sp : SearchPath := ((roots.splitOn ":").filter (· ≠ "")).map System.FilePath.mk ++ base
      let before ← Probe.mem
      let ((env, stats), ms) ← Probe.timed <| Image.headerEnv (parseSet set) false {} (searchPath? := some sp)
      let after ← Probe.mem
      let hits := (← Image.cacheStatsRef.get).contentHits
      IO.println s!"[{step}] {stats.source}: {ms} ms (closure {stats.closureMs}, load {stats.loadMs}, import {stats.importMs}, save {stats.saveMs}), heap growth {Probe.mb (after.anon - before.anon)} MB, image {Probe.mb (stats.imageBytes / 1024)} MB, modules {stats.modules} ({stats.mutableModules} mutable, content hits so far {hits}), miss '{stats.miss}', new inits {stats.newInits}, foreign inits {stats.foreignInits}, identity #{hash stats.identity % 100000}"
      if let some d := stats.derive then
        IO.println s!"    derived from {d.baseModules} modules + {d.appended}: {d.totalUs / 1000}.{d.totalUs % 1000 / 100} ms (tables {d.tablesUs} us, rebuilt {d.rebuiltConsts}/{d.rebuiltIdxs}), base got in {stats.baseMs} ms, extensions shared {d.shared}, continued {d.continued} in {d.continuedUs} us, rerun {d.rerunCount} in {d.rerunUs} us, verify '{d.verify}' {d.verifyMs} ms"
        IO.println s!"    slowest rerun: {d.rerun.toList.take 8 |>.map fun c => s!"{c.name} {c.us}us/{c.entries}"}"
      if !stats.baseSource.isEmpty then
        let bd := stats.baseDerive.map (fun d => s!" from {d.baseModules} modules + {d.appended} in {d.totalUs / 1000} ms, rerun {d.rerunCount}, continued {d.continued}, verify '{d.verify}' {d.verifyMs} ms") |>.getD ""
        IO.println s!"    base of the family: {stats.baseSource}{bd}"
      if run then
        -- `FILE.N`, when it exists, is the file for step N (from 0)
        let own : System.FilePath := s!"{file}.{stepNo}"
        let file := if ← own.pathExists then own.toString else file
        IO.print (← elabText (env.setMainModule `_stdin) {} (← IO.FS.readFile file))
      stepNo := stepNo + 1
    Image.waitPending
    Probe.report "end" 0
    IO.println s!"module cache: {repr (← Image.cacheStatsRef.get)}"
    return 0
  | "par" :: dir :: mode :: steps =>
    -- rounds separated by `--`; the steps of a round (`ROOTS@SET`) are requested at the same time, each
    -- from a thread of its own, as concurrent checks do (IMG_BUSY: see below)
    setup dir mode
    let base ← searchPathRef.get
    let rounds : List (List String) := steps.foldr (init := [[]]) fun s acc =>
      if s == "--" then [] :: acc else match acc with
        | r :: rest => (s :: r) :: rest
        | [] => [[s]]
    let rounds := rounds.filter (!·.isEmpty)
    -- IMG_BUSY=N:FILE: from the second round on, N threads elaborate FILE over and over on the first
    -- state of the first round while the round's requests run, as checks running beside them do
    let busy? := (← IO.getEnv "IMG_BUSY").bind fun b => match b.splitOn ":" with
      | [n, f] => n.toNat?.map (·, f)
      | _ => none
    let mut busyEnv : Option Environment := none
    for round in rounds do
      let t0 ← IO.monoMsNow
      let before ← Probe.mem
      let running ← IO.mkRef true
      let mut busyTasks := #[]
      if let (some (n, f), some env) := (busy?, busyEnv) then
        let text ← IO.FS.readFile f
        for _ in [0:n] do
          busyTasks := busyTasks.push (← IO.asTask (prio := .dedicated) do
            let mut k := 0
            while ← running.get do
              discard <| elabText (env.setMainModule `_stdin) {} text
              k := k + 1
            return k)
        IO.sleep 300
      let tasks ← round.mapM fun step => IO.asTask (prio := .dedicated) do
        let (roots, set) := match step.splitOn "@" with
          | [r, s] => (r, s)
          | _ => ("", step)
        let sp : SearchPath := ((roots.splitOn ":").filter (· ≠ "")).map System.FilePath.mk ++ base
        let (r, ms) ← Probe.timed <| Image.headerEnv (parseSet set) false {} (searchPath? := some sp)
        return (step, r, ms)
      for t in tasks do
        match ← IO.wait t with
        | .ok (step, (env, stats), ms) =>
          if busyEnv.isNone then busyEnv := some env
          let d := stats.derive.map (fun d => s!", derived in {d.totalUs / 1000} ms from {d.baseModules}+{d.appended}") |>.getD ""
          IO.println s!"[{step}] {stats.source}: {ms} ms (closure {stats.closureMs}, waited {stats.waitMs}, import {stats.importMs}, base {stats.baseMs}){d}, modules {stats.modules}, copied {stats.copied} files {Probe.mb (stats.copiedBytes / 1024)} MB {stats.copiedFiles}, miss '{stats.miss}', constants {env.constants.fold (fun n _ _ => n + 1) 0}, identity #{hash stats.identity % 100000}"
        | .error e => IO.println s!"error: {e}"
      let after ← Probe.mem
      running.set false
      let mut passes := 0
      for t in busyTasks do
        if let .ok k ← IO.wait t then passes := passes + k
      IO.println s!"round: {(← IO.monoMsNow) - t0} ms, heap growth {Probe.mb (after.anon - before.anon)} MB{if busyTasks.isEmpty then "" else s!", {busyTasks.size} busy threads made {passes} passes"}"
    IO.println s!"module cache: {repr (← Image.cacheStatsRef.get)}"
    return 0
  | "lsearch" :: file :: steps =>
    -- per step (`ROOTS@SET`): the header, its library-search indexes built (`Image.primeIndexes`), then
    -- FILE elaborated on indexes it builds itself (as stock) and on the built ones; the two outputs must
    -- be equal. Exit 1 when they differ.
    setup "-" "off"
    let base ← searchPathRef.get
    let text ← IO.FS.readFile file
    let mut bad := 0
    for step in steps do
      let (roots, set) := match step.splitOn "@" with
        | [r, s] => (r, s)
        | _ => ("", step)
      let sp : SearchPath := ((roots.splitOn ":").filter (· ≠ "")).map System.FilePath.mk ++ base
      let (env, st) ← Image.headerEnv (parseSet set) false {} (searchPath? := some sp)
      sweep
      let before ← Probe.mem
      let (ix?, pms) ← Probe.timed (Image.primeIndexes st.identity)
      sweep
      let after ← Probe.mem
      let some ix := ix? | IO.println s!"[{set}] no indexes"; bad := bad + 1; continue
      Image.setLibraryIndexes {}
      let (cold, cms) ← Probe.timed (elabText (env.setMainModule `_stdin) {} text)
      let _ ← Image.installIndexes st.identity
      let (warm, wms) ← Probe.timed (elabText (env.setMainModule `_stdin) {} text)
      let clean ← Image.starLemmasUnchanged st.identity
      let _ ← Image.installIndexes st.identity
      let (warm2, wms2) ← Probe.timed (elabText (env.setMainModule `_stdin) {} text)
      let same := cold == warm && warm == warm2
      unless same do bad := bad + 1
      let held := (← Image.states).find? (·.identity == st.identity) |>.map (·.bytes / 1048576) |>.getD 0
      IO.println s!"[{set}] {st.source}: indexes built in {pms} ms ({ix.entries} entries, from {if ix.modules == st.modules then "" else "?"}{ix.modules} modules), heap growth {Probe.mb (after.anon - before.anon)} MB, state now {held} MB; file on its own indexes {cms} ms, on the built ones {wms} ms and {wms2} ms; outputs {if same then "equal" else "DIFFER"}; star list unchanged {clean}"
      unless same do IO.println s!"--- own:\n{cold}--- built:\n{warm}--- built again:\n{warm2}"
    return if bad == 0 then 0 else 1
  | "states" :: steps =>
    -- the steps (`ROOTS@SET`) in order; then the held states, `Image.release` down to nothing, and
    -- the last step asked for again
    setup "-" "off"
    let base ← searchPathRef.get
    let header (step : String) : IO (Environment × Image.Stats) := do
      let (roots, set) := match step.splitOn "@" with
        | [r, s] => (r, s)
        | _ => ("", step)
      let sp : SearchPath := ((roots.splitOn ":").filter (· ≠ "")).map System.FilePath.mk ++ base
      Image.headerEnv (parseSet set) false {} (searchPath? := some sp)
    let short (id : String) : String := if id.isEmpty then "-" else s!"#{hash id % 100000}"
    for step in steps do
      let ((_, st), ms) ← Probe.timed (header step)
      IO.println s!"{(step.splitOn "@").getLast!}: {st.source} {ms} ms, identity {short st.identity}, state {st.stateBytes / 1048576} MB, new inits {st.newInits}, foreign inits {st.foreignInits}"
    let listStates (sts : Array Image.StateInfo) : IO Unit := do
      for x in sts do
        IO.println s!"  {short x.identity} base {short x.base}: {x.modules} modules, {x.bytes / 1048576} MB, derived from it {x.derived}"
    let sts ← Image.states
    IO.println s!"held {sts.size} states, {(sts.foldl (· + ·.bytes) 0) / 1048576} MB; {(← Probe.memLine)}"
    listStates sts
    let r ← Image.release #[] 0 (graceMs := 0)
    IO.println s!"release to 0: freed {r.freed.size} ({r.freedBytes / 1048576} MB), kept {r.kept.size}; private {r.privateBefore / 1048576} -> {r.privateAfter / 1048576} MB"
    listStates r.kept
    if let some step := steps.getLast? then
      let ((_, st), ms) ← Probe.timed (header step)
      IO.println s!"again {(step.splitOn "@").getLast!}: {st.source} {ms} ms, new inits {st.newInits}, base got in {st.baseMs} ms"
    return 0
  | ["pad", roots, file, set1, set2] =>
    -- SET1's state, then SET2 (whose initializers register things process-wide), then FILE on SET1's
    -- state as built, padded, and asked for again. Everything goes to stderr, where panics go.
    setup "-" "off"
    let sp : SearchPath := ((roots.splitOn ":").filter (· ≠ "")).map System.FilePath.mk ++ (← searchPathRef.get)
    let (env1, _) ← Image.headerEnv (parseSet set1) false {} (searchPath? := some sp)
    let (_, s2) ← Image.headerEnv (parseSet set2) false {} (searchPath? := some sp)
    IO.eprintln s!"second header: {s2.source}, new inits {s2.newInits}"
    let text ← IO.FS.readFile file
    IO.eprintln "-- on the first state as built:"
    IO.eprint (← elabText (env1.setMainModule `_stdin) {} text)
    IO.eprintln "-- on the padded state:"
    IO.eprint (← elabText ((← Image.padExtensions env1).setMainModule `_stdin) {} text)
    let (env1', s1) ← Image.headerEnv (parseSet set1) false {} (searchPath? := some sp)
    IO.eprintln s!"-- on the first header asked again ({s1.source}):"
    IO.eprint (← elabText (env1'.setMainModule `_stdin) {} text)
    IO.eprintln s!"-- end; foreign to the first header: {(toJson (← Image.foreignRegistrations env1.header.moduleNames)).compress}"
    return 0
  | "churn" :: rounds :: budgetMb :: unmap :: steps =>
    -- Every round asks for all STEPS (`ROOTS@SET`, four at a time, as checks do) and then releases
    -- down to the budget. No state is kept here. Exit 1 when the memory after the last release is
    -- more than 10% + 16 MB above the memory after the first, when a state made again after a
    -- release does not check a proof, or when a release frees a state handed out a moment before.
    setup "-" "off"
    let base ← searchPathRef.get
    let rounds := rounds.toNat!
    let budget := budgetMb.toNat! * 1024 * 1024
    let beside := unmap.endsWith "c"
    let unmap := unmap.startsWith "1"
    let header (step : String) : IO (Environment × Image.Stats) := do
      let (roots, set) := match step.splitOn "@" with
        | [r, s] => (r, s)
        | _ => ("", step)
      let sp : SearchPath := ((roots.splitOn ":").filter (· ≠ "")).map System.FilePath.mk ++ base
      Image.headerEnv (parseSet set) false {} (searchPath? := some sp)
    let one (step : String) : IO (String × Nat) := do
      let ((_, stats), ms) ← Probe.timed (header step)
      return (stats.source, ms)
    let mut afterRelease : Array Nat := #[]
    let mut besides := 0
    let mut bad := 0
    IO.println s!"start: {(← Probe.memLine)}"
    for round in [0:rounds] do
      let t0 ← IO.monoMsNow
      let mut sources : Std.HashMap String Nat := {}
      let mut todo := steps
      while !todo.isEmpty do
        let tasks ← (todo.take 4).mapM fun step => IO.asTask (prio := .dedicated) (one step)
        todo := todo.drop 4
        if beside then
          besides := besides + (← Image.release #[] budget unmap (graceMs := 0)).freed.size
        for t in tasks do
          let (source, _) ← IO.ofExcept (← IO.wait t)
          sources := sources.insert source (sources.getD source 0 + 1)
      let sts ← Image.states
      let sum := sts.foldl (· + ·.bytes) 0
      IO.println s!"round {round}: {steps.length} headers in {(← IO.monoMsNow) - t0} ms {sources.toList}; {sts.size} states held, estimated {sum / 1048576} MB; {(← Probe.memLine)}"
      let r ← Image.release #[] budget unmap (graceMs := 0)
      sweep
      IO.sleep 300
      let m ← Probe.mem
      afterRelease := afterRelease.push m.anon
      IO.println s!"  released {r.freed.size} states (estimated {r.freedBytes / 1048576} MB) in {r.ms} ms, kept {r.kept.size} ({r.keptBytes / 1048576} MB); unused module files {r.unusedFiles} ({r.unusedFileBytes / 1024} KB), unmapped {r.unmapped}; {(← Probe.memLine)}"
      if (← IO.getEnv "CHURN_MAPS").isSome then
        for (name, kb) in ← Probe.topAnon 12 do IO.println s!"    {Probe.mb kb} MB  {name}"
      if let some step := steps.head? then
        let (env, stats) ← header step
        let msgs ← elabText (env.setMainModule `_stdin) {}
          "open ChurnStmt in\ntheorem again (n : Nat) (h : good n) : 0 ≤ n + 1 := by\n  have := problem n h\n  omega\n#print axioms again\n"
        unless msgs.contains "'again' depends on axioms" && !msgs.contains "error" do
          bad := bad + 1
          IO.println s!"  WRONG on the first header made again ({stats.source}): {msgs}"
    for st in ← Image.states do
      IO.println s!"  kept: {st.modules} modules, {st.bytes / 1048576} MB{if st.measured then "" else " (computed)"}, derived from it {st.derived}, idle {st.idleMs} ms, freeable {st.freeable}"
    let first := afterRelease[0]!
    let last := afterRelease.back!
    let ok := last ≤ first + first / 10 + 16 * 1024
    if beside then IO.println s!"releases beside the headers freed {besides} states"
    -- the default grace: of the states held, the one handed out a moment ago and its base stay
    let mut graceOk := true
    if let some step := steps.head? then
      IO.sleep 1200
      discard <| header step
      let r ← Image.release #[] 0
      graceOk := r.kept.size == 2 && r.kept.any (·.derived == 1) && r.kept.any (·.idleMs < 1000)
      IO.println s!"release to 0 with the default grace: freed {r.freed.size}, kept {r.kept.size} (the state just handed out and its base: {graceOk})"
    IO.println s!"private memory after each release (MB): {afterRelease.toList.map (· / 1024)}: {if ok then "flat" else "GROWING"}; proofs on states made again: {rounds - bad} of {rounds} right"
    return if ok && bad == 0 && graceOk then 0 else 1
  | _ =>
    IO.eprintln "usage: img header DIR MODE SET... | img elab DIR MODE SET FILE | img elabseq DIR MODE FILE SET[!]... | img seq DIR MODE FILE ROOTS@SET[!]... | img par DIR MODE ROOTS@SET... [-- ROOTS@SET...] | img pad ROOTS FILE SET1 SET2 | img churn ROUNDS BUDGET_MB UNMAP ROOTS@SET... | img states ROOTS@SET... | img lsearch FILE ROOTS@SET..."
    return 2
