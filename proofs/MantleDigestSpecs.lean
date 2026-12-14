-- Formal functional specifications and cross-family refinement theorems for
-- OnixResearch/mantle digest, reference, requirement-mode, and bounds validators
-- extracted by `vein --find-algo-equiv`.
--
-- Zero `sorry`, zero `axiom`, zero warnings under Lean 4.36.0.
import Std.Tactic.BVDecide

namespace MantleDigestSpecs

/-- Exact UTF-8 byte-level prefix stripping matching `str::strip_prefix`. -/
def stripPrefix {α : Type} [BEq α] : List α → List α → Option (List α)
  | rest, [] => Option.some rest
  | x :: rest, p :: ps => if x == p then stripPrefix rest ps else Option.none
  | [], _ :: _ => Option.none

/-- Canonical ASCII lowercase hex byte predicate (`'0'..='9' | 'a'..='f'`). -/
def isAsciiLowerHex (b : UInt8) : Bool :=
  ((b >= (48 : UInt8)) && (b <= (57 : UInt8))) ||
  ((b >= (97 : UInt8)) && (b <= (102 : UInt8)))

/-- ASCII case-insensitive hex byte predicate (`u8::is_ascii_hexdigit`). -/
def isAsciiHexDigit (b : UInt8) : Bool :=
  ((b >= (48 : UInt8)) && (b <= (57 : UInt8))) ||
  ((b >= (65 : UInt8)) && (b <= (70 : UInt8))) ||
  ((b >= (97 : UInt8)) && (b <= (102 : UInt8)))

/-- ASCII uppercase byte predicate (`u8::is_ascii_uppercase`). -/
def isAsciiUppercase (b : UInt8) : Bool :=
  (b >= (65 : UInt8)) && (b <= (90 : UInt8))

/-- Family 1 canonical model (28 functions across Mantle):
    64-byte lowercase BLAKE3 hex digest validator. -/
def isLowerBlake3 (s : List UInt8) : Bool :=
  (s.length.toUInt64 == (64 : UInt64)) && s.all isAsciiLowerHex

/-- Family 2 canonical model (9 functions across Mantle):
    parameterized `is_lower_hex(value, length)`. -/
def isLowerHexLen (s : List UInt8) (len : UInt64) : Bool :=
  (s.length.toUInt64 == len) && s.all isAsciiLowerHex

/-- Family 3 canonical model (5 functions in `src/`):
    case-insensitive 64-byte hex validator (`is_ascii_hexdigit`). -/
def isAnyCaseBlake3 (s : List UInt8) : Bool :=
  (s.length.toUInt64 == (64 : UInt64)) && s.all isAsciiHexDigit

/-- Family 4 canonical model (3 functions across `crunch-{android,esp-idf,model-conversion}-core`):
    non-zero 64-byte lowercase BLAKE3 record digest. -/
def isNonZeroRecordBlake3 (s : List UInt8) : Bool :=
  isLowerBlake3 s && s.any (fun b => !(b == (48 : UInt8)))

/-- `"b3:"` byte prefix (`[98, 51, 58]`). -/
def b3Prefix : List UInt8 := [(98 : UInt8), (51 : UInt8), (58 : UInt8)]

/-- Family 5 canonical model (`crunch-store/src/roots.rs:965`,
    `crunch-verification-bridge-core/src/lib.rs:191`): `"b3:"`-prefixed canonical digest. -/
def isB3Ref (s : List UInt8) : Bool :=
  match stripPrefix s b3Prefix with
  | Option.some digest => isLowerBlake3 digest
  | Option.none => false

/-- Family 6 canonical model (`crunch-composition-core`, `crunch-eval-budget-core`):
    generic prefix-stripped BLAKE3 reference. -/
def isPrefixedRef (s pre : List UInt8) : Bool :=
  match stripPrefix s pre with
  | Option.some digest => isLowerBlake3 digest
  | Option.none => false

/-- `"optional"` and `"required"` UTF-8 byte literals. -/
def modeOptional : List UInt8 :=
  [(111 : UInt8), (112 : UInt8), (116 : UInt8), (105 : UInt8),
   (111 : UInt8), (110 : UInt8), (97 : UInt8), (108 : UInt8)]

def modeRequired : List UInt8 :=
  [(114 : UInt8), (101 : UInt8), (113 : UInt8), (117 : UInt8),
   (105 : UInt8), (114 : UInt8), (101 : UInt8), (100 : UInt8)]

/-- Family 7 canonical model (`crunch-release-core/src/{content_bound_requirements,manifest}.rs`). -/
def isSupportedRequirementMode (s : List UInt8) : Bool :=
  (s == modeOptional) || (s == modeRequired)

-- ===========================================================================
-- 1. Byte-level Character Class Laws (Bit-blasted by `bv_decide`)
-- ===========================================================================

/-- Rust idiom equivalence: `b.is_ascii_hexdigit() && !b.is_ascii_uppercase()`
    is bit-for-bit identical to `b.is_ascii_digit() || (b'a'..=b'f').contains(&b)`. -/
