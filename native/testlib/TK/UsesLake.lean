import Lake.Util.Casing

/-! Calls Lake, which neither stock `lean` nor the server has as native code. -/

namespace TK

@[noinline] def camel (s : String) : String := Lake.toUpperCamelCaseString s

end TK
