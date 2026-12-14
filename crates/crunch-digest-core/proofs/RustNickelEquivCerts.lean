-- Auto-generated Lean 4 Rust <-> Nickel equivalence/drift probe synthesized by `vein`.
import Std.Tactic.BVDecide

set_option linter.unusedVariables false

-- Rust vein-w28-repro/crates/crunch-digest-core/src/lib.rs:5 valid_digest ≡ Nickel vein-w28-repro/cairn-policy/contracts.ncl:29 Blake3HexContract
namespace VeinRustNickel_001_Blake3HexContract

def __vein_rust (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_nickel (s : (List UInt8)) : Bool :=
  ((((s).length.toUInt64) == (64 : UInt64)) && ((s).all (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8)))))))

theorem equiv_valid_digest_Blake3HexContract (arg_0 : (List UInt8)) :
    __vein_rust arg_0 = __vein_nickel arg_0 := by
  unfold __vein_rust __vein_nickel
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8))))) by funext __vein_x; first | (revert __vein_x; decide) | decide | grind | bv_decide (config := { acNf := true }) | bv_decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind)
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (try dsimp only; repeat split; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind) | bv_decide (config := { acNf := true }) | bv_decide)

end VeinRustNickel_001_Blake3HexContract

-- Rust vein-w28-repro/src/rust_plan.rs:4403 is_lowercase_sha256_hex ≡ Nickel vein-w28-repro/cairn-policy/contracts.ncl:29 Blake3HexContract
namespace VeinRustNickel_002_Blake3HexContract

def __vein_rust (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_nickel (s : (List UInt8)) : Bool :=
  ((((s).length.toUInt64) == (64 : UInt64)) && ((s).all (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8)))))))

theorem equiv_is_lowercase_sha256_hex_Blake3HexContract (arg_0 : (List UInt8)) :
    __vein_rust arg_0 = __vein_nickel arg_0 := by
  unfold __vein_rust __vein_nickel
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8))))) by funext __vein_x; first | (revert __vein_x; decide) | decide | grind | bv_decide (config := { acNf := true }) | bv_decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind)
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (try dsimp only; repeat split; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind) | bv_decide (config := { acNf := true }) | bv_decide)

end VeinRustNickel_002_Blake3HexContract

-- Rust vein-w28-repro/crates/crunch-digest-core/src/lib.rs:5 valid_digest ≡ Nickel vein-w28-repro/cairn-policy/lifecycle-store-contracts.ncl:31 Blake3Hex
namespace VeinRustNickel_003_Blake3Hex

def __vein_rust (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_nickel (s : (List UInt8)) : Bool :=
  ((((s).length.toUInt64) == (64 : UInt64)) && ((s).all (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8)))))))

theorem equiv_valid_digest_Blake3Hex (arg_0 : (List UInt8)) :
    __vein_rust arg_0 = __vein_nickel arg_0 := by
  unfold __vein_rust __vein_nickel
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8))))) by funext __vein_x; first | (revert __vein_x; decide) | decide | grind | bv_decide (config := { acNf := true }) | bv_decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind)
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (try dsimp only; repeat split; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind) | bv_decide (config := { acNf := true }) | bv_decide)

end VeinRustNickel_003_Blake3Hex

-- Rust vein-w28-repro/src/rust_plan.rs:4403 is_lowercase_sha256_hex ≡ Nickel vein-w28-repro/cairn-policy/lifecycle-store-contracts.ncl:31 Blake3Hex
namespace VeinRustNickel_004_Blake3Hex

def __vein_rust (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_nickel (s : (List UInt8)) : Bool :=
  ((((s).length.toUInt64) == (64 : UInt64)) && ((s).all (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8)))))))

theorem equiv_is_lowercase_sha256_hex_Blake3Hex (arg_0 : (List UInt8)) :
    __vein_rust arg_0 = __vein_nickel arg_0 := by
  unfold __vein_rust __vein_nickel
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8))))) by funext __vein_x; first | (revert __vein_x; decide) | decide | grind | bv_decide (config := { acNf := true }) | bv_decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind)
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (try dsimp only; repeat split; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind) | bv_decide (config := { acNf := true }) | bv_decide)

