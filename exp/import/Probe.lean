/-
Shared helpers for the import experiments: memory counters from /proc/self/smaps_rollup and timing.
-/
import Lean
open Lean

namespace Probe

structure Mem where
  rss : Nat := 0
  anon : Nat := 0
  privDirty : Nat := 0
  privClean : Nat := 0
  sharedClean : Nat := 0
  deriving Inhabited

/-- All values in kB. `anon` is memory with no file behind it (heap and copied-on-write pages). -/
def mem : IO Mem := do
  let s ← IO.FS.readFile "/proc/self/smaps_rollup"
  let mut m : Mem := {}
  for line in s.splitOn "\n" do
    let ws := (line.splitOn " ").filter (· ≠ "")
    match ws with
    | [k, v, _] =>
      let v := v.toNat!
      if k == "Rss:" then m := { m with rss := v }
      else if k == "Anonymous:" then m := { m with anon := v }
      else if k == "Private_Dirty:" then m := { m with privDirty := v }
      else if k == "Private_Clean:" then m := { m with privClean := v }
      else if k == "Shared_Clean:" then m := { m with sharedClean := v }
    | _ => pure ()
  return m

def vmSizeKb : IO Nat := do
  let s ← IO.FS.readFile "/proc/self/status"
  for line in s.splitOn "\n" do
    if line.startsWith "VmSize:" then
      let digits := line.toList.filter Char.isDigit
      return (String.ofList digits).toNat!
  return 0

/-- kB of copied-on-write pages inside private file mappings whose path contains `pat`
(pages of a mapped file that this process wrote to, and now owns). -/
def cowIn (pat : String) : IO Nat := do
  let s ← IO.FS.readFile "/proc/self/smaps"
  let mut inside := false
  let mut total := 0
  for line in s.splitOn "\n" do
    -- a mapping starts with its address range (lower-case hex); its counters start with a capital
    if line.startsWith "Anonymous:" then
      if inside then
        total := total + (String.ofList (line.toList.filter Char.isDigit)).toNat!
    else if !line.isEmpty && !(line.front.isUpper) then
      inside := line.contains pat
  return total

/-- The mappings with the most private anonymous memory: (address range and name, kB), largest first. -/
def topAnon (n : Nat) : IO (Array (String × Nat)) := do
  let s ← IO.FS.readFile "/proc/self/smaps"
  let mut cur := ""
  let mut all : Array (String × Nat) := #[]
  for line in s.splitOn "\n" do
    if line.startsWith "Anonymous:" then
      let kb := (String.ofList (line.toList.filter Char.isDigit)).toNat!
      if kb > 0 then all := all.push (cur, kb)
    else if !line.isEmpty && !(line.front.isUpper) then
      let ws := (line.splitOn " ").filter (· ≠ "")
      cur := s!"{ws.head!} {ws.getD 5 "(anonymous)"}"
  return (all.qsort (·.2 > ·.2)).extract 0 n

def mb (kb : Nat) : String :=
  let x := kb * 10 / 1024
  s!"{x / 10}.{x % 10}"

/-- Private (anonymous) and resident memory of the process, for one line of output. -/
def memLine : IO String := do
  let m ← mem
  return s!"private {mb m.anon} MB, resident {mb m.rss} MB"

def report (label : String) (ms : Nat) (extra : String := "") : IO Unit := do
  let m ← mem
  let vm ← vmSizeKb
  IO.println s!"{label}: {ms} ms | rss {mb m.rss} MB, anon {mb m.anon} MB, file-backed {mb (m.rss - m.anon)} MB, private_dirty {mb m.privDirty} MB, vsize {mb vm} MB {extra}"
  (← IO.getStdout).flush

def timed (act : IO α) : IO (α × Nat) := do
  let t0 ← IO.monoMsNow
  let a ← act
  return (a, (← IO.monoMsNow) - t0)

def regionStats (env : Environment) : String :=
  let rs := env.header.regions
  let mapped := rs.filter (·.isMemoryMapped)
  let sz (xs : Array CompactedRegion) := xs.foldl (init := 0) fun n r => n + r.size.toNat
  s!"| regions {rs.size} ({mb (sz rs / 1024)} MB), mapped {mapped.size} ({mb (sz mapped / 1024)} MB), copied to heap {rs.size - mapped.size} ({mb ((sz rs - sz mapped) / 1024)} MB)"

end Probe
