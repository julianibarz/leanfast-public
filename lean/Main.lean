/-
leanfast engine command line: one-shot `check`, and `serve` (JSON lines) for tests.
-/
import Leanfast.Engine

open Lean Leanfast

/-- The main module name `lean FILE` uses when started in `cwd` (`Lean.shellMain`). -/
def mainModuleFor (file : String) (cwd? : Option System.FilePath) : IO Name := do
  try moduleNameOfFileName file cwd? catch _ => pure `_stdin

/-! Process-level standard streams (shim.c). -/
@[extern "lf_capture_stdio"] opaque captureStdio : BaseIO Bool
@[extern "lf_stdout_leaked"] opaque stdoutLeaked : BaseIO UInt64
@[extern "lf_reply"] opaque replyRaw (s : @& String) : BaseIO Unit
@[extern "lf_read_line"] opaque readRequest : BaseIO String
@[extern "lf_walk_reset"] opaque walkReset : BaseIO Unit
@[extern "lf_walk"] opaque walk (root : @& α) : BaseIO UInt64
@[extern "lf_drill"] opaque drill (root : @& α) (depth : UInt32) (least : UInt64) : BaseIO String

/-- Diagnostics: the bytes each kept state reaches beyond the header states and the states before it (in
the order of the number of constants), with the places of the largest parts. -/
def sizes (e : Engine) (depth : UInt32) (least : UInt64) : BaseIO String := do
  walkReset
  let headers ← e.headers.get
  let mut out := s!"headers {← walk headers}\n"
  let states := (← e.states.get).toArray.map fun (_, en) =>
    (en.state.env.constants.map₂.foldl (fun n _ _ => n + 1) 0, en.state)
  for (n, st) in states.qsort (·.1 < ·.1) do
    out := out ++ s!"state with {n} constants:\n{← drill st depth least}"
  walkReset
  return out

def reply (fields : List (String × Json)) : IO Unit :=
  replyRaw ("\x1eLF " ++ (Json.mkObj fields).compress ++ "\n")

/-- Answers one `serve` request. `name` is the file name shown in messages, `cwd` the directory `lean` would
be started in, `leanPath` its `LEAN_PATH` (default: this process's), `cancelAfterMs` sets the cancel token
after that delay, `delayMs` starts the check that much later and `probeAfterMs` adds `Engine.checkMemory`
at that time to the reply (tests). -/
def answer (e : Engine) (j : Json) : IO (List (String × Json)) := do
  let .ok file := j.getObjValAs? String "file" | return [("decline", "no file")]
  let name := (j.getObjValAs? String "name").toOption.getD file
  let cwd? := (j.getObjValAs? String "cwd").toOption.map System.FilePath.mk
  try
    if let .ok ms := j.getObjValAs? Nat "delayMs" then IO.sleep ms.toUInt32
    let some contents ← readSource file | return [("out", ""), ("code", 1)]
    let mainModule ← mainModuleFor file cwd?
    let cancelTk ← IO.CancelToken.new
    if let .ok ms := j.getObjValAs? Nat "cancelAfterMs" then
      let _ ← IO.asTask (prio := .dedicated) do
        IO.sleep ms.toUInt32
        cancelTk.set
    let probe ← IO.mkRef none
    if let .ok ms := j.getObjValAs? Nat "probeAfterMs" then
      let _ ← IO.asTask (prio := .dedicated) do
        IO.sleep ms.toUInt32
        probe.set (some (← e.checkMemory cancelTk))
    let leanPath? := (j.getObjValAs? String "leanPath").toOption.map System.SearchPath.parse
    let isolated := (j.getObjValAs? Bool "isolated").toOption.getD false
    -- a module compile (tests): `compile` is a `CompileSpec` as JSON, `mainModule` the module name, `binOut`
    -- where the answer's envelope goes (`compileEnvelope`)
    let compile? ← match j.getObjValAs? String "compile" with
      | .ok spec => match CompileSpec.parse spec with
        | .ok c => pure (some c)
        | .error why => throw <| IO.userError why
      | .error _ => pure none
    let mainModule := match j.getObjValAs? String "mainModule" with
      | .ok m => m.toName
      | .error _ => mainModule
    let userOpts := match compile?.bind (·.setup?) with
      | some setup => ({} : Options).mergeBy (fun _ _ v => v) setup.options.toOptions
      | none => {}
    let r ← e.check name contents (mainModule := mainModule) (cancelTk := cancelTk) (leanPath? := leanPath?)
      (isolated := isolated) (userOpts := userOpts) (compile? := compile?)
    if let (some bin, .ok path) := (r.bin?, j.getObjValAs? String "binOut") then
      IO.FS.writeBinFile path bin
    let probed : List (String × Json) := match ← probe.get with
      | some bytes => [("probe", bytes)]
      | none => []
    if let some why := r.internal? then
      return ("internal", why) :: ("stats", toJson r.stats) :: probed
    match r.decline? with
    | some why => return ("decline", why) :: ("stats", toJson r.stats) :: probed
    | none => return ("out", r.out) :: ("code", r.code.toNat) :: ("stats", toJson r.stats) :: probed
  catch ex =>
    return [("decline", s!"exception: {ex}")]

/-- One line of `serve`: a request, or `{"batch": [REQUEST, ...]}`, whose requests run at the same time and
are answered together as `{"batch": [REPLY, ...]}`. -/
def serveOne (e : Engine) (j : Json) : IO Unit := do
  if let .ok op := j.getObjValAs? String "op" then
    if op == "dropStates" then e.states.set {}
    if op == "release" then
      reply [("released", ← e.releaseMemory), ("states", (← e.states.get).size),
        ("report", ← lastReleaseRef.get)]
      return
    if op == "census" then
      let alloc : Json := match ← Image.allocLive with
        | some (live, abandoned, large, committed) => Json.mkObj [("live", live),
            ("abandoned_live", abandoned), ("large_live", large), ("committed", committed)]
        | none => Json.null
      reply [("census", ← e.census), ("alloc", alloc)]
      return
    if op == "dropHeaders" then
      e.headers.set {}
      e.fronts.set {}
    if op == "releaseHeaders" then
      -- every header state with its index set, also those of running checks (a server lets go of the
      -- ones no running check uses: `Engine.releaseHeaders`)
      e.states.set {}
      e.headers.set {}
      e.fronts.set {}
      let r ← Image.release #[] 0 (graceMs := 0)
      sweepHeapsNow
      reply [("freed", r.freed.size), ("freedBytes", r.freedBytes), ("kept", r.kept.size)]
      return
    if op == "collect" then sweepHeapsNow
    if op == "sizes" then
      let depth := (j.getObjValAs? Nat "depth").toOption.getD 3
      let least := (j.getObjValAs? Nat "least").toOption.getD 100000
      reply [("sizes", ← sizes e depth.toUInt32 least.toUInt64)]
      return
    if op == "status" then
      replyRaw ("\x1eLF " ++ (← e.status) ++ "\n")
      return
    reply [("states", (← e.states.get).size), ("memory", ← memoryNow)]
  else if let .ok reqs := j.getObjValAs? (Array Json) "batch" then
    let tasks ← reqs.mapM fun r => IO.asTask (prio := .dedicated) (answer e r)
    let mut replies := #[]
    for t in tasks do
      replies := replies.push <| Json.mkObj <| match ← IO.wait t with
        | .ok fields => fields
        | .error ex => [("decline", s!"exception: {ex}")]
    reply [("batch", Json.arr replies)]
  else
    reply (← answer e j)

/-! `outline FILE`: the commands of a file with the source ranges the mutation tester edits (byte offsets). -/

private partial def declOf (stx : Syntax) : Option Syntax :=
  if stx.getKind == ``Lean.Parser.Command.in then declOf stx[2]
  else if stx.getKind == ``Lean.Parser.Command.declaration then some stx[1] else none

private def rangeFields (pre : String) (stx : Syntax) : List (String × Json) :=
  match stx.getPos?, stx.getTailPos? with
  | some a, some b => [(pre ++ "Start", a.byteIdx), (pre ++ "Stop", b.byteIdx)]
  | _, _ => []

def outline (file : String) : IO UInt32 := do
  let some contents ← readSource file | return 3
  let ictx := Parser.mkInputContext contents file
  let (header, pstate, msgs) ← Parser.parseHeader ictx
  let (env, msgs) ← Elab.processHeader header {} msgs ictx
  let st ← Elab.IO.processCommands ictx pstate (Elab.Command.mkState env msgs {})
  let mut cmds : Array Json := #[]
  for stx in st.commands do
    if stx.getPos?.isNone || stx.hasMissing then continue
    let cls := match classify stx with
      | .thm .. => "thm" | .noEnv => "noEnv" | .printAx => "printAx" | .inspect => "inspect" | .full => "full"
    let mut fields : List (String × Json) :=
      rangeFields "" stx ++ [("kind", Json.str (toString stx.getKind)), ("cls", Json.str cls)]
    if let some d := declOf stx then
      let k := d.getKind
      let named := k == ``Lean.Parser.Command.theorem || k == ``Lean.Parser.Command.definition
        || k == ``Lean.Parser.Command.abbrev
      if named || k == ``Lean.Parser.Command.example then
        let val := if named then d[3] else d[2]
        fields := fields ++ [("decl", Json.str (toString d[0].getAtomVal.trimAscii))] ++ rangeFields "val" val
        if named then fields := fields ++ [("name", Json.str (toString d[1][0].getId))]
        if val.getKind == ``Lean.Parser.Command.declValSimple then
          fields := fields ++ rangeFields "body" val[1]
    cmds := cmds.push (Json.mkObj fields)
  IO.println ("\x1eLF " ++ (Json.mkObj [("size", contents.utf8ByteSize), ("header", pstate.pos.byteIdx),
    ("cmds", Json.arr cmds)]).compress)
  return 0

unsafe def main (args : List String) : IO UInt32 := do
  -- no `enableInitializersExecution`, unlike the `lean` binary: Lean's initializer flag is left to the
  -- checked files (Leanfast.Image, `withImportingOnly`)
  -- same search path as the `lean` binary: `LEAN_PATH`, then the toolchain's own library
  let sysroot ← match (← IO.getEnv "LEANFAST_SYSROOT") with
    | some r => pure (System.FilePath.mk r)
    | none => Lean.findSysroot
  Lean.initSearchPath sysroot
  match args with
  | ["check", storeDir, file] =>
    let e ← Engine.new (if storeDir == "-" then none else some storeDir) {}
    let some contents ← readSource file
      | IO.eprintln "leanfast: unknown #lang"; return 1
    let r ← e.check file contents (mainModule := ← mainModuleFor file none) (cancelTk := ← IO.CancelToken.new)
    if let some why := r.decline? then
      IO.eprintln s!"leanfast: declined: {why}"
      return 3
    if let some why := r.internal? then
      IO.eprintln s!"leanfast: internal error: {why}"
      return 70
    IO.print r.out
    IO.eprintln (toJson r.stats).compress
    return r.code
  | ["serve", storeDir] =>
    -- one JSON request per line on stdin, one marked reply line each on stdout
    let e ← Engine.new (if storeDir == "-" then none else some storeDir) {}
    unless (← captureStdio) do
      IO.eprintln "leanfast: cannot redirect the standard streams"
      return 2
    let e := { e with leaked := stdoutLeaked }
    repeat
      let line ← readRequest
      if line.isEmpty then break
      match Json.parse line with
      | .ok j => serveOne e j
      | .error err => reply [("decline", s!"bad request: {err}")]
    return 0
  | ["outline", file] => outline file
  | _ =>
    IO.eprintln "usage: check STORE|- FILE | serve STORE|- | outline FILE"
    return 2
