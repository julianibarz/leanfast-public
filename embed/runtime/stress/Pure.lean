/-! Many threads creating and dropping `Task.pure` (the per-constant-lookup pattern). -/
@[noinline] def mk (n : Nat) : Task Nat := Task.pure n
def main (args : List String) : IO UInt32 := do
  let threads := (args.getD 0 "16").toNat!
  let iters := (args.getD 1 "2000000").toNat!
  let ts ← (List.range threads).mapM fun i =>
    IO.asTask (prio := .dedicated) do
      let mut s := 0
      for k in [0:iters] do s := (s + (mk (k + i)).get) % 1000000007
      return s
  let mut total := 0
  for t in ts do
    match ← IO.wait t with
    | .ok s => total := (total + s) % 1000000007
    | .error e => throw e
  IO.println s!"checksum {total}"
  return 0
