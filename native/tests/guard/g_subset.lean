import TB
-- imports only part of the libraries and declares a name that a module it does not import defines
def TL.burnData (n : Nat) : UInt64 := n.toUInt64 + 1
#eval TL.burnData 41
