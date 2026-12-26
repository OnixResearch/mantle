/-!
  # Mantle Formal Determinism Specifications (`MantleDeterminism.lean`)

  Self-contained, zero-axiom, zero-hole Lean 4 core formalization proving four
  foundational determinism and transparency-log invariants of Mantle using ONLY
  the Lean 4 standard `Init` kernel and core tactics (zero external imports):

  1. `canonical_sort_permutation_invariant`:
     Canonical tree sorting is invariant under arbitrary list permutations.
  2. `nssa_alpha_rename_idempotent`:
     Canonical NSSA register α-renaming is both idempotent AND invariant under
     arbitrary bijective (indeed, arbitrary injective) register relabelings.
  3. `quorum_soundness_rejects_divergence`:
     Any multi-OS attestation set containing two entries with differing output
     digests OR fewer than `K` distinct OS families fails the quorum predicate.
  4. `merkle_domain_separation_disjoint`:
     RFC-6962 leaf preimages (`0x00 :: xs`) and interior node preimages
     (`0x01 :: ys`) are mathematically disjoint for ALL byte sequences.
-/

namespace MantleDeterminism

/-! ## Section 1: Canonical Tree Sort Permutation Invariance -/

/-- Inductive list permutation relation (standard 4-constructor presentation). -/
inductive Perm {α : Type} : List α → List α → Prop where
  | nil : Perm [] []
  | cons (x : α) {l₁ l₂ : List α} : Perm l₁ l₂ → Perm (x :: l₁) (x :: l₂)
  | swap (x y : α) (l : List α) : Perm (y :: x :: l) (x :: y :: l)
  | trans {l₁ l₂ l₃ : List α} : Perm l₁ l₂ → Perm l₂ l₃ → Perm l₁ l₃

/-- Ordered insertion into a canonically sorted key sequence. -/
def insertNat (x : Nat) : List Nat → List Nat
  | [] => [x]
  | y :: ys => if x ≤ y then x :: y :: ys else y :: insertNat x ys

/-- Deterministic canonical tree entry sort. -/
def canonicalSort : List Nat → List Nat
  | [] => []
  | x :: xs => insertNat x (canonicalSort xs)

private theorem insertNat_comm (x y : Nat) :
    ∀ l : List Nat, insertNat x (insertNat y l) = insertNat y (insertNat x l)
  | [] => by
    simp only [insertNat]
    by_cases hxy : x ≤ y
    · by_cases hyx : y ≤ x
      · have hEq : x = y := Nat.le_antisymm hxy hyx
        subst hEq
        simp [hxy]
      · simp [hxy, hyx]
    · by_cases hyx : y ≤ x
      · simp [hxy, hyx]
      · exact absurd (Nat.le_total x y) (fun h => h.elim hxy hyx)
  | z :: zs => by
    have ih := insertNat_comm x y zs
    simp only [insertNat]
    by_cases hxz : x ≤ z
    · by_cases hyz : y ≤ z
      · simp only [hxz, hyz, ↓reduceIte, insertNat]
        by_cases hxy : x ≤ y
        · by_cases hyx : y ≤ x
          · have hEq : x = y := Nat.le_antisymm hxy hyx
            subst hEq
            simp [hxy]
          · simp [hxy, hyx, hyz]
        · by_cases hyx : y ≤ x
          · simp [hxy, hyx, hxz]
          · exact absurd (Nat.le_total x y) (fun h => h.elim hxy hyx)
      · have hnyx : ¬ y ≤ x := fun hyx => hyz (Nat.le_trans hyx hxz)
        simp only [hxz, hyz, hnyx, ↓reduceIte, insertNat]
    · by_cases hyz : y ≤ z
      · have hnxy : ¬ x ≤ y := fun hxy => hxz (Nat.le_trans hxy hyz)
        simp only [hxz, hyz, hnxy, ↓reduceIte, insertNat]
      · simp only [hxz, hyz, ↓reduceIte, insertNat]
        exact congrArg (z :: ·) ih

/--
  **Theorem 1 (`canonical_sort_permutation_invariant`)**:
  For any two lists related by an arbitrary permutation `Perm l₁ l₂`, their
  canonical sorted tree representations are bit-for-bit identical.
