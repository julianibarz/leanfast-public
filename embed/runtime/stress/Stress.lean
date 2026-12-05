/-! Task-manager stress: pure tasks created and freed, map/bind on finished and running tasks,
promises resolved from other threads, tasks dropped while they finish. Prints one checksum. -/

@[noinline] def work (n : Nat) : Nat := Id.run do
  let mut a := n
  for i in [0:(n % 7) * 20] do a := (a * 31 + i) % 1000003
  return a

@[noinline] def spinFor (n : Nat) : BaseIO Unit := do
  let mut a := 0
  for i in [0:n] do a := a + i
  if a == 7 then IO.eprintln "" |>.catchExceptions fun _ => pure ()

def iterGuard : Nat := 1000000000

def round (i k : Nat) : IO Nat := do
  let mut s := 0
  -- pure tasks: created finished, freed by whoever drops the last reference
  let t := Task.pure (i + k)
  s := s + t.get
  -- map on a finished task, and a chain on a running one
  s := s + ((Task.pure k).map (fun x => work x + 1)).get
  let r := Task.spawn fun _ => work (k + i)
  let m := r.map (fun x => x + 2)
  let b := r.bind fun x => Task.spawn fun _ => work (x + 3)
  s := s + m.get + b.get
  -- a task dropped around the time it finishes (locked path if before, lock-free if after)
  let d := Task.spawn fun _ => work (k * 3 + i)
  spinFor ((k * 13 + i * 7) % 300)
  let _ := d
  -- a promise resolved from another thread, while this thread holds and drops its result task
  let p ← IO.Promise.new (α := Nat)
  let res := p.result!
  let resolver ← IO.asTask (do spinFor ((k * 5) % 200); p.resolve (k + 1))
  s := s + res.get
  let _ ← IO.wait resolver
  -- a promise dropped unresolved by another thread (deactivate_promise resolves it with none)
  let q ← IO.Promise.new (α := Nat)
  let qr := q.result?
  let dropper ← IO.asTask (do let _ := q; pure ())
  let _ ← IO.wait dropper
  -- `q` is dropped by this thread at the end of scope at the latest
  let _ := qr
  -- a pure bind on a running task, dropped unseen (the S5 window), plus hasFinished and cancel
  let r2 := Task.spawn fun _ => work (k + 2 * i)
  let bb := r2.bind fun x => Task.spawn fun _ => work (x + 5)
  let fin ← IO.hasFinished bb
  if fin && k == iterGuard then s := s + 1
  IO.cancel r2
  let _ := bb
  -- an abandoned promise with a deactivated dependent still chained on its task
  let q2 ← IO.Promise.new (α := Nat)
  let dep := q2.result?.map (fun o => o.getD 0 + 1)
  if (← IO.hasFinished dep) && k == iterGuard then s := s + 1
  let later := q2.result?
  if (← IO.hasFinished later) && k == iterGuard then s := s + 1
  -- an asTask (keep-alive) dropped right away
  let _ ← IO.asTask (do spinFor (k % 50); pure (k + 1))
  return s

def main (args : List String) : IO UInt32 := do
  let threads := (args.getD 0 "16").toNat!
  let iters := (args.getD 1 "20000").toNat!
  let ts ← (List.range threads).mapM fun i =>
    IO.asTask (prio := .dedicated) do
      let mut s := 0
      for k in [0:iters] do s := (s + (← round i k)) % 1000000007
      return s
  let mut total := 0
  for t in ts do
    match ← IO.wait t with
    | .ok s => total := (total + s) % 1000000007
    | .error e => throw e
  IO.println s!"checksum {total}"
  return 0
