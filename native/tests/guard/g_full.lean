import TL
import TN
example (p q : Prop) : p ∧ q → q ∧ p := by tl_tauto