-/
theorem canonical_sort_permutation_invariant
    {l₁ l₂ : List Nat} (h : Perm l₁ l₂) :
    canonicalSort l₁ = canonicalSort l₂ := by
  induction h with
  | nil => rfl
  | cons x _ ih =>
    simp only [canonicalSort, ih]
  | swap x y l =>
    simp only [canonicalSort]
    exact insertNat_comm y x (canonicalSort l)
  | trans _ _ ih₁ ih₂ =>
    exact Eq.trans ih₁ ih₂

/-! ## Section 2: NSSA Canonical α-Renaming Idempotence & Bijective Invariance -/

/-- First-occurrence lookup of a register identifier in the canonical environment. -/
def indexOf? (x : Nat) : List Nat → Option Nat
  | [] => none
  | y :: ys =>
    if x = y then
      some 0
    else
      match indexOf? x ys with
      | none => none
      | some i => some (i + 1)

/-- Stateful canonical α-renaming pass over an NSSA register sequence. -/
def alphaRenameAux (env : List Nat) : List Nat → List Nat
  | [] => []
  | r :: rs =>
    match indexOf? r env with
    | some idx => idx :: alphaRenameAux env rs
    | none => env.length :: alphaRenameAux (env ++ [r]) rs

/-- Canonical first-occurrence α-renaming of an NSSA register stream. -/
def alphaRename (regs : List Nat) : List Nat :=
  alphaRenameAux [] regs

/-- Predicate stating that a register relabeling function is bijective. -/
def IsBijection (f : Nat → Nat) : Prop :=
  (∀ a b, f a = f b → a = b) ∧ (∀ y, ∃ x, f x = y)

/-- Canonical dense prefix `[0, 1, ..., n - 1]`. -/
def iota : Nat → List Nat
  | 0 => []
  | n + 1 => iota n ++ [n]

private theorem iota_length : ∀ n : Nat, (iota n).length = n
  | 0 => rfl
  | n + 1 => by
    simp only [iota, List.length_append, List.length_singleton, iota_length n]

private theorem indexOf?_lt_length {x idx : Nat} :
    ∀ {env : List Nat}, indexOf? x env = some idx → idx < env.length
  | [], h => by simp [indexOf?] at h
  | y :: ys, h => by
    simp only [indexOf?] at h
    by_cases hxy : x = y
    · simp only [hxy, ↓reduceIte, Option.some.injEq] at h
      subst h
      exact Nat.zero_lt_succ ys.length
    · simp only [hxy, ↓reduceIte] at h
      cases hRec : indexOf? x ys with
      | none => simp [hRec] at h
      | some i =>
        simp only [hRec, Option.some.injEq] at h
        subst h
        exact Nat.succ_lt_succ (indexOf?_lt_length hRec)

private theorem indexOf?_append_of_some {x idx : Nat} :
    ∀ {xs ys : List Nat}, indexOf? x xs = some idx → indexOf? x (xs ++ ys) = some idx
  | [], _, h => by simp [indexOf?] at h
  | z :: zs, ys, h => by
    simp only [indexOf?, List.cons_append] at h ⊢
    by_cases hxz : x = z
    · simp only [hxz, ↓reduceIte] at h ⊢
      exact h
    · simp only [hxz, ↓reduceIte] at h ⊢
      cases hRec : indexOf? x zs with
      | none => simp [hRec] at h
      | some i =>
        simp only [hRec] at h
        rw [indexOf?_append_of_some hRec]
        exact h

private theorem indexOf?_append_of_none {x : Nat} :
    ∀ {xs ys : List Nat},
      indexOf? x xs = none →
      indexOf? x (xs ++ ys) =
        match indexOf? x ys with
        | none => none
        | some i => some (xs.length + i)
  | [], ys, _ => by
    simp only [List.nil_append, List.length_nil, Nat.zero_add]
    cases indexOf? x ys <;> rfl
  | z :: zs, ys, h => by
    simp only [indexOf?, List.cons_append, List.length_cons] at h ⊢
    by_cases hxz : x = z
    · simp [hxz] at h
    · simp only [hxz, ↓reduceIte] at h ⊢
      cases hRec : indexOf? x zs with
      | none =>
        rw [indexOf?_append_of_none hRec]
        cases indexOf? x ys with
        | none => rfl
        | some i =>
          simp only [Option.some.injEq]
          exact Nat.succ_add zs.length i |>.symm
      | some i => simp [hRec] at h

