/-
  Proofs for the pure core of git-airfield. Lean 4 core only, no Mathlib, no sorry.

  Mirrors:
    src/search.rs   `search`, `picks` and the `hint` guess, on a target known to be green
    src/drain.rs    the loop around it: land the passing prefix, quarantine the item after
                    it, go on with the rest
    src/card.rs     `keep_start`, `keep_end`

  A prefix `p` is the target plus the first `p` queued items. `ok p` says its gates pass.
  Nothing below assumes that a failing prefix stays failing when items are added, except
  `drain_sound_and_complete`, which says so.
-/

namespace Runway

/-! ## One round -/

/-- The probed prefixes are read in ascending order: a pass raises `good`, the first
    failure becomes `bad`. -/
def narrow (ok : Nat → Bool) : List Nat → Nat → Nat → Nat × Nat
  | [], good, bad => (good, bad)
  | p :: ps, good, bad => if ok p then narrow ok ps p bad else (good, p)

/-- `ps` ascend strictly from `good` to `bad` and no step is wider than `w`. -/
def Spread (w : Nat) : Nat → Nat → List Nat → Prop
  | good, bad, [] => good < bad ∧ bad - good ≤ w
  | good, bad, p :: ps => good < p ∧ p - good ≤ w ∧ Spread w p bad ps

theorem spread_lt (w : Nat) (ps : List Nat) (good bad : Nat) (hs : Spread w good bad ps) : good < bad := by
  induction ps generalizing good with
  | nil =>
    have h : good < bad ∧ bad - good ≤ w := hs
    exact h.1
  | cons p ps ih =>
    have h : good < p ∧ p - good ≤ w ∧ Spread w p bad ps := hs
    exact Nat.lt_trans h.1 (ih p h.2.2)

/-- A round over any spread probes, the guess of a hint included, leaves a narrower pair
    whose ends were both verified: `good` passed, `bad` failed. -/
theorem narrow_sound (ok : Nat → Bool) (w : Nat) (ps : List Nat) (good bad : Nat)
    (hs : Spread w good bad ps) (hg : ok good = true) (hb : ok bad = false) :
    good ≤ (narrow ok ps good bad).1 ∧
    (narrow ok ps good bad).1 < (narrow ok ps good bad).2 ∧
    (narrow ok ps good bad).2 ≤ bad ∧
    (narrow ok ps good bad).2 - (narrow ok ps good bad).1 ≤ w ∧
    ok (narrow ok ps good bad).1 = true ∧
    ok (narrow ok ps good bad).2 = false := by
  induction ps generalizing good with
  | nil =>
    have h : good < bad ∧ bad - good ≤ w := hs
    exact ⟨Nat.le_refl _, h.1, Nat.le_refl _, h.2, hg, hb⟩
  | cons p ps ih =>
    have h : good < p ∧ p - good ≤ w ∧ Spread w p bad ps := hs
    cases hp : ok p with
    | true =>
      have e : narrow ok (p :: ps) good bad = narrow ok ps p bad := by simp [narrow, hp]
      rw [e]
      have ⟨_, b, c, d, e1, e2⟩ := ih p h.2.2 hp
      exact ⟨Nat.le_trans (Nat.le_of_lt h.1) (by assumption), b, c, d, e1, e2⟩
    | false =>
      have e : narrow ok (p :: ps) good bad = (good, p) := by simp [narrow, hp]
      rw [e]
      exact ⟨Nat.le_refl _, h.1, Nat.le_of_lt (spread_lt w ps p bad h.2.2), h.2.1, hg, hp⟩

/-- A hint that names the culprit ends the search in the round that probes it. -/
theorem right_guess (ok : Nat → Bool) (k good bad : Nat) (hk : ok k = true) (hk1 : ok (k + 1) = false) :
    narrow ok [k, k + 1] good bad = (k, k + 1) := by
  simp [narrow, hk, hk1]

/-! ## The prefixes a round probes -/

/-- `n` prefixes one apart, from `p`. -/
def stepFrom : Nat → Nat → List Nat
  | _, 0 => []
  | p, n + 1 => p :: stepFrom (p + 1) n

