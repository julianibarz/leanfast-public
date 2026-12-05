#eval do
  IO.println "from the command"
  let t ← IO.asTask (IO.println "from a task")
  let _ ← IO.wait t
#eval "after"
