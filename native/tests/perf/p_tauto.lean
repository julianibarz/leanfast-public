import TL
import TN
-- hand-written decision procedure: 2^12 cases, a proof term at every leaf
example (a b c d e f g h i j k l : Prop) :
    ((a → b) ∧ (b → c) ∧ (c → d) ∧ (d → e) ∧ (e → f) ∧ (f → g) ∧ (g → h) ∧ (h → i) ∧ (i → j) ∧ (j → k) ∧ (k → l)) →
    a → l := by
  tl_tauto
