/-
Helper of build-native-lib.py, run with `lean --run`: reads lines "t PATH" (text file) or "b PATH"
(binary file) and prints, per line, Lake's hash of the file (16 hex digits, as in Lake's `.trace` and
`.hash` files) and `hash` of its bytes in decimal (what `Leanfast.Native` compares), or "-" twice.
-/
def hex (x : UInt64) : String := Id.run do
  let mut s := ""
  for i in [0:16] do
    let d := ((x >>> (60 - 4 * i.toUInt64)) &&& 15).toNat
    s := s.push (Char.ofNat (if d < 10 then 48 + d else 87 + d))
  return s

def main : IO Unit := do
  let stdin ← IO.getStdin
  let stdout ← IO.getStdout
  repeat
    let line ← stdin.getLine
    if line.isEmpty then break
    let line := (line.splitOn "\n").head!
    let path : System.FilePath := (line.drop 2).toString
    let r ← (do
      let b ← IO.FS.readBinFile path
      let raw := hash b
      if line.startsWith "t" then
        let s := (String.fromUTF8? b).getD ""
        return s!"{hex (mixHash 1723 (hash s.crlfToLf))} {raw}"
      else
        return s!"{hex (mixHash 1723 raw)} {raw}" : IO String).toBaseIO
    stdout.putStrLn (match r with | .ok s => s | .error _ => "- -")
  stdout.flush