end VeinRustNickel_004_Blake3Hex

-- Rust vein-w28-repro/crates/crunch-digest-core/src/lib.rs:5 valid_digest ≡ Nickel vein-w28-repro/config/source-review/contracts.ncl:8 Digest
namespace VeinRustNickel_005_Digest

def __vein_rust (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_nickel (s : (List UInt8)) : Bool :=
  ((((s).length.toUInt64) == (64 : UInt64)) && ((s).all (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8)))))))

theorem equiv_valid_digest_Digest (arg_0 : (List UInt8)) :
    __vein_rust arg_0 = __vein_nickel arg_0 := by
  unfold __vein_rust __vein_nickel
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8))))) by funext __vein_x; first | (revert __vein_x; decide) | decide | grind | bv_decide (config := { acNf := true }) | bv_decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind)
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (try dsimp only; repeat split; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind) | bv_decide (config := { acNf := true }) | bv_decide)

end VeinRustNickel_005_Digest

-- Rust vein-w28-repro/src/rust_plan.rs:4403 is_lowercase_sha256_hex ≡ Nickel vein-w28-repro/config/source-review/contracts.ncl:8 Digest
namespace VeinRustNickel_006_Digest

def __vein_rust (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_nickel (s : (List UInt8)) : Bool :=
  ((((s).length.toUInt64) == (64 : UInt64)) && ((s).all (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8)))))))

theorem equiv_is_lowercase_sha256_hex_Digest (arg_0 : (List UInt8)) :
    __vein_rust arg_0 = __vein_nickel arg_0 := by
  unfold __vein_rust __vein_nickel
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8))))) by funext __vein_x; first | (revert __vein_x; decide) | decide | grind | bv_decide (config := { acNf := true }) | bv_decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind)
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (try dsimp only; repeat split; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind) | bv_decide (config := { acNf := true }) | bv_decide)

end VeinRustNickel_006_Digest

-- Rust vein-w28-repro/crates/crunch-digest-core/src/lib.rs:5 valid_digest ≡ Nickel vein-w28-repro/contracts/vein_shared.ncl:3 Blake3
namespace VeinRustNickel_007_Blake3

def __vein_rust (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_nickel (s : (List UInt8)) : Bool :=
  ((((s).length.toUInt64) == (64 : UInt64)) && ((s).all (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8)))))))

theorem equiv_valid_digest_Blake3 (arg_0 : (List UInt8)) :
    __vein_rust arg_0 = __vein_nickel arg_0 := by
  unfold __vein_rust __vein_nickel
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8))))) by funext __vein_x; first | (revert __vein_x; decide) | decide | grind | bv_decide (config := { acNf := true }) | bv_decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind)
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (try dsimp only; repeat split; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind) | bv_decide (config := { acNf := true }) | bv_decide)

end VeinRustNickel_007_Blake3

-- Rust vein-w28-repro/crates/crunch-digest-core/src/lib.rs:5 valid_digest ≡ Nickel vein-w28-repro/mantlepkgs/contracts.ncl:5 Blake3
namespace VeinRustNickel_008_Blake3

def __vein_rust (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_nickel (s : (List UInt8)) : Bool :=
  ((((s).length.toUInt64) == (64 : UInt64)) && ((s).all (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8)))))))

theorem equiv_valid_digest_Blake3 (arg_0 : (List UInt8)) :
    __vein_rust arg_0 = __vein_nickel arg_0 := by
  unfold __vein_rust __vein_nickel
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8))))) by funext __vein_x; first | (revert __vein_x; decide) | decide | grind | bv_decide (config := { acNf := true }) | bv_decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind)
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (try dsimp only; repeat split; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind) | bv_decide (config := { acNf := true }) | bv_decide)

end VeinRustNickel_008_Blake3

-- Rust vein-w28-repro/crates/crunch-spacewasm-core/src/profile.rs:471 is_git_revision ≡ Nickel vein-w28-repro/mantlepkgs/versions/contracts.ncl:18 ExactRevision
namespace VeinRustNickel_009_ExactRevision

