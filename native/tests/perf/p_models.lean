import TL
import TN
-- the decision part alone: truth table over 18 atoms, no proof term
example (a b c d e f g h i j k l m n o p q r : Prop) :
    ((a ∨ b) ∧ (c ∨ d) ∧ (e ∨ f) ∧ (g ∨ h) ∧ (i ∨ j) ∧ (k ∨ l) ∧ (m ∨ n) ∧ (o ∨ p) ∧ (q ∨ r)) →
    (a ∧ c ∧ e) ∨ ¬ (g ↔ i) ∨ (k → m → o → q) := by
  tl_count_models
  sorry