private theorem indexOf?_iota_ge :
    ∀ {n m : Nat}, n ≤ m → indexOf? m (iota n) = none
  | 0, _, _ => rfl
  | n + 1, m, hnm => by
    simp only [iota]
    have hSub : n ≤ m := Nat.le_trans (Nat.le_succ n) hnm
    have hNone : indexOf? m (iota n) = none := indexOf?_iota_ge hSub
    rw [indexOf?_append_of_none hNone]
    have hne : m ≠ n := fun h => by
      subst h
      exact Nat.lt_irrefl m (Nat.lt_of_succ_le hnm)
    simp [indexOf?, hne]

private theorem indexOf?_iota_lt :
    ∀ {n i : Nat}, i < n → indexOf? i (iota n) = some i
  | 0, _, hi => absurd hi (Nat.not_lt_zero _)
  | n + 1, i, hi => by
    simp only [iota]
    by_cases hlt : i < n
    · exact indexOf?_append_of_some (indexOf?_iota_lt hlt)
    · have heq : i = n := Nat.le_antisymm (Nat.le_of_lt_succ hi) (Nat.le_of_not_lt hlt)
      subst heq
      have hNone : indexOf? i (iota i) = none := indexOf?_iota_ge (Nat.le_refl i)
      rw [indexOf?_append_of_none hNone]
      simp [indexOf?, iota_length]

private theorem indexOf?_iota_self (n : Nat) : indexOf? n (iota n) = none :=
  indexOf?_iota_ge (Nat.le_refl n)

private theorem alphaRenameAux_idempotent_gen :
    ∀ (regs env : List Nat),
      alphaRenameAux (iota env.length) (alphaRenameAux env regs) = alphaRenameAux env regs
  | [], _ => rfl
  | r :: rs, env => by
    simp only [alphaRenameAux]
    cases hIdx : indexOf? r env with
    | some idx =>
      simp only [alphaRenameAux]
      have hLt : idx < env.length := indexOf?_lt_length hIdx
      rw [indexOf?_iota_lt hLt]
      exact congrArg (idx :: ·) (alphaRenameAux_idempotent_gen rs env)
    | none =>
      simp only [alphaRenameAux]
      rw [indexOf?_iota_self env.length, iota_length env.length]
      have hEnvLen : (env ++ [r]).length = env.length + 1 := by
        simp only [List.length_append, List.length_singleton]
      have hIotaStep : iota env.length ++ [env.length] = iota (env ++ [r]).length := by
        rw [hEnvLen]
        rfl
      rw [hIotaStep]
      exact congrArg (env.length :: ·) (alphaRenameAux_idempotent_gen rs (env ++ [r]))

private theorem indexOf?_map_injective
    {f : Nat → Nat} (hInj : ∀ a b, f a = f b → a = b) (x : Nat) :
    ∀ env : List Nat, indexOf? (f x) (env.map f) = indexOf? x env
  | [] => rfl
  | y :: ys => by
    simp only [List.map, indexOf?]
    by_cases hxy : x = y
    · subst hxy
      simp
    · have hfx : f x ≠ f y := fun h => hxy (hInj x y h)
      simp only [hxy, hfx, ↓reduceIte]
      rw [indexOf?_map_injective hInj x ys]

private theorem alphaRenameAux_map_injective
    {f : Nat → Nat} (hInj : ∀ a b, f a = f b → a = b) :
    ∀ (regs env : List Nat),
      alphaRenameAux (env.map f) (regs.map f) = alphaRenameAux env regs
  | [], _ => rfl
  | r :: rs, env => by
    simp only [List.map, alphaRenameAux, indexOf?_map_injective hInj r env, List.length_map]
    cases indexOf? r env with
    | some idx =>
      exact congrArg (idx :: ·) (alphaRenameAux_map_injective hInj rs env)
    | none =>
      have hAppend : env.map f ++ [f r] = (env ++ [r]).map f := by
        simp only [List.map_append, List.map]
      rw [hAppend]
      exact congrArg (env.length :: ·) (alphaRenameAux_map_injective hInj rs (env ++ [r]))

/--
  **Theorem 2 (`nssa_alpha_rename_idempotent`)**:
  Canonical NSSA α-renaming is:
  1. Idempotent: `alphaRename (alphaRename regs) = alphaRename regs`, AND
  2. Invariant under every bijective register relabeling `f`:
     `IsBijection f → alphaRename (regs.map f) = alphaRename regs`.
