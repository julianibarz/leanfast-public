import TL
import TN
example (a b c d e f g h : Prop) :
    ((a → b) ∧ (b → c) ∧ (c → d) ∧ (d → e) ∧ (e → f) ∧ (f → g) ∧ (g → h)) → a → h := by
  tl_heartbeats tl_tauto