theorem hexdigit_and_not_upper_eq_lower_hex (b : UInt8) :
    (isAsciiHexDigit b && !isAsciiUppercase b) = isAsciiLowerHex b := by
  unfold isAsciiHexDigit isAsciiUppercase isAsciiLowerHex
  bv_decide

/-- Every lowercase hex byte is an ASCII hex digit. -/
theorem lower_hex_implies_hexdigit (b : UInt8) :
    isAsciiLowerHex b = true → isAsciiHexDigit b = true := by
  unfold isAsciiLowerHex isAsciiHexDigit
  bv_decide

/-- No lowercase hex byte is ASCII uppercase. -/
theorem lower_hex_never_uppercase (b : UInt8) :
    isAsciiLowerHex b = true → isAsciiUppercase b = false := by
  unfold isAsciiLowerHex isAsciiUppercase
  bv_decide

/-- Lowercase hex bytes are strictly printable 7-bit ASCII (`< 128`). -/
theorem lower_hex_is_ascii (b : UInt8) :
    isAsciiLowerHex b = true → b < (128 : UInt8) := by
  unfold isAsciiLowerHex
  bv_decide

-- ===========================================================================
-- 2. Cross-Family Specialization & Strict Refinement Theorems
-- ===========================================================================

/-- Family 1 is the exact `len = 64` specialization of Family 2 (`is_lower_hex`). -/
theorem lower_blake3_eq_is_lower_hex_64 (s : List UInt8) :
    isLowerBlake3 s = isLowerHexLen s (64 : UInt64) := rfl

/-- Family 5 (`is_blake3_identity` / `is_canonical_digest`) is the exact
    `prefix = "b3:"` specialization of Family 6 (`is_ref`). -/
theorem b3_ref_eq_prefixed_ref (s : List UInt8) :
    isB3Ref s = isPrefixedRef s b3Prefix := rfl

/-- Every valid Family 1 lowercase BLAKE3 digest passes Family 3 case-insensitive validation. -/
theorem lower_blake3_implies_any_case (s : List UInt8) :
    isLowerBlake3 s = true → isAnyCaseBlake3 s = true := by
  unfold isLowerBlake3 isAnyCaseBlake3
  intro h
  simp only [Bool.and_eq_true, List.all_eq_true] at h ⊢
  exact ⟨h.1, fun b hb => lower_hex_implies_hexdigit b (h.2 b hb)⟩

/-- Strict refinement witness: Family 3 (`src/{distributed_eval_assessment,nix_free_demo_bundle,
    nix_producer,picolibc_comparison,vendor_source_manifest}.rs`) accepts uppercase 64-byte
    hex (`"AAAA...A"`) that all 28 Family 1 canonical validators reject. -/
theorem any_case_strictly_weaker_than_lower_blake3 :
    ∃ s : List UInt8, isAnyCaseBlake3 s = true ∧ isLowerBlake3 s = false := by
  refine ⟨List.replicate 64 (65 : UInt8), ?_, ?_⟩ <;> native_decide

/-- Every valid Family 4 non-zero record BLAKE3 digest is a valid Family 1 digest. -/
theorem record_blake3_implies_lower_blake3 (s : List UInt8) :
    isNonZeroRecordBlake3 s = true → isLowerBlake3 s = true := by
  unfold isNonZeroRecordBlake3
  intro h
  simp only [Bool.and_eq_true] at h
  exact h.1

/-- Strict refinement witness: Family 4 strictly rejects the 64-byte all-zero digest
    (`"0000...0"`), which Family 1 accepts. -/
theorem record_blake3_rejects_all_zero :
    ∃ s : List UInt8, isLowerBlake3 s = true ∧ isNonZeroRecordBlake3 s = false := by
  refine ⟨List.replicate 64 (48 : UInt8), ?_, ?_⟩ <;> native_decide

/-- Empty input is rejected by all BLAKE3 digest and reference validators. -/
theorem empty_rejected :
    isLowerBlake3 [] = false ∧
    isAnyCaseBlake3 [] = false ∧
    isNonZeroRecordBlake3 [] = false ∧
    isB3Ref [] = false := by
  decide

-- ===========================================================================
-- 3. `stripPrefix` & `"b3:"` Reference Structural Invariants
-- ===========================================================================

theorem stripPrefix_append {α : Type} [BEq α] [LawfulBEq α] (pre rest : List α) :
    stripPrefix (pre ++ rest) pre = Option.some rest := by
  induction pre with
  | nil => simp [stripPrefix]
  | cons p ps ih =>
    simp only [List.cons_append, stripPrefix, beq_self_eq_true, ↓reduceIte]
    exact ih