/-- The prefixes `good + d * i / k`, `n` of them from `i` on. -/
def spreadFrom (good d k : Nat) : Nat → Nat → List Nat
  | _, 0 => []
  | i, n + 1 => (good + d * i / k) :: spreadFrom good d k (i + 1) n

/-- src/search.rs `picks`: up to `count` prefixes strictly between `good` and `bad`. -/
def picks (good bad count : Nat) : List Nat :=
  if bad - good - 1 ≤ count then stepFrom (good + 1) (bad - good - 1)
  else spreadFrom good (bad - good) (count + 1) 1 count

theorem div_step_pos (a d k : Nat) (hk : 0 < k) (hd : k ≤ d) : a / k < (a + d) / k := by
  have ha := Nat.div_add_mod a k
  have key : a / k + 1 ≤ (a + d) / k := by
    rw [Nat.le_div_iff_mul_le hk, Nat.add_mul, Nat.one_mul, Nat.mul_comm (a / k) k]
    omega
  omega

theorem div_step_le (a d k : Nat) (hk : 0 < k) : (a + d) / k - a / k ≤ (d + (k - 1)) / k := by
  have ha := Nat.div_add_mod a k
  have hr := Nat.mod_lt a hk
  have hd := Nat.div_add_mod (d + (k - 1)) k
  have hr2 := Nat.mod_lt (d + (k - 1)) hk
  have key : (a + d) / k < a / k + (d + (k - 1)) / k + 1 := by
    rw [Nat.div_lt_iff_lt_mul hk, Nat.add_mul, Nat.add_mul, Nat.one_mul, Nat.mul_comm (a / k) k,
      Nat.mul_comm ((d + (k - 1)) / k) k]
    omega
  generalize (a + d) / k = x at key ⊢
  generalize a / k = y at key ⊢
  generalize (d + (k - 1)) / k = z at key ⊢
  omega

theorem step_spread (w : Nat) (hw : 1 ≤ w) (n g : Nat) : Spread w g (g + n + 1) (stepFrom (g + 1) n) := by
  induction n generalizing g with
  | zero =>
    show g < g + 0 + 1 ∧ g + 0 + 1 - g ≤ w
    exact ⟨by omega, by omega⟩
  | succ n ih =>
    have e : g + (n + 1) + 1 = g + 1 + n + 1 := by omega
    rw [e]
    show g < g + 1 ∧ g + 1 - g ≤ w ∧ Spread w (g + 1) (g + 1 + n + 1) (stepFrom (g + 1 + 1) n)
    exact ⟨by omega, by omega, ih (g + 1)⟩

