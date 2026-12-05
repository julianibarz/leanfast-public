import TK

-- `TK.camel` calls Lake and `TK.camelTwice` calls `TK.camel`: both are left out of the library and
-- interpreted; `TK.collatz` only sits in a module that imports them and runs natively
#eval TK.camel "snake_case-name"
#eval TK.camelTwice "a_b"
#eval (List.range 2000).foldl (fun acc n => acc + TK.collatz (n + 1)) 0
