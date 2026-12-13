/-
C entry points for hosting the check engine inside another process (the Rust server).

Kept thin on purpose: every function here is a direct wrapper, so a signature change in
`Leanfast.Engine` is a one-line change here and nothing changes on the C side.
-/
import Leanfast.Engine

open Lean

namespace Leanfast.Export

/-- `n`, or `UInt64`'s largest value when `n` does not fit (`Nat.toUInt64` would wrap). -/
def toU64 (n : Nat) : UInt64 := if n < UInt64.size then n.toUInt64 else (UInt64.size - 1).toUInt64

/-- What crosses the boundary for one check. Read through the accessors below, never by layout.
Exported functions take every argument owned (the compiler rejects borrow annotations on them). -/
structure Result where
  out      : ByteArray
  code     : UInt32
  stats    : String
  /-- No verdict: `stats` says why. "declined" with "retry": "isolated" from an ordinary check (the host
  runs it again with flag 4), "internal_error" from an isolated one or from an exception. -/
  fallback : Bool

/-- Same search path as the `lean` binary (`LEAN_PATH`, then the toolchain library), for a host
whose executable does not live in the toolchain's `bin`. -/
@[export lf_init_search_path]
def initSearchPath (sysroot : String) : IO Unit :=
  Lean.initSearchPath sysroot

/-- Bytes written so far to the process's own stdout. Supplied by the host (lf_shim.c). -/
@[extern "lf_host_stdout_leaked"] opaque hostStdoutLeaked : BaseIO UInt64

/-- The process's footprint as the host's memory policy counts it; 0 if it cannot be read. Supplied by
the host (embed/src/footprint.rs). -/
@[extern "lf_host_footprint"] opaque hostFootprint : BaseIO UInt64

/-- `storeDir = ""` means no on-disk store. -/
@[export lf_engine_new]
def engineNew (storeDir : String) : IO Engine := do
  hostMemoryRef.set (some hostFootprint)
  -- on macOS Image's own reading is the same weak-linked call as the engine's; on Linux it reads RssAnon
  if System.Platform.isOSX then Image.setMemoryProbe (return (← Leanfast.memoryNow))
  let e ← Engine.new (if storeDir.isEmpty then none else some storeDir) {}
  return { e with leaked := hostStdoutLeaked }

/-- The file's text up to the end of its header: checking it loads the imports and nothing else. -/
private def headerOf (fileName contents : String) : IO String := do
  let (_, pstate, _) ← Parser.parseHeader (Parser.mkInputContext contents fileName)
  return String.Pos.Raw.extract contents 0 pstate.pos

