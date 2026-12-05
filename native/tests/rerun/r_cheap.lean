import TL
import TN
-- Two heavy proofs, each at two fifths of the limit natively (four fifths interpreted), and ten cheap
-- commands: nothing is elaborated twice. The heavy proofs run in tasks while the commands after them
-- are elaborated.
set_option maxHeartbeats 12000
theorem heavy1 : True := by
  tl_burn_meta 100000
  trivial
theorem heavy2 : True := by
  tl_burn_meta 100001
  trivial
theorem c1 : 1 + 1 = 2 := rfl
def c2 : Nat := 2
theorem c3 (p : Prop) (h : p) : p := h
example : ⟪1, 2⟫ = 5 := by tl_trivial
#check c2
theorem c6 (a b : Nat) : a + b = b + a := Nat.add_comm a b
def c7 (n : Nat) : Nat := n + c2
example : c7 1 = 3 := rfl
theorem c9 : True := trivial
#eval c7 40