theorem spread_spread (good d k w : Nat) (hk : 0 < k) (hd : k ≤ d) (hw : (d + (k - 1)) / k ≤ w)
    (n j : Nat) (hj : j + 1 + n = k) :
    Spread w (good + d * j / k) (good + d) (spreadFrom good d k (j + 1) n) := by
  have e1 : d * (j + 1) = d * j + d := by rw [Nat.mul_add, Nat.mul_one]
  have p := div_step_pos (d * j) d k hk hd
  have q := div_step_le (d * j) d k hk
  rw [← e1] at p q
  induction n generalizing j with
  | zero =>
    have hk' : j + 1 = k := by omega
    have e : d * (j + 1) / k = d := by rw [hk']; exact Nat.mul_div_cancel d hk
    rw [e] at p q
    show good + d * j / k < good + d ∧ good + d - (good + d * j / k) ≤ w
    exact ⟨by omega, by omega⟩
  | succ n ih =>
    have e2 : d * (j + 1 + 1) = d * (j + 1) + d := by rw [Nat.mul_add, Nat.mul_one]
    have p2 := div_step_pos (d * (j + 1)) d k hk hd
    have q2 := div_step_le (d * (j + 1)) d k hk
    rw [← e2] at p2 q2
    show good + d * j / k < good + d * (j + 1) / k ∧
      good + d * (j + 1) / k - (good + d * j / k) ≤ w ∧
      Spread w (good + d * (j + 1) / k) (good + d) (spreadFrom good d k (j + 1 + 1) n)
    exact ⟨by omega, by omega, ih (j + 1) (by omega) e2 p2 q2⟩

/-- The picks ascend strictly inside the pair, and no step between them is wider than the
    gap divided by `jobs + 1`, rounded up. -/
theorem picks_spread (good bad jobs : Nat) (hj : 0 < jobs) (hgap : 1 < bad - good) :
    Spread ((bad - good + jobs) / (jobs + 1)) good bad (picks good bad jobs) := by
  unfold picks
  by_cases hall : bad - good - 1 ≤ jobs
  · simp only [hall, ↓reduceIte]
    have hw : 1 ≤ (bad - good + jobs) / (jobs + 1) := by
      rw [Nat.le_div_iff_mul_le (by omega)]
      omega
    have h := step_spread _ hw (bad - good - 1) good
    have e : good + (bad - good - 1) + 1 = bad := by omega
    rw [e] at h
    exact h
  · simp only [hall, ↓reduceIte]
    have hw : (bad - good + (jobs + 1 - 1)) / (jobs + 1) ≤ (bad - good + jobs) / (jobs + 1) := by
      rw [Nat.add_sub_cancel]
      exact Nat.le_refl _
    have h := spread_spread good (bad - good) (jobs + 1) _ (by omega) (by omega) hw jobs 0 (by omega)
    have e0 : good + (bad - good) * 0 / (jobs + 1) = good := by simp
    have e1 : good + (bad - good) = bad := by omega
    rw [e0, e1] at h
    exact h

/-! ## The search -/

/-- src/search.rs `search` on a green target: up to `rounds` rounds of `jobs` probes each. -/
def search (ok : Nat → Bool) (jobs : Nat) : Nat → Nat → Nat → Nat × Nat
  | 0, good, bad => (good, bad)
  | rounds + 1, good, bad =>
    if bad - good ≤ 1 then (good, bad)
    else
      search ok jobs rounds (narrow ok (picks good bad jobs) good bad).1
        (narrow ok (picks good bad jobs) good bad).2

/-- For any oracle: when the gap fits `(jobs + 1) ^ rounds`, the search ends within `rounds`
    rounds on an adjacent pair, the lower prefix verified green and the upper verified red.
    So the landed prefix was tested as it lands, the quarantined item was seen failing right
    on top of it, and a batch of `n` takes at most log base `jobs + 1` of `n` rounds. -/
theorem search_finds (ok : Nat → Bool) (jobs : Nat) (hj : 0 < jobs) (rounds good bad : Nat)
    (hlt : good < bad) (hg : ok good = true) (hb : ok bad = false)
    (hr : bad - good ≤ (jobs + 1) ^ rounds) :
    good ≤ (search ok jobs rounds good bad).1 ∧
    (search ok jobs rounds good bad).2 = (search ok jobs rounds good bad).1 + 1 ∧
    (search ok jobs rounds good bad).2 ≤ bad ∧
    ok (search ok jobs rounds good bad).1 = true ∧
    ok (search ok jobs rounds good bad).2 = false := by
  induction rounds generalizing good bad with
  | zero =>
    rw [Nat.pow_zero] at hr
    show good ≤ good ∧ bad = good + 1 ∧ bad ≤ bad ∧ ok good = true ∧ ok bad = false
    exact ⟨Nat.le_refl _, by omega, Nat.le_refl _, hg, hb⟩
  | succ r ih =>
    by_cases h1 : bad - good ≤ 1
    · have e : search ok jobs (r + 1) good bad = (good, bad) := by simp [search, h1]
      rw [e]
      show good ≤ good ∧ bad = good + 1 ∧ bad ≤ bad ∧ ok good = true ∧ ok bad = false
      exact ⟨Nat.le_refl _, by omega, Nat.le_refl _, hg, hb⟩
    · have e : search ok jobs (r + 1) good bad =
          search ok jobs r (narrow ok (picks good bad jobs) good bad).1
            (narrow ok (picks good bad jobs) good bad).2 := by
        simp [search, h1]
      rw [e]
      have hs := picks_spread good bad jobs hj (by omega)
      have ⟨a, b, c, d, e1, e2⟩ := narrow_sound ok _ _ good bad hs hg hb
      have hp : (jobs + 1) ^ (r + 1) = (jobs + 1) ^ r * (jobs + 1) := Nat.pow_succ _ _
      rw [hp] at hr
      have hw : (bad - good + jobs) / (jobs + 1) ≤ (jobs + 1) ^ r := by
        have lt : (bad - good + jobs) / (jobs + 1) < (jobs + 1) ^ r + 1 := by
          rw [Nat.div_lt_iff_lt_mul (by omega), Nat.add_mul, Nat.one_mul]
          omega
        omega
      have ⟨p, q, s, t, u⟩ := ih _ _ b e1 e2 (Nat.le_trans d hw)
      exact ⟨Nat.le_trans a p, q, Nat.le_trans s c, t, u⟩

/-! ## The drain loop -/

structure Outcome (α : Type) where
  landed : List α
  quarantined : List α

/-- The prefix the search lands after the batch `queue` failed on top of `landed`. -/
def culprit {α : Type} (ok : List α → Bool) (jobs : Nat) (landed queue : List α) : Nat :=
  (search (fun p => ok (landed ++ queue.take p)) jobs queue.length 0 queue.length).1

/-- Verify the batch. On a failure land the prefix the search found green, quarantine the
    item after it, and go on with the items behind it. -/
def drain {α : Type} (ok : List α → Bool) (jobs : Nat) (landed queue : List α) : Outcome α :=
  if _h : queue.length = 0 then ⟨landed, []⟩
  else if ok (landed ++ queue) then ⟨landed ++ queue, []⟩
  else
    let g := culprit ok jobs landed queue
    let rest := drain ok jobs (landed ++ queue.take g) (queue.drop (g + 1))
    ⟨rest.landed, (queue.drop g).take 1 ++ rest.quarantined⟩
termination_by queue.length
decreasing_by
  simp only [List.length_drop]
  omega

theorem drain_empty {α : Type} (ok : List α → Bool) (jobs : Nat) (landed queue : List α)
    (h0 : queue.length = 0) : drain ok jobs landed queue = ⟨landed, []⟩ := by
  rw [drain]
  simp only [h0, ↓reduceDIte]

theorem drain_pass {α : Type} (ok : List α → Bool) (jobs : Nat) (landed queue : List α)
    (h0 : ¬queue.length = 0) (h : ok (landed ++ queue) = true) :
    drain ok jobs landed queue = ⟨landed ++ queue, []⟩ := by
  rw [drain]
  simp only [h0, h, ↓reduceDIte, ↓reduceIte]

theorem drain_fail {α : Type} (ok : List α → Bool) (jobs : Nat) (landed queue : List α)
    (h0 : ¬queue.length = 0) (h : ok (landed ++ queue) = false) :
    drain ok jobs landed queue =
      ⟨(drain ok jobs (landed ++ queue.take (culprit ok jobs landed queue))
          (queue.drop (culprit ok jobs landed queue + 1))).landed,
        (queue.drop (culprit ok jobs landed queue)).take 1 ++
          (drain ok jobs (landed ++ queue.take (culprit ok jobs landed queue))
            (queue.drop (culprit ok jobs landed queue + 1))).quarantined⟩ := by
  conv => lhs; unfold drain
  simp only [h0, h, ↓reduceDIte, Bool.false_eq_true, ↓reduceIte]

theorem take_succ_split {α : Type} (l : List α) (g : Nat) :
    l.take (g + 1) = l.take g ++ (l.drop g).take 1 := by
  induction l generalizing g with
  | nil => simp
  | cons x xs ih =>
    cases g with
    | zero => simp
    | succ g => simp [ih g]

theorem split3 {α : Type} (l : List α) (g : Nat) :
    l.take g ++ ((l.drop g).take 1 ++ l.drop (g + 1)) = l := by
  rw [← List.append_assoc, ← take_succ_split, List.take_append_drop]

theorem perm_step {α : Type} (A Q M L T D : List α) (ih : (A ++ Q).Perm (L ++ T ++ D)) :
    (A ++ (M ++ Q)).Perm (L ++ (T ++ (M ++ D))) := by
  have s1 : (A ++ (M ++ Q)).Perm (M ++ (A ++ Q)) := by
    rw [← List.append_assoc, ← List.append_assoc]
    exact List.Perm.append_right Q List.perm_append_comm
  have s2 : (M ++ (A ++ Q)).Perm (M ++ (L ++ T ++ D)) := List.Perm.append_left M ih
  have s3 : (M ++ (L ++ T ++ D)).Perm (L ++ (T ++ (M ++ D))) := by
    have e : L ++ (T ++ (M ++ D)) = L ++ T ++ M ++ D := by simp [List.append_assoc]
    rw [e, ← List.append_assoc]
    exact List.Perm.append_right D List.perm_append_comm
  exact s1.trans (s2.trans s3)

/-- For any oracle and any search result: every item ends up landed or quarantined,
    exactly once. -/
theorem drain_conserves {α : Type} (ok : List α → Bool) (jobs : Nat) (landed queue : List α) :
    ((drain ok jobs landed queue).landed ++ (drain ok jobs landed queue).quarantined).Perm
      (landed ++ queue) := by
  by_cases h0 : queue.length = 0
  · have hnil : queue = [] := List.eq_nil_of_length_eq_zero h0
    rw [drain_empty ok jobs landed queue h0, hnil]
  · cases h : ok (landed ++ queue) with
    | true =>
      rw [drain_pass ok jobs landed queue h0 h]
      show ((landed ++ queue) ++ []).Perm (landed ++ queue)
      rw [List.append_nil]
    | false =>
      rw [drain_fail ok jobs landed queue h0 h]
      have ih := drain_conserves ok jobs (landed ++ queue.take (culprit ok jobs landed queue))
        (queue.drop (culprit ok jobs landed queue + 1))
      have step := perm_step _ _ ((queue.drop (culprit ok jobs landed queue)).take 1) _ _ _ ih
      rw [split3] at step
      exact step
termination_by queue.length
decreasing_by
  simp only [List.length_drop]
  omega

theorem lt_pow (k : Nat) (hk : 2 ≤ k) (n : Nat) : n < k ^ n := by
  induction n with
  | zero =>
    rw [Nat.pow_zero]
    exact Nat.zero_lt_one
  | succ n ih =>
    have hp : k ^ (n + 1) = k ^ n * k := Nat.pow_succ _ _
    have hm : k ^ n * 2 ≤ k ^ n * k := Nat.mul_le_mul_left _ hk
    rw [hp]
    omega

/-- After a failed batch on a green target, the search names an item of the batch: the
    prefix before it passes and the prefix that ends with it fails. -/
theorem culprit_sound {α : Type} (ok : List α → Bool) (jobs : Nat) (hj : 0 < jobs) (landed queue : List α)
    (hbase : ok landed = true) (hfail : ok (landed ++ queue) = false) :
    culprit ok jobs landed queue < queue.length ∧
    ok (landed ++ queue.take (culprit ok jobs landed queue)) = true ∧
    ok (landed ++ queue.take (culprit ok jobs landed queue + 1)) = false := by
  have hn : 0 < queue.length := by
    cases queue with
    | nil => simp [hbase] at hfail
    | cons x xs => simp
  have h := search_finds (fun p => ok (landed ++ queue.take p)) jobs hj queue.length 0 queue.length hn
    (by simp [hbase]) (by simp [hfail]) (Nat.le_of_lt (lt_pow (jobs + 1) (by omega) queue.length))
  unfold culprit
  obtain ⟨_, hb, hle, hgood, hbad⟩ := h
  rw [hb] at hbad hle
  exact ⟨by omega, hgood, hbad⟩

/-- For any oracle, flaky pairs included: the target stays green. What lands is a prefix
    that was verified as it lands. -/
theorem drain_keeps_target_green {α : Type} (ok : List α → Bool) (jobs : Nat) (hj : 0 < jobs)
    (landed queue : List α) (hbase : ok landed = true) :
    ok (drain ok jobs landed queue).landed = true := by
  by_cases h0 : queue.length = 0
  · rw [drain_empty ok jobs landed queue h0]
    exact hbase
  · cases h : ok (landed ++ queue) with
    | true =>
      rw [drain_pass ok jobs landed queue h0 h]
      exact h
    | false =>
      rw [drain_fail ok jobs landed queue h0 h]
      have hc := culprit_sound ok jobs hj landed queue hbase h
      exact drain_keeps_target_green ok jobs hj _ _ hc.2.1
termination_by queue.length
decreasing_by
  simp only [List.length_drop]
  omega

theorem all_good {α : Type} (good : α → Bool) (t : List α) (h : t.all good = true) :
    t.filter good = t ∧ t.filter (fun x => !good x) = [] := by
  induction t with
  | nil => simp
  | cons x xs ih =>
    have hx : good x = true ∧ xs.all good = true := by simpa using h
    simp [hx.1, ih hx.2]

theorem single_bad {α : Type} (good : α → Bool) (m : List α) (hlen : m.length ≤ 1)
    (h : m.all good = false) : m.filter good = [] ∧ m.filter (fun x => !good x) = m := by
  match m with
  | [] => simp at h
  | [x] =>
    have hx : good x = false := by simpa using h
    simp [hx]
  | _ :: _ :: _ =>
    simp only [List.length_cons] at hlen
    omega

/-- When each item passes or fails on its own: exactly the good items land, in order, and
    exactly the bad ones are quarantined. -/
theorem drain_sound_and_complete {α : Type} (good : α → Bool) (ok : List α → Bool)
    (hmono : ∀ xs, ok xs = xs.all good) (jobs : Nat) (hj : 0 < jobs) (landed queue : List α)
    (hbase : landed.all good = true) :
    (drain ok jobs landed queue).landed = landed ++ queue.filter good ∧
    (drain ok jobs landed queue).quarantined = queue.filter (fun x => !good x) := by
  by_cases h0 : queue.length = 0
  · have hnil : queue = [] := List.eq_nil_of_length_eq_zero h0
    rw [drain_empty ok jobs landed queue h0, hnil]
    simp
  · cases h : ok (landed ++ queue) with
    | true =>
      rw [drain_pass ok jobs landed queue h0 h]
      have hall : queue.all good = true := by
        rw [hmono, List.all_append, hbase] at h
        simpa using h
      have hq := all_good good queue hall
      rw [hq.1, hq.2]
      exact ⟨rfl, rfl⟩
    | false =>
      have hok : ok landed = true := (hmono landed).trans hbase
      obtain ⟨_, hgood, hbad⟩ := culprit_sound ok jobs hj landed queue hok h
      rw [drain_fail ok jobs landed queue h0 h]
      have hT : (queue.take (culprit ok jobs landed queue)).all good = true := by
        rw [hmono, List.all_append, hbase] at hgood
        simpa using hgood
      have hM : ((queue.drop (culprit ok jobs landed queue)).take 1).all good = false := by
        rw [hmono, take_succ_split, List.all_append, List.all_append, hbase, hT] at hbad
        simpa using hbad
      have hlen : ((queue.drop (culprit ok jobs landed queue)).take 1).length ≤ 1 := by
        rw [List.length_take]
        exact Nat.min_le_left _ _
      have fT := all_good good _ hT
      have fM := single_bad good _ hlen hM
      have ih := drain_sound_and_complete good ok hmono jobs hj
        (landed ++ queue.take (culprit ok jobs landed queue))
        (queue.drop (culprit ok jobs landed queue + 1))
        (by rw [List.all_append, hbase, hT]; rfl)
      have e1 := congrArg (List.filter good) (split3 queue (culprit ok jobs landed queue))
      have e2 := congrArg (List.filter (fun x => !good x)) (split3 queue (culprit ok jobs landed queue))
      rw [List.filter_append, List.filter_append, fT.1, fM.1] at e1
      rw [List.filter_append, List.filter_append, fT.2, fM.2] at e2
      constructor
      · show (drain ok jobs (landed ++ queue.take (culprit ok jobs landed queue))
            (queue.drop (culprit ok jobs landed queue + 1))).landed = landed ++ queue.filter good
        rw [ih.1, ← e1]
        simp [List.append_assoc]
      · show (queue.drop (culprit ok jobs landed queue)).take 1 ++
            (drain ok jobs (landed ++ queue.take (culprit ok jobs landed queue))
              (queue.drop (culprit ok jobs landed queue + 1))).quarantined =
            queue.filter (fun x => !good x)
        rw [ih.2, ← e2]
        simp
termination_by queue.length
decreasing_by
  simp only [List.length_drop]
  omega

/-! ## Cards -/

/-- UTF-8 bytes of a text. -/
def bytes : List Char → Nat
  | [] => 0
  | c :: cs => c.utf8Size + bytes cs

/-- src/card.rs `keep_end`: the longest suffix of whole characters within `max` bytes. -/
def keepEnd (max : Nat) : List Char → List Char
  | [] => []
  | c :: cs => if bytes (c :: cs) ≤ max then c :: cs else keepEnd max cs

/-- src/card.rs `keep_start`: the longest prefix of whole characters within `max` bytes. -/
def keepStart : Nat → List Char → List Char
  | _, [] => []
  | max, c :: cs => if c.utf8Size ≤ max then c :: keepStart (max - c.utf8Size) cs else []

theorem keepEnd_bounded (max : Nat) (cs : List Char) : bytes (keepEnd max cs) ≤ max := by
  induction cs with
  | nil => exact Nat.zero_le _
  | cons c cs ih =>
    by_cases h : bytes (c :: cs) ≤ max
    · have e : keepEnd max (c :: cs) = c :: cs := by simp [keepEnd, h]
      rw [e]
      exact h
    · have e : keepEnd max (c :: cs) = keepEnd max cs := by simp [keepEnd, h]
      rw [e]
      exact ih

/-- `keep_end` cuts between characters and only at the front. -/
theorem keepEnd_suffix (max : Nat) (cs : List Char) : ∃ dropped, dropped ++ keepEnd max cs = cs := by
  induction cs with
  | nil => exact ⟨[], rfl⟩
  | cons c cs ih =>
    by_cases h : bytes (c :: cs) ≤ max
    · exact ⟨[], by simp [keepEnd, h]⟩
    · obtain ⟨d, hd⟩ := ih
      exact ⟨c :: d, by simp [keepEnd, h, hd]⟩

theorem keepStart_bounded (max : Nat) (cs : List Char) : bytes (keepStart max cs) ≤ max := by
  induction cs generalizing max with
  | nil => exact Nat.zero_le _
  | cons c cs ih =>
    by_cases h : c.utf8Size ≤ max
    · have e : keepStart max (c :: cs) = c :: keepStart (max - c.utf8Size) cs := by simp [keepStart, h]
      rw [e]
      have bound := ih (max - c.utf8Size)
      show c.utf8Size + bytes (keepStart (max - c.utf8Size) cs) ≤ max
      omega
    · have e : keepStart max (c :: cs) = [] := by simp [keepStart, h]
      rw [e]
      exact Nat.zero_le _

/-- `keep_start` cuts between characters and only at the end. -/
theorem keepStart_prefix (max : Nat) (cs : List Char) : ∃ dropped, keepStart max cs ++ dropped = cs := by
  induction cs generalizing max with
  | nil => exact ⟨[], rfl⟩
  | cons c cs ih =>
    by_cases h : c.utf8Size ≤ max
    · obtain ⟨d, hd⟩ := ih (max - c.utf8Size)
      exact ⟨d, by simp [keepStart, h, hd]⟩
    · exact ⟨c :: cs, by simp [keepStart, h]⟩

end Runway