/-- Never throws: a check the engine declines and an exception inside it come back as `fallback`, with the
reason under "declined" in `stats`: "retry": "isolated" for a decline, "internal_error" (the reason again)
for an exception or an isolated check that failed.
`mainModule`: the components of the module name separated by NUL (a path component cannot contain one);
empty means `_stdin`. `options`: the `-D` options of the command line, each `NAME=VALUE`, separated by
NUL, in command-line order (empty: none); taken as stock's `lean -D` takes them. `flags`: 1 = `leanPath` is the check's `LEAN_PATH` (otherwise the variable is unset:
the toolchain library only), 2 = check the header only, 4 = isolated (`Engine.checkIsolated`). -/
@[export lf_engine_check]
def engineCheck (e : Engine) (fileName : String) (contents : ByteArray) (mainModule : String)
    (leanPath : String) (options : String) (flags : UInt8) (cancelTk : IO.CancelToken) : BaseIO Result := do
  let isolated := flags &&& 4 != 0
  let internal (why : String) (stats : Json := Json.mkObj []) : Result :=
    { out := .empty, code := 0, fallback := true
      stats := ((stats.setObjVal! "declined" why).setObjVal! "internal_error" why).compress }
  let some contents := sourceOf contents
    | return { out := .empty, code := 1, stats := "{\"unknownLang\":true}", fallback := false }
  let act : IO Result := do
    let contents ← if flags &&& 2 != 0 then headerOf fileName contents else pure contents
    let name := if mainModule.isEmpty then `_stdin
      else (mainModule.splitOn "\x00").foldl Name.mkStr .anonymous
    let leanPath := if flags &&& 1 != 0 then System.SearchPath.parse leanPath else []
    let userOpts := (options.splitOn "\x00").foldl (init := ({} : Options)) fun o d =>
      match d.splitOn "=" with
      | n :: v@(_ :: _) => o.insert n.toName (.ofString ("=".intercalate v))
      | _ => o
    -- a module compile (`-Dleanfast.compile=SPEC`, see `CompileSpec.parse`): the `--setup` options on top,
    -- as `lean --setup` puts them
    let compile? ← match userOpts.find? compileOption with
      | some (.ofString spec) => match CompileSpec.parse spec with
        | .ok c => pure (some c)
        | .error why => throw <| IO.userError s!"leanfast: bad module compile request: {why}"
      | _ => pure none
    let userOpts := userOpts.erase compileOption
    let userOpts := match compile?.bind (·.setup?) with
      | some setup => userOpts.mergeBy (fun _ _ v => v) setup.options.toOptions
      | none => userOpts
    let r ← e.check fileName contents name cancelTk (some leanPath) (isolated := isolated) (userOpts := userOpts)
      (compile? := compile?)
    let stats := toJson r.stats
    if let some why := r.internal? then return internal why stats
    match r.decline? with
    | some why =>
      return { out := .empty, code := 0, fallback := true
               stats := ((stats.setObjVal! "declined" why).setObjVal! "retry" "isolated").compress }
    | none => return { out := r.bin?.getD r.out.toUTF8, code := r.code, stats := stats.compress, fallback := false }
  match ← act.toBaseIO with
  | .ok r => return r
  | .error err => return internal s!"exception: {err}"

/-- The statistics of a check (`stats`) with those of the header pass that ran before it by itself
(`header`, see src/engine.rs) folded in: `headerMs` becomes that pass's wall time and `lockWaitMs` adds the
host's wait before it. Where the check found the header in the engine's memory, the header pass is the one
that loaded it: its `importMs`, `importWaitMs`, `newInits` and `headerSrc` are taken; otherwise both loaded
and the times are added. Either side not a JSON object: `stats` unchanged. -/
@[export lf_merge_header_stats]
def mergeHeaderStats (stats header : String) (headerMs lockWaitMs : UInt64) : String := Id.run do
  let (.ok s@(.obj _), .ok h@(.obj _)) := (Json.parse stats, Json.parse header) | return stats
  let nat (j : Json) (k : String) : Nat := (j.getObjValAs? Nat k).toOption.getD 0
  let fromHeader := (s.getObjValAs? String "headerSrc").toOption == some "engine"
  let mut s := s.setObjVal! "headerMs" (toJson headerMs.toNat)
  s := s.setObjVal! "lockWaitMs" (toJson (lockWaitMs.toNat + nat h "lockWaitMs" + nat s "lockWaitMs"))
  for k in ["importMs", "importWaitMs", "newInits"] do
    s := s.setObjVal! k (toJson (if fromHeader then nat h k else nat h k + nat s k))
  if fromHeader then
    if let .ok src := h.getObjValAs? String "headerSrc" then s := s.setObjVal! "headerSrc" (toJson src)
  return s.compress

/-- The main module name `lean FILE` uses when started in `cwd` (`Lean.shellMain`), in the form
`engineCheck` takes. -/
@[export lf_main_module]
def mainModule (file cwd : String) : BaseIO String := do
  match ← (moduleNameOfFileName file (if cwd.isEmpty then none else some cwd)).toBaseIO with
  | .ok name => return "\x00".intercalate (name.components.map (·.toString (escape := false)))
  | .error _ => return ""

@[export lf_result_out]
def resultOut (r : Result) : ByteArray := r.out

@[export lf_result_code]
def resultCode (r : Result) : UInt32 := r.code

@[export lf_result_stats]
def resultStats (r : Result) : String := r.stats

@[export lf_result_fallback]
def resultFallback (r : Result) : Bool := r.fallback

/-- Touches the engine's shared cells. Returns only if no thread is stopped while holding one
(an `IO.Ref` read spins while another thread has the value taken out). -/
@[export lf_engine_probe]
def engineProbe (e : Engine) : BaseIO Unit := e.probeShared

/-- Lets go of every kept state and header state that no running check uses. The freed memory goes back to the system on a
thread of the engine's own; with `wait` the call returns after that. Returns the estimate of the bytes the
states took. What threads of the host have allocated in checks comes back when they call
`lf_collect_thread`. -/
@[export lf_engine_release_memory]
def engineReleaseMemory (e : Engine) (wait : UInt8) : BaseIO UInt64 := do
  let freed ← e.releaseCounted do
    let freed ← e.trimStates 0
    return freed + (← e.releaseHeaders)
  if wait != 0 then sweepHeapsNow else discard <| BaseIO.asTask (prio := .dedicated) sweepHeaps
  return toU64 freed

/-- The last release's report (`Engine.releaseCounted`) as JSON: the census of the engine's references
before and after, and the allocator's live bytes around it. -/
@[export lf_engine_release_report]
def engineReleaseReport (_e : Engine) : BaseIO String := return (← lastReleaseRef.get).compress

/-- The calling thread gives the memory it has freed, and what other threads have freed of its
allocations, back to the system. -/
@[export lf_collect_thread]
def collectThread : BaseIO Unit := Leanfast.collectThread true

/-- `Engine.checkMemory`: an estimate of the bytes the running check with this cancel token holds. -/
@[export lf_engine_check_memory]
def engineCheckMemory (e : Engine) (cancelTk : IO.CancelToken) : BaseIO UInt64 :=
  return toU64 (← e.checkMemory cancelTk)

/-- `Engine.forget`: the thread of the check with this cancel token was stopped by force. -/
@[export lf_engine_forget_check]
def engineForgetCheck (e : Engine) (cancelTk : IO.CancelToken) : BaseIO Unit :=
  e.forget cancelTk

/-- `Engine.status`: the engine's figures as a JSON object. -/
@[export lf_engine_status]
def engineStatus (e : Engine) : BaseIO String := e.status

/-- `Leanfast.memoryNow`: the memory of the process, as the engine's estimates measure it. -/
@[export lf_memory_now]
def memoryNow : BaseIO UInt64 := return toU64 (← Leanfast.memoryNow)

@[export lf_io_error_to_string]
def ioErrorToString (e : IO.Error) : String := toString e

/-- Needs a running task manager (the token holds a promise). -/
@[export lf_cancel_new]
def cancelNew : BaseIO IO.CancelToken := IO.CancelToken.new

@[export lf_cancel_set]
def cancelSet (tk : IO.CancelToken) : BaseIO Unit := tk.set

@[export lf_cancel_is_set]
def cancelIsSet (tk : IO.CancelToken) : BaseIO Bool := tk.isSet

end Leanfast.Export
