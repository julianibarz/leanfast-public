import TL
import TN
example (a b c d e f g h i j k l : Prop) :
    ((a ∨ b) ∧ (c ∨ d) ∧ (e ∨ f) ∧ (g ∨ h) ∧ (i ∨ j) ∧ (k ∨ l)) → (a ∧ c ∧ e) ∨ ¬ (g ↔ i) := by
  tl_heartbeats tl_count_models
  sorry