def __vein_rust (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (40 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_nickel (s : (List UInt8)) : Bool :=
  ((((s).length.toUInt64) == (40 : UInt64)) && ((s).all (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8)))))))

theorem equiv_is_git_revision_ExactRevision (arg_0 : (List UInt8)) :
    __vein_rust arg_0 = __vein_nickel arg_0 := by
  unfold __vein_rust __vein_nickel
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8))))) by funext __vein_x; first | (revert __vein_x; decide) | decide | grind | bv_decide (config := { acNf := true }) | bv_decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind)
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (try dsimp only; repeat split; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind) | bv_decide (config := { acNf := true }) | bv_decide)

end VeinRustNickel_009_ExactRevision

-- Rust vein-w28-repro/crates/crunch-digest-core/src/lib.rs:5 valid_digest ≡ Nickel vein-w28-repro/mantlepkgs/versions/contracts.ncl:6 RequiredBlake3
namespace VeinRustNickel_010_RequiredBlake3

def __vein_rust (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_nickel (s : (List UInt8)) : Bool :=
  ((((s).length.toUInt64) == (64 : UInt64)) && ((s).all (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8)))))))

theorem equiv_valid_digest_RequiredBlake3 (arg_0 : (List UInt8)) :
    __vein_rust arg_0 = __vein_nickel arg_0 := by
  unfold __vein_rust __vein_nickel
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8))))) by funext __vein_x; first | (revert __vein_x; decide) | decide | grind | bv_decide (config := { acNf := true }) | bv_decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind)
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (try dsimp only; repeat split; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind) | bv_decide (config := { acNf := true }) | bv_decide)

end VeinRustNickel_010_RequiredBlake3

-- Rust vein-w28-repro/crates/crunch-digest-core/src/lib.rs:5 valid_digest ≡ Nickel vein-w28-repro/packages/spacewasm-reference/profile.ncl:5 blake3
namespace VeinRustNickel_011_blake3

def __vein_rust (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_nickel (s : (List UInt8)) : Bool :=
  ((((s).length.toUInt64) == (64 : UInt64)) && ((s).all (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8)))))))

theorem equiv_valid_digest_blake3 (arg_0 : (List UInt8)) :
    __vein_rust arg_0 = __vein_nickel arg_0 := by
  unfold __vein_rust __vein_nickel
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8))))) by funext __vein_x; first | (revert __vein_x; decide) | decide | grind | bv_decide (config := { acNf := true }) | bv_decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind)
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (try dsimp only; repeat split; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind) | bv_decide (config := { acNf := true }) | bv_decide)

end VeinRustNickel_011_blake3

-- Rust vein-w28-repro/crates/crunch-spacewasm-core/src/profile.rs:471 is_git_revision ≡ Nickel vein-w28-repro/packages/spacewasm-reference/profile.ncl:8 git_revision
namespace VeinRustNickel_012_git_revision

def __vein_rust (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (40 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_nickel (s : (List UInt8)) : Bool :=
  ((((s).length.toUInt64) == (40 : UInt64)) && ((s).all (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8)))))))

theorem equiv_is_git_revision_git_revision (arg_0 : (List UInt8)) :
    __vein_rust arg_0 = __vein_nickel arg_0 := by
  unfold __vein_rust __vein_nickel
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => (((b >= (48 : UInt8)) && (b <= (57 : UInt8))) || ((b >= (97 : UInt8)) && (b <= (102 : UInt8))))) by funext __vein_x; first | (revert __vein_x; decide) | decide | grind | bv_decide (config := { acNf := true }) | bv_decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind)
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (try dsimp only; repeat split; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | (have __vein_nz : ∀ (n : UInt64), (n > (0 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); have __vein_ge1 : ∀ (n : UInt64), (n >= (1 : UInt64)) = (!(n == (0 : UInt64))) := by (intro n; first | grind | omega); grind) | bv_decide (config := { acNf := true }) | bv_decide)

end VeinRustNickel_012_git_revision
