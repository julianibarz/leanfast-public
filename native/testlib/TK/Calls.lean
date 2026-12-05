import TK.UsesLake

/-! Calls a function of a module that calls Lake. -/

namespace TK

@[noinline] def camelTwice (s : String) : String := camel s ++ "/" ++ camel (s ++ "_again")

end TK