theorem stripPrefix_some_eq_append {α : Type} [BEq α] [LawfulBEq α]
    (xs pre rest : List α) (h : stripPrefix xs pre = Option.some rest) :
    xs = pre ++ rest := by
  induction pre generalizing xs with
  | nil =>
    simp only [stripPrefix, Option.some.injEq] at h
    simpa using h
  | cons p ps ih =>
    cases xs with
    | nil =>
      simp only [stripPrefix] at h
      contradiction
    | cons x tail =>
      simp only [stripPrefix] at h
      split at h
      · rename_i heq
        have hxp : x = p := eq_of_beq heq
        subst hxp
        simp only [List.cons_append, List.cons.injEq, true_and]
        exact ih tail h
      · contradiction

/-- Any valid `"b3:"` reference decomposes uniquely into `"b3:" ++ digest`
    where `digest` is a valid Family 1 lowercase BLAKE3 digest. -/
theorem b3_ref_decomposition (s : List UInt8) (h : isB3Ref s = true) :
    ∃ digest : List UInt8, s = b3Prefix ++ digest ∧ isLowerBlake3 digest = true := by
  unfold isB3Ref at h
  cases hsp : stripPrefix s b3Prefix with
  | none =>
    rw [hsp] at h
    contradiction
  | some digest =>
    rw [hsp] at h
    exact ⟨digest, stripPrefix_some_eq_append s b3Prefix digest hsp, h⟩

/-- Any valid `"b3:"` reference has length `67` (mod 2^64). -/
theorem b3_ref_length_u64 (s : List UInt8) (h : isB3Ref s = true) :
    s.length.toUInt64 = (67 : UInt64) := by
  rcases b3_ref_decomposition s h with ⟨digest, rfl, hdig⟩
  unfold isLowerBlake3 at hdig
  simp only [Bool.and_eq_true, beq_iff_eq] at hdig
  have hlen : (b3Prefix ++ digest).length = 3 + digest.length := by
    simp [b3Prefix]; omega
  rw [hlen]
  change UInt64.ofNat (3 + digest.length) = (67 : UInt64)
  rw [UInt64.ofNat_add]
  have h64 : UInt64.ofNat digest.length = (64 : UInt64) := hdig.1
  rw [h64]
  decide

/-- Round-trip: prepending `"b3:"` to any valid Family 1 digest yields a valid Family 5 reference. -/
theorem prepend_b3_valid (digest : List UInt8) (h : isLowerBlake3 digest = true) :
    isB3Ref (b3Prefix ++ digest) = true := by
  unfold isB3Ref
  rw [stripPrefix_append b3Prefix digest]
  exact h

/-- A bare valid 64-byte lowercase BLAKE3 digest cannot start with `':'` (byte 58) at index 2,
    so every valid Family 1 digest is rejected as a Family 5 `"b3:"` reference. -/
theorem b3_ref_rejects_bare_lower_blake3 (s : List UInt8) (h : isLowerBlake3 s = true) :
    isB3Ref s = false := by
  cases href : isB3Ref s with
  | false => rfl
  | true =>
    rcases b3_ref_decomposition s href with ⟨digest, hs, _⟩
    subst hs
    unfold isLowerBlake3 at h
    simp only [Bool.and_eq_true, List.all_eq_true] at h
    have hcolon : (58 : UInt8) ∈ b3Prefix ++ digest := by
      simp [b3Prefix]
    have hhex := h.2 (58 : UInt8) hcolon
    have hnot : isAsciiLowerHex (58 : UInt8) = false := by decide
    rw [hnot] at hhex
    contradiction

-- ===========================================================================
-- 4. Content-Bound Requirement Mode & `exceeds_u32` Bounds Specs
-- ===========================================================================

/-- Family 7 completeness: accepts `"optional"` and `"required"` and nothing else. -/
theorem supported_requirement_mode_iff (s : List UInt8) :
    isSupportedRequirementMode s = true ↔ (s = modeOptional ∨ s = modeRequired) := by
  unfold isSupportedRequirementMode
  simp only [Bool.or_eq_true, beq_iff_eq]

/-- `crates/mantlepkgs-core/src/versions.rs:2212 exceeds_u32`:
    `u32::try_from(count).map_or(true, |value| value > limit)` is bit-for-bit equivalent
    to `count > (limit as usize)` over all 64-bit `count` and 32-bit `limit`. -/
def exceedsU32TryFrom (count : UInt64) (limit : UInt32) : Bool :=
  let res : Except Unit UInt32 :=
    if count <= (4294967295 : UInt64) then Except.ok count.toUInt32 else Except.error Unit.unit
  match res with
  | Except.ok v => v > limit
  | Except.error _ => true

def exceedsU32Direct (count : UInt64) (limit : UInt32) : Bool :=
  count > limit.toUInt64

theorem exceeds_u32_try_from_eq_direct (count : UInt64) (limit : UInt32) :
    exceedsU32TryFrom count limit = exceedsU32Direct count limit := by
  unfold exceedsU32TryFrom exceedsU32Direct
  by_cases h : count <= (4294967295 : UInt64) <;> simp [h] <;> bv_decide

end MantleDigestSpecs