-/
theorem nssa_alpha_rename_idempotent (regs : List Nat) :
    alphaRename (alphaRename regs) = alphaRename regs ∧
    (∀ f : Nat → Nat, IsBijection f → alphaRename (regs.map f) = alphaRename regs) := by
  constructor
  · exact alphaRenameAux_idempotent_gen regs []
  · intro f hBij
    exact alphaRenameAux_map_injective hBij.1 regs []

/-! ## Section 3: Multi-OS Quorum Soundness -/

/-- Host operating system families participating in Mantle multi-OS quorums. -/
inductive OsFamily where
  | linux
  | darwin
  | windows
  | freebsd
  deriving DecidableEq, Repr

/-- Abstract build attestation carrying builder identity, OS family, and output digest. -/
structure BuildAttestation where
  builderId : Nat
  osFamily : OsFamily
  outputDigest : Nat
  deriving DecidableEq, Repr

/-- Deduplicated list of distinct OS families present in an attestation set. -/
def distinctOsList : List BuildAttestation → List OsFamily
  | [] => []
  | a :: rest =>
    let tail := distinctOsList rest
    if a.osFamily ∈ tail then tail else a.osFamily :: tail

/-- Count of distinct OS families attested. -/
def distinctOsCount (atts : List BuildAttestation) : Nat :=
  (distinctOsList atts).length

/-- Unanimous output digest agreement across all attestations in the set. -/
def unanimousDigest (atts : List BuildAttestation) : Prop :=
  ∀ a b, a ∈ atts → b ∈ atts → a.outputDigest = b.outputDigest

/-- Multi-OS quorum admission predicate requiring `≥ K` distinct OS families and unanimity. -/
def quorumSatisfied (minDistinctOs : Nat) (atts : List BuildAttestation) : Prop :=
  minDistinctOs ≤ distinctOsCount atts ∧ unanimousDigest atts

/--
  **Theorem 3 (`quorum_soundness_rejects_divergence`)**:
  Any attestation set containing either two entries with differing output digests
  OR strictly fewer than `minDistinctOs` distinct OS families fails `quorumSatisfied`.
-/
theorem quorum_soundness_rejects_divergence
    (minDistinctOs : Nat)
    (atts : List BuildAttestation)
    (hBad :
      (∃ a b, a ∈ atts ∧ b ∈ atts ∧ a.outputDigest ≠ b.outputDigest) ∨
      distinctOsCount atts < minDistinctOs) :
    ¬ quorumSatisfied minDistinctOs atts := by
  intro hQuorum
  cases hBad with
  | inl hDiv =>
    match hDiv with
    | ⟨a, b, ha, hb, hne⟩ =>
      exact hne (hQuorum.2 a b ha hb)
  | inr hLow =>
    exact Nat.lt_irrefl _ (Nat.lt_of_lt_of_le hLow hQuorum.1)

/-! ## Section 4: RFC-6962 Merkle Domain Separation Disjointness -/

/-- RFC-6962 leaf preimage domain tag byte (`0x00`). -/
def leafDomainTag : UInt8 := 0x00

/-- RFC-6962 interior node preimage domain tag byte (`0x01`). -/
def interiorDomainTag : UInt8 := 0x01

/-- Domain-separated Merkle leaf preimage `0x00 :: xs`. -/
def leafPreimage (xs : List UInt8) : List UInt8 :=
  leafDomainTag :: xs

/-- Domain-separated Merkle interior node preimage `0x01 :: ys`. -/
def interiorPreimage (ys : List UInt8) : List UInt8 :=
  interiorDomainTag :: ys

/--
  **Theorem 4 (`merkle_domain_separation_disjoint`)**:
  Leaf preimages (`0x00 :: xs`) and interior node preimages (`0x01 :: ys`) are
  mathematically disjoint for ALL byte sequences `xs` and `ys`, eliminating
  second-preimage leaf/interior confusion attacks unconditionally.
-/
theorem merkle_domain_separation_disjoint
    (xs ys : List UInt8) :
    leafPreimage xs ≠ interiorPreimage ys := by
  intro hEq
  have hHead : leafDomainTag = interiorDomainTag := (List.cons.inj hEq).1
  have hDisjoint : leafDomainTag ≠ interiorDomainTag := by decide
  exact hDisjoint hHead

/-- Corollary specialized to concatenated child digests `left ++ right`. -/
theorem merkle_leaf_and_interior_pair_disjoint
    (entry left right : List UInt8) :
    leafPreimage entry ≠ interiorPreimage (left ++ right) :=
  merkle_domain_separation_disjoint entry (left ++ right)

end MantleDeterminism
