import TL
import TN

open TL

-- macros and notation
example : ⟪1, 2⟫ = 5 := by tl_trivial
example (a b : Nat) : a + b = b + a := by tl_trivial
example : True ∧ True := by tl_repeat 1 constructor <;> trivial
#check ⟪3, 4⟫
#check tl%[(1 ⊕ 2) ⊕ 3]
#check fun n => parity (n + 1)
example : sum_sq% [1, 2, 3] = 14 := by decide
example : sum_sq% [1, true] = 14 := by decide

-- initializers ran once and in order
#tb_initlog

-- attribute and persistent extension
@[tb_fact] theorem f1 : 1 + 1 = 2 := rfl
@[tb_fact 7] theorem f2 : 2 + 2 = 4 := rfl
#tb_facts

-- elab tactics
example : True := by
  tl_burn_expr 300
  tl_burn_meta 200
  tl_burn_data 500
  tl_sum 100
  trivial

set_option trace.tb.step true in
set_option tb.verbose true in
example (p : Prop) (h : p) : p := by
  tl_trace
  exact h

-- decision procedure
example (p q r : Prop) : (p → q) → (q → r) → p → r := by tl_tauto
example (p q : Prop) : ¬(p ∧ q) ↔ (¬p ∨ ¬q) := by tl_tauto
example (p q : Prop) : (p ∨ q) → p := by tl_tauto
example (p q r : Prop) : (p ∨ q) ∧ r := by
  tl_count_models
  sorry

-- simprocs
example : sq 12 = 144 := by simp
example : parity 10 = true := by simp
example (n : Nat) : parity (n + 2 + 2) = parity n := by simp only [tl_simps]
example (a b : Nat) : sq (a + b) = sq a + 2 * a * b + sq b := by simp only [addSqExpand]
example : sq 3 + sq 4 = sq 5 := by simp only [sqEval]

-- non-module library
example (a b : Nat) (h : a = b) : b = a := by
  tn_symm
  tn_weight 5
  exact h
example : (1 : Nat) = 2 := by tn_symm
#tn_note "first"
#tn_note "second"
example : 2 + 2 = 4 := by tn_done

-- library code in `#eval`
#eval TB.hashNats #[1, 2, 3]
#eval TB.collatzSteps 27
#eval TB.sumTo 10
#eval (TB.tally #[1, 2, 3, 18, 19]).toList
#eval TB.triangular.size
#eval TN.weight 9
