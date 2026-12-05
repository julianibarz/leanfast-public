-- occupies pool workers for 4 s and returns at once
#eval do
  for _ in [0:16] do
    let _ ← IO.asTask (IO.sleep 4000)
