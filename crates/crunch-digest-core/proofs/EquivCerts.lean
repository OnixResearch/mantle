-- Auto-generated Lean 4 equivalence proof bundle synthesized by `vein --find-algo-equiv`.
import Std.Tactic.BVDecide

set_option linter.unusedVariables false

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-action-result-core/src/artifact_auth.rs:362 valid_digest
namespace VeinEquiv_001_valid_digest_valid_digest

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_valid_digest_valid_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_001_valid_digest_valid_digest

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-build/src/artifact_auth.rs:914 valid_digest
namespace VeinEquiv_002_valid_digest_valid_digest

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_valid_digest_valid_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_002_valid_digest_valid_digest

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-build/src/distributed/remote_failure_debug.rs:1169 is_blake3_hex_digest
namespace VeinEquiv_003_valid_digest_is_blake3_hex_digest

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_m1 : UInt8 := byte; (if ((__vein_m1 >= (97 : UInt8)) && (__vein_m1 <= (102 : UInt8))) then true else false))))))

theorem vein_equiv_valid_digest_is_blake3_hex_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_m1 : UInt8 := byte; (if ((__vein_m1 >= (97 : UInt8)) && (__vein_m1 <= (102 : UInt8))) then true else false)))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_003_valid_digest_is_blake3_hex_digest

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-build/src/distributed/remote_resources.rs:1048 is_blake3_digest
namespace VeinEquiv_004_valid_digest_is_blake3_digest

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_m1 : UInt8 := byte; (if ((__vein_m1 >= (97 : UInt8)) && (__vein_m1 <= (102 : UInt8))) then true else false))))))

theorem vein_equiv_valid_digest_is_blake3_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_m1 : UInt8 := byte; (if ((__vein_m1 >= (97 : UInt8)) && (__vein_m1 <= (102 : UInt8))) then true else false)))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_004_valid_digest_is_blake3_digest

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-build/src/workspace.rs:1326 is_blake3_hex
namespace VeinEquiv_005_valid_digest_is_blake3_hex

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_valid_digest_is_blake3_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_005_valid_digest_is_blake3_hex

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-eval/src/eval_cache.rs:910 is_valid_blake3_hex
namespace VeinEquiv_006_valid_digest_is_valid_blake3_hex

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => (let __vein_m0 : UInt8 := byte; (if (((__vein_m0 >= (48 : UInt8)) && (__vein_m0 <= (57 : UInt8))) || ((__vein_m0 >= (97 : UInt8)) && (__vein_m0 <= (102 : UInt8)))) then true else false)))))

theorem vein_equiv_valid_digest_is_valid_blake3_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => (let __vein_m0 : UInt8 := byte; (if (((__vein_m0 >= (48 : UInt8)) && (__vein_m0 <= (57 : UInt8))) || ((__vein_m0 >= (97 : UInt8)) && (__vein_m0 <= (102 : UInt8)))) then true else false))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_006_valid_digest_is_valid_blake3_hex

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-fpga-core/src/lib.rs:218 is_digest
namespace VeinEquiv_007_valid_digest_is_digest

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun c : UInt8 => ((let __vein_ch0 : UInt8 := c; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := c; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_is_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun c : UInt8 => ((let __vein_ch0 : UInt8 := c; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := c; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_007_valid_digest_is_digest

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-release-core/src/cairn_handoff.rs:605 valid_blake3
namespace VeinEquiv_008_valid_digest_valid_blake3

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_valid_blake3 (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_008_valid_digest_valid_blake3

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-release-core/src/chapter_transport.rs:754 is_blake3_hex
namespace VeinEquiv_009_valid_digest_is_blake3_hex

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_is_blake3_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_009_valid_digest_is_blake3_hex

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-remote-core/src/attempt.rs:1187 is_blake3_hex_digest
namespace VeinEquiv_010_valid_digest_is_blake3_hex_digest

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_is_blake3_hex_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_010_valid_digest_is_blake3_hex_digest

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-remote-core/src/attempt_log.rs:667 digest_is_valid
namespace VeinEquiv_011_valid_digest_digest_is_valid

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_valid_digest_digest_is_valid (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_011_valid_digest_digest_is_valid

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-remote-core/src/demand.rs:221 is_digest
namespace VeinEquiv_012_valid_digest_is_digest

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_is_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_012_valid_digest_is_digest

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-remote-core/src/output.rs:356 is_blake3_hex_digest
namespace VeinEquiv_013_valid_digest_is_blake3_hex_digest

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_valid_digest_is_blake3_hex_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_013_valid_digest_is_blake3_hex_digest

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-remote-core/src/trellis_projection.rs:198 valid_digest
namespace VeinEquiv_014_valid_digest_valid_digest

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_valid_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_014_valid_digest_valid_digest

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-rust-cache-core/src/cas_http.rs:683 is_valid_iroh_endpoint_hex
namespace VeinEquiv_015_valid_digest_is_valid_iroh_endpoint_hex

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (raw : (List UInt8)) : Bool :=
  ((((raw).length.toUInt64) == (64 : UInt64)) && ((raw).all (fun byte : UInt8 => (let __vein_m0 : UInt8 := byte; (if (((__vein_m0 >= (48 : UInt8)) && (__vein_m0 <= (57 : UInt8))) || ((__vein_m0 >= (97 : UInt8)) && (__vein_m0 <= (102 : UInt8)))) then true else false)))))

theorem vein_equiv_valid_digest_is_valid_iroh_endpoint_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => (let __vein_m0 : UInt8 := byte; (if (((__vein_m0 >= (48 : UInt8)) && (__vein_m0 <= (57 : UInt8))) || ((__vein_m0 >= (97 : UInt8)) && (__vein_m0 <= (102 : UInt8)))) then true else false))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_015_valid_digest_is_valid_iroh_endpoint_hex

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-rust-cache-core/src/cc.rs:453 valid_digest
namespace VeinEquiv_016_valid_digest_valid_digest

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (text : (List UInt8)) : Bool :=
  ((((text).length.toUInt64) == (64 : UInt64)) && ((text).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_valid_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_016_valid_digest_valid_digest

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-rust-cache/src/cc.rs:112 valid_digest
namespace VeinEquiv_017_valid_digest_valid_digest

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_valid_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_017_valid_digest_valid_digest

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-service-readiness-core/src/admission.rs:344 valid_digest
namespace VeinEquiv_018_valid_digest_valid_digest

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_valid_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_018_valid_digest_valid_digest

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-test-core/src/lib.rs:173 hex
namespace VeinEquiv_019_valid_digest_hex

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := b; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_valid_digest_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := b; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_019_valid_digest_hex

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/crunch-zephyr-core/src/lib.rs:116 digest
namespace VeinEquiv_020_valid_digest_digest

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_020_valid_digest_digest

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/mantle-application-contract/src/remote_execution.rs:337 is_digest
namespace VeinEquiv_021_valid_digest_is_digest

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_is_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_021_valid_digest_is_digest

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/mantlepkgs-core/src/updates.rs:2483 is_blake3
namespace VeinEquiv_022_valid_digest_is_blake3

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_is_blake3 (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_022_valid_digest_is_blake3

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/crates/mantlepkgs-core/src/versions.rs:2204 is_blake3
namespace VeinEquiv_023_valid_digest_is_blake3

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))))

theorem vein_equiv_valid_digest_is_blake3 (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_023_valid_digest_is_blake3

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/src/cargo_import.rs:1423 is_sha256_hex
namespace VeinEquiv_024_valid_digest_is_sha256_hex

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_valid_digest_is_sha256_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_024_valid_digest_is_sha256_hex

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/src/foreign_executable_plan.rs:1264 is_blake3_hex
namespace VeinEquiv_025_valid_digest_is_blake3_hex

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_is_blake3_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_025_valid_digest_is_blake3_hex

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/src/offline_cargo.rs:686 is_blake3_hex
namespace VeinEquiv_026_valid_digest_is_blake3_hex

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_valid_digest_is_blake3_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_026_valid_digest_is_blake3_hex

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/src/source_built_fixed_point_dev_cache.rs:236 is_lower_hex_digest
namespace VeinEquiv_027_valid_digest_is_lower_hex_digest

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_is_lower_hex_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_027_valid_digest_is_lower_hex_digest

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 valid_digest ≡ vein-w24-refresh/src/source_built_fixed_point_resume.rs:253 is_lower_hex_digest
namespace VeinEquiv_028_valid_digest_is_lower_hex_digest

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let expected_length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == expected_length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_is_lower_hex_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_028_valid_digest_is_lower_hex_digest

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_lower_hex ≡ vein-w24-refresh/crates/crunch-kernelscript-core/src/digest.rs:156 is_lower_hex
namespace VeinEquiv_029_is_lower_hex_is_lower_hex

def __vein_left (value : (List UInt8)) (expected_length : UInt64) : Bool :=
  ((((value).length.toUInt64) == expected_length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) (expected_length : UInt64) : Bool :=
  ((((value).length.toUInt64) == expected_length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_is_lower_hex_is_lower_hex (arg_0 : (List UInt8)) (arg_1 : UInt64) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_029_is_lower_hex_is_lower_hex

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_lower_hex ≡ vein-w24-refresh/crates/crunch-kernelscript-core/src/profile.rs:645 lower_hex
namespace VeinEquiv_030_is_lower_hex_lower_hex

def __vein_left (value : (List UInt8)) (expected_length : UInt64) : Bool :=
  ((((value).length.toUInt64) == expected_length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) (length : UInt64) : Bool :=
  ((((value).length.toUInt64) == length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_is_lower_hex_lower_hex (arg_0 : (List UInt8)) (arg_1 : UInt64) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_030_is_lower_hex_lower_hex

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_lower_hex ≡ vein-w24-refresh/crates/crunch-spacewasm-core/src/digest.rs:100 is_lower_hex
namespace VeinEquiv_031_is_lower_hex_is_lower_hex

def __vein_left (value : (List UInt8)) (expected_length : UInt64) : Bool :=
  ((((value).length.toUInt64) == expected_length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) (expected_length : UInt64) : Bool :=
  ((((value).length.toUInt64) == expected_length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_is_lower_hex_is_lower_hex (arg_0 : (List UInt8)) (arg_1 : UInt64) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_031_is_lower_hex_is_lower_hex

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_lower_hex ≡ vein-w24-refresh/crates/crunch-wasm-component-core/src/digest.rs:183 is_lower_hex
namespace VeinEquiv_032_is_lower_hex_is_lower_hex

def __vein_left (value : (List UInt8)) (expected_length : UInt64) : Bool :=
  ((((value).length.toUInt64) == expected_length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) (expected_length : UInt64) : Bool :=
  ((((value).length.toUInt64) == expected_length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_is_lower_hex_is_lower_hex (arg_0 : (List UInt8)) (arg_1 : UInt64) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_032_is_lower_hex_is_lower_hex

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_lower_hex ≡ vein-w24-refresh/crates/mantle-cargo-build-bundle-core/src/lib.rs:745 is_hex
namespace VeinEquiv_033_is_lower_hex_is_hex

def __vein_left (value : (List UInt8)) (expected_length : UInt64) : Bool :=
  ((((value).length.toUInt64) == expected_length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) (bytes : UInt64) : Bool :=
  ((((value).length.toUInt64) == bytes) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_is_lower_hex_is_hex (arg_0 : (List UInt8)) (arg_1 : UInt64) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_033_is_lower_hex_is_hex

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_lower_hex ≡ vein-w24-refresh/crates/mantlepkgs-core/src/domains.rs:2107 is_lower_hex_length
namespace VeinEquiv_034_is_lower_hex_is_lower_hex_length

def __vein_left (value : (List UInt8)) (expected_length : UInt64) : Bool :=
  ((((value).length.toUInt64) == expected_length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) (length : UInt64) : Bool :=
  ((((value).length.toUInt64) == length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_is_lower_hex_is_lower_hex_length (arg_0 : (List UInt8)) (arg_1 : UInt64) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_034_is_lower_hex_is_lower_hex_length

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_lower_hex ≡ vein-w24-refresh/crates/mantlepkgs-core/src/manifest.rs:450 is_lower_hex_length
namespace VeinEquiv_035_is_lower_hex_is_lower_hex_length

def __vein_left (value : (List UInt8)) (expected_length : UInt64) : Bool :=
  ((((value).length.toUInt64) == expected_length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) (length : UInt64) : Bool :=
  ((((value).length.toUInt64) == length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_is_lower_hex_is_lower_hex_length (arg_0 : (List UInt8)) (arg_1 : UInt64) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_035_is_lower_hex_is_lower_hex_length

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_lower_hex ≡ vein-w24-refresh/crates/mantlepkgs-core/src/versions.rs:2208 is_lower_hex
namespace VeinEquiv_036_is_lower_hex_is_lower_hex

def __vein_left (value : (List UInt8)) (expected_length : UInt64) : Bool :=
  ((((value).length.toUInt64) == expected_length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) (length : UInt64) : Bool :=
  ((((value).length.toUInt64) == length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_is_lower_hex_is_lower_hex (arg_0 : (List UInt8)) (arg_1 : UInt64) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_036_is_lower_hex_is_lower_hex

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_lower_hex ≡ vein-w24-refresh/src/oci_projection.rs:526 lower_hex
namespace VeinEquiv_037_is_lower_hex_lower_hex

def __vein_left (value : (List UInt8)) (expected_length : UInt64) : Bool :=
  ((((value).length.toUInt64) == expected_length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) (length : UInt64) : Bool :=
  ((((value).length.toUInt64) == length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_is_lower_hex_lower_hex (arg_0 : (List UInt8)) (arg_1 : UInt64) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_037_is_lower_hex_lower_hex

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 exceeds_u32_limit ≡ vein-w24-refresh/crates/mantle-rust-plan-core/src/model.rs:559 count_exceeds
namespace VeinEquiv_038_exceeds_u32_limit_count_exceeds

def __vein_left (count : UInt64) (limit : UInt32) : Bool :=
  (match (let __vein_tf0 : UInt64 := count; (if ((__vein_tf0 <= (4294967295 : UInt64))) then (Except.ok (__vein_tf0).toUInt32 : (Except Unit UInt32)) else (Except.error Unit.unit : (Except Unit UInt32)))) with | Except.ok __vein_v1 => (let value : UInt32 := __vein_v1; (value > limit)) | Except.error _ => true)

def __vein_right (count_items : UInt64) (maximum_items : UInt32) : Bool :=
  (let __vein_m1 : (Except Unit UInt32) := (let __vein_tf0 : UInt64 := count_items; (if ((__vein_tf0 <= (4294967295 : UInt64))) then (Except.ok (__vein_tf0).toUInt32 : (Except Unit UInt32)) else (Except.error Unit.unit : (Except Unit UInt32)))); (match __vein_m1 with | Except.ok __vein_v2 => (let count_items_1 : UInt32 := __vein_v2; (count_items_1 > maximum_items)) | Except.error __vein_e3 => true))

theorem vein_equiv_exceeds_u32_limit_count_exceeds (arg_0 : UInt64) (arg_1 : UInt32) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  first
  | with_reducible rfl
  | rfl
  | ac_rfl
  | grind
  | decide
  | omega
  | simp
  | bv_decide (config := { acNf := true })
  | bv_decide

end VeinEquiv_038_exceeds_u32_limit_count_exceeds

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 exceeds_u32_limit ≡ vein-w24-refresh/crates/mantlepkgs-core/src/catalog.rs:1193 exceeds_u32_limit
namespace VeinEquiv_039_exceeds_u32_limit_exceeds_u32_limit

def __vein_left (count : UInt64) (limit : UInt32) : Bool :=
  (match (let __vein_tf0 : UInt64 := count; (if ((__vein_tf0 <= (4294967295 : UInt64))) then (Except.ok (__vein_tf0).toUInt32 : (Except Unit UInt32)) else (Except.error Unit.unit : (Except Unit UInt32)))) with | Except.ok __vein_v1 => (let value : UInt32 := __vein_v1; (value > limit)) | Except.error _ => true)

def __vein_right (observed_items : UInt64) (limit_items : UInt32) : Bool :=
  (let __vein_m1 : (Except Unit UInt32) := (let __vein_tf0 : UInt64 := observed_items; (if ((__vein_tf0 <= (4294967295 : UInt64))) then (Except.ok (__vein_tf0).toUInt32 : (Except Unit UInt32)) else (Except.error Unit.unit : (Except Unit UInt32)))); (match __vein_m1 with | Except.ok __vein_v2 => (let observed_items_u32 : UInt32 := __vein_v2; (observed_items_u32 > limit_items)) | Except.error __vein_e3 => true))

theorem vein_equiv_exceeds_u32_limit_exceeds_u32_limit (arg_0 : UInt64) (arg_1 : UInt32) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  first
  | with_reducible rfl
  | rfl
  | ac_rfl
  | grind
  | decide
  | omega
  | simp
  | bv_decide (config := { acNf := true })
  | bv_decide

end VeinEquiv_039_exceeds_u32_limit_exceeds_u32_limit

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 exceeds_u32_limit ≡ vein-w24-refresh/crates/mantlepkgs-core/src/manifest.rs:454 exceeds_u32_limit
namespace VeinEquiv_040_exceeds_u32_limit_exceeds_u32_limit

def __vein_left (count : UInt64) (limit : UInt32) : Bool :=
  (match (let __vein_tf0 : UInt64 := count; (if ((__vein_tf0 <= (4294967295 : UInt64))) then (Except.ok (__vein_tf0).toUInt32 : (Except Unit UInt32)) else (Except.error Unit.unit : (Except Unit UInt32)))) with | Except.ok __vein_v1 => (let value : UInt32 := __vein_v1; (value > limit)) | Except.error _ => true)

def __vein_right (observed_items : UInt64) (limit_items : UInt32) : Bool :=
  (let __vein_m1 : (Except Unit UInt32) := (let __vein_tf0 : UInt64 := observed_items; (if ((__vein_tf0 <= (4294967295 : UInt64))) then (Except.ok (__vein_tf0).toUInt32 : (Except Unit UInt32)) else (Except.error Unit.unit : (Except Unit UInt32)))); (match __vein_m1 with | Except.ok __vein_v2 => (let observed_items_u32 : UInt32 := __vein_v2; (observed_items_u32 > limit_items)) | Except.error __vein_e3 => true))

theorem vein_equiv_exceeds_u32_limit_exceeds_u32_limit (arg_0 : UInt64) (arg_1 : UInt32) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  first
  | with_reducible rfl
  | rfl
  | ac_rfl
  | grind
  | decide
  | omega
  | simp
  | bv_decide (config := { acNf := true })
  | bv_decide

end VeinEquiv_040_exceeds_u32_limit_exceeds_u32_limit

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 exceeds_u32_limit ≡ vein-w24-refresh/crates/mantlepkgs-core/src/versions.rs:2212 exceeds_u32
namespace VeinEquiv_041_exceeds_u32_limit_exceeds_u32

def __vein_left (count : UInt64) (limit : UInt32) : Bool :=
  (match (let __vein_tf0 : UInt64 := count; (if ((__vein_tf0 <= (4294967295 : UInt64))) then (Except.ok (__vein_tf0).toUInt32 : (Except Unit UInt32)) else (Except.error Unit.unit : (Except Unit UInt32)))) with | Except.ok __vein_v1 => (let value : UInt32 := __vein_v1; (value > limit)) | Except.error _ => true)

def __vein_right (count : UInt64) (limit : UInt32) : Bool :=
  (match (let __vein_tf0 : UInt64 := count; (if ((__vein_tf0 <= (4294967295 : UInt64))) then (Except.ok (__vein_tf0).toUInt32 : (Except Unit UInt32)) else (Except.error Unit.unit : (Except Unit UInt32)))) with | Except.ok __vein_v1 => (let value : UInt32 := __vein_v1; (value > limit)) | Except.error _ => true)

theorem vein_equiv_exceeds_u32_limit_exceeds_u32 (arg_0 : UInt64) (arg_1 : UInt32) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  first
  | with_reducible rfl
  | rfl
  | ac_rfl
  | grind
  | decide
  | omega
  | simp
  | bv_decide (config := { acNf := true })
  | bv_decide

end VeinEquiv_041_exceeds_u32_limit_exceeds_u32

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 usize_limit_from_u32 ≡ vein-w24-refresh/crates/crunch-attestation/src/discovery.rs:216 usize_limit_from_u32
namespace VeinEquiv_042_usize_limit_from_u32_usize_limit_from_u32

def __vein_left (value : UInt32) : UInt64 :=
  (let __vein_m1 : (Except Unit UInt64) := (let __vein_tf0 : UInt32 := value; (Except.ok (__vein_tf0).toUInt64 : (Except Unit UInt64))); (match __vein_m1 with | Except.ok __vein_v2 => (let converted : UInt64 := __vein_v2; converted) | Except.error __vein_e3 => (18446744073709551615 : UInt64)))

def __vein_right (limit : UInt32) : UInt64 :=
  (let __vein_m1 : (Except Unit UInt64) := (let __vein_tf0 : UInt32 := limit; (Except.ok (__vein_tf0).toUInt64 : (Except Unit UInt64))); (match __vein_m1 with | Except.ok __vein_v2 => (let value : UInt64 := __vein_v2; value) | Except.error __vein_e3 => (18446744073709551615 : UInt64)))

theorem vein_equiv_usize_limit_from_u32_usize_limit_from_u32 (arg_0 : UInt32) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  first
  | with_reducible rfl
  | rfl
  | ac_rfl
  | grind
  | decide
  | omega
  | simp
  | bv_decide (config := { acNf := true })
  | bv_decide

end VeinEquiv_042_usize_limit_from_u32_usize_limit_from_u32

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 usize_limit_from_u32 ≡ vein-w24-refresh/crates/crunch-eval/src/session.rs:653 usize_from_u32
namespace VeinEquiv_043_usize_limit_from_u32_usize_from_u32

def __vein_left (value : UInt32) : UInt64 :=
  (let __vein_m1 : (Except Unit UInt64) := (let __vein_tf0 : UInt32 := value; (Except.ok (__vein_tf0).toUInt64 : (Except Unit UInt64))); (match __vein_m1 with | Except.ok __vein_v2 => (let converted : UInt64 := __vein_v2; converted) | Except.error __vein_e3 => (18446744073709551615 : UInt64)))

def __vein_right (value : UInt32) : UInt64 :=
  (let __vein_m1 : (Except Unit UInt64) := (let __vein_tf0 : UInt32 := value; (Except.ok (__vein_tf0).toUInt64 : (Except Unit UInt64))); (match __vein_m1 with | Except.ok __vein_v2 => (let converted : UInt64 := __vein_v2; converted) | Except.error __vein_e3 => (18446744073709551615 : UInt64)))

theorem vein_equiv_usize_limit_from_u32_usize_from_u32 (arg_0 : UInt32) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  first
  | with_reducible rfl
  | rfl
  | ac_rfl
  | grind
  | decide
  | omega
  | simp
  | bv_decide (config := { acNf := true })
  | bv_decide

end VeinEquiv_043_usize_limit_from_u32_usize_from_u32

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 usize_limit_from_u32 ≡ vein-w24-refresh/crates/crunch-shell-core/src/plan.rs:135 usize_limit_from_u32
namespace VeinEquiv_044_usize_limit_from_u32_usize_limit_from_u32

def __vein_left (value : UInt32) : UInt64 :=
  (let __vein_m1 : (Except Unit UInt64) := (let __vein_tf0 : UInt32 := value; (Except.ok (__vein_tf0).toUInt64 : (Except Unit UInt64))); (match __vein_m1 with | Except.ok __vein_v2 => (let converted : UInt64 := __vein_v2; converted) | Except.error __vein_e3 => (18446744073709551615 : UInt64)))

def __vein_right (limit : UInt32) : UInt64 :=
  (let __vein_m1 : (Except Unit UInt64) := (let __vein_tf0 : UInt32 := limit; (Except.ok (__vein_tf0).toUInt64 : (Except Unit UInt64))); (match __vein_m1 with | Except.ok __vein_v2 => (let limit_usize : UInt64 := __vein_v2; limit_usize) | Except.error __vein_e3 => (18446744073709551615 : UInt64)))

theorem vein_equiv_usize_limit_from_u32_usize_limit_from_u32 (arg_0 : UInt32) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  first
  | with_reducible rfl
  | rfl
  | ac_rfl
  | grind
  | decide
  | omega
  | simp
  | bv_decide (config := { acNf := true })
  | bv_decide

end VeinEquiv_044_usize_limit_from_u32_usize_limit_from_u32

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 usize_limit_from_u32 ≡ vein-w24-refresh/crates/crunch-shell-core/src/profile.rs:513 usize_limit_from_u32
namespace VeinEquiv_045_usize_limit_from_u32_usize_limit_from_u32

def __vein_left (value : UInt32) : UInt64 :=
  (let __vein_m1 : (Except Unit UInt64) := (let __vein_tf0 : UInt32 := value; (Except.ok (__vein_tf0).toUInt64 : (Except Unit UInt64))); (match __vein_m1 with | Except.ok __vein_v2 => (let converted : UInt64 := __vein_v2; converted) | Except.error __vein_e3 => (18446744073709551615 : UInt64)))

def __vein_right (limit : UInt32) : UInt64 :=
  (let __vein_m1 : (Except Unit UInt64) := (let __vein_tf0 : UInt32 := limit; (Except.ok (__vein_tf0).toUInt64 : (Except Unit UInt64))); (match __vein_m1 with | Except.ok __vein_v2 => (let limit_usize : UInt64 := __vein_v2; limit_usize) | Except.error __vein_e3 => (18446744073709551615 : UInt64)))

theorem vein_equiv_usize_limit_from_u32_usize_limit_from_u32 (arg_0 : UInt32) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  first
  | with_reducible rfl
  | rfl
  | ac_rfl
  | grind
  | decide
  | omega
  | simp
  | bv_decide (config := { acNf := true })
  | bv_decide

end VeinEquiv_045_usize_limit_from_u32_usize_limit_from_u32

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 digest ≡ vein-w24-refresh/crates/crunch-android-core/src/lib.rs:140 valid_record_blake3
namespace VeinEquiv_046_digest_valid_record_blake3

def __vein_left (value : (List UInt8)) : Bool :=
  ((let value_1 : (List UInt8) := value; (let value_2 : (List UInt8) := value_1; (let expected_length : UInt64 := (64 : UInt64); ((((value_2).length.toUInt64) == expected_length) && ((value_2).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))) && ((value).any (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8))))))

def __vein_right (value : (List UInt8)) : Bool :=
  (((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))))) && ((value).any (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8))))))

theorem vein_equiv_digest_valid_record_blake3 (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try simp only [List.any_eq_not_all_not]
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte_1 : UInt8 => !(!(byte_1 == (48 : UInt8)))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8)))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte_1 : UInt8 => !(!(byte_1 == (48 : UInt8)))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte_1 : UInt8 => !(!(byte_1 == (48 : UInt8)))) = (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8)))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8)))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8)))) = (fun byte_1 : UInt8 => !(!(byte_1 == (48 : UInt8)))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try simp only [Bool.not_not]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_046_digest_valid_record_blake3

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 digest ≡ vein-w24-refresh/crates/crunch-esp-idf-core/src/lib.rs:90 digest
namespace VeinEquiv_047_digest_digest

def __vein_left (value : (List UInt8)) : Bool :=
  ((let value_1 : (List UInt8) := value; (let value_2 : (List UInt8) := value_1; (let expected_length : UInt64 := (64 : UInt64); ((((value_2).length.toUInt64) == expected_length) && ((value_2).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))) && ((value).any (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8))))))

def __vein_right (value : (List UInt8)) : Bool :=
  (((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))))) && ((value).any (fun b_1 : UInt8 => (!(b_1 == (48 : UInt8))))))

theorem vein_equiv_digest_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try simp only [List.any_eq_not_all_not]
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b_1 : UInt8 => !(!(b_1 == (48 : UInt8)))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b_1 : UInt8 => (!(b_1 == (48 : UInt8)))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte_1 : UInt8 => !(!(byte_1 == (48 : UInt8)))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte_1 : UInt8 => !(!(byte_1 == (48 : UInt8)))) = (fun b_1 : UInt8 => !(!(b_1 == (48 : UInt8)))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte_1 : UInt8 => !(!(byte_1 == (48 : UInt8)))) = (fun b_1 : UInt8 => (!(b_1 == (48 : UInt8)))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8)))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8)))) = (fun b_1 : UInt8 => !(!(b_1 == (48 : UInt8)))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8)))) = (fun b_1 : UInt8 => (!(b_1 == (48 : UInt8)))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try simp only [Bool.not_not]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_047_digest_digest

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 digest ≡ vein-w24-refresh/crates/crunch-model-conversion-core/src/lib.rs:73 digest
namespace VeinEquiv_048_digest_digest

def __vein_left (value : (List UInt8)) : Bool :=
  ((let value_1 : (List UInt8) := value; (let value_2 : (List UInt8) := value_1; (let expected_length : UInt64 := (64 : UInt64); ((((value_2).length.toUInt64) == expected_length) && ((value_2).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))))) && ((value).any (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8))))))

def __vein_right (value : (List UInt8)) : Bool :=
  (((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))))) && ((value).any (fun b_1 : UInt8 => (!(b_1 == (48 : UInt8))))))

theorem vein_equiv_digest_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try simp only [List.any_eq_not_all_not]
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b_1 : UInt8 => !(!(b_1 == (48 : UInt8)))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b_1 : UInt8 => (!(b_1 == (48 : UInt8)))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte_1 : UInt8 => !(!(byte_1 == (48 : UInt8)))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte_1 : UInt8 => !(!(byte_1 == (48 : UInt8)))) = (fun b_1 : UInt8 => !(!(b_1 == (48 : UInt8)))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte_1 : UInt8 => !(!(byte_1 == (48 : UInt8)))) = (fun b_1 : UInt8 => (!(b_1 == (48 : UInt8)))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8)))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8)))) = (fun b_1 : UInt8 => !(!(b_1 == (48 : UInt8)))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try rw [show (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8)))) = (fun b_1 : UInt8 => (!(b_1 == (48 : UInt8)))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals try simp only [Bool.not_not]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_048_digest_digest

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 identifier ≡ vein-w24-refresh/crates/crunch-cmake-core/src/lib.rs:116 identifier_ref
namespace VeinEquiv_049_identifier_identifier_ref

def __vein_left (value : (List UInt8)) : Bool :=
  (((((!(((value).length.toUInt64) == (0 : UInt64))) && (((value).length.toUInt64) <= (128 : UInt64))) && ((value).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_c1 : UInt8 := b; ((__vein_c1 == (95 : UInt8)) || (__vein_c1 == (43 : UInt8)) || (__vein_c1 == (46 : UInt8)) || (__vein_c1 == (45 : UInt8)))))))) && (!(value == [(46 : UInt8)]))) && (!(value == [(46 : UInt8), (46 : UInt8)])))

def __vein_right (value : (List UInt8)) : Bool :=
  (((((!(((value).length.toUInt64) == (0 : UInt64))) && (((value).length.toUInt64) <= (128 : UInt64))) && ((value).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_c1 : UInt8 := b; ((__vein_c1 == (95 : UInt8)) || (__vein_c1 == (43 : UInt8)) || (__vein_c1 == (46 : UInt8)) || (__vein_c1 == (45 : UInt8)))))))) && (!(value == [(46 : UInt8)]))) && (!(value == [(46 : UInt8), (46 : UInt8)])))

theorem vein_equiv_identifier_identifier_ref (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_049_identifier_identifier_ref

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 identifier ≡ vein-w24-refresh/crates/crunch-gpu-core/src/lib.rs:29 identifier
namespace VeinEquiv_050_identifier_identifier

def __vein_left (value : (List UInt8)) : Bool :=
  (((((!(((value).length.toUInt64) == (0 : UInt64))) && (((value).length.toUInt64) <= (128 : UInt64))) && ((value).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_c1 : UInt8 := b; ((__vein_c1 == (95 : UInt8)) || (__vein_c1 == (43 : UInt8)) || (__vein_c1 == (46 : UInt8)) || (__vein_c1 == (45 : UInt8)))))))) && (!(value == [(46 : UInt8)]))) && (!(value == [(46 : UInt8), (46 : UInt8)])))

def __vein_right (value : (List UInt8)) : Bool :=
  (((((!(((value).length.toUInt64) == (0 : UInt64))) && (((value).length.toUInt64) <= (128 : UInt64))) && ((value).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_c1 : UInt8 := b; ((__vein_c1 == (95 : UInt8)) || (__vein_c1 == (43 : UInt8)) || (__vein_c1 == (46 : UInt8)) || (__vein_c1 == (45 : UInt8)))))))) && (!(value == [(46 : UInt8)]))) && (!(value == [(46 : UInt8), (46 : UInt8)])))

theorem vein_equiv_identifier_identifier (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_050_identifier_identifier

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 identifier ≡ vein-w24-refresh/crates/crunch-zephyr-core/src/lib.rs:333 identifier
namespace VeinEquiv_051_identifier_identifier

def __vein_left (value : (List UInt8)) : Bool :=
  (((((!(((value).length.toUInt64) == (0 : UInt64))) && (((value).length.toUInt64) <= (128 : UInt64))) && ((value).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_c1 : UInt8 := b; ((__vein_c1 == (95 : UInt8)) || (__vein_c1 == (43 : UInt8)) || (__vein_c1 == (46 : UInt8)) || (__vein_c1 == (45 : UInt8)))))))) && (!(value == [(46 : UInt8)]))) && (!(value == [(46 : UInt8), (46 : UInt8)])))

def __vein_right (value : (List UInt8)) : Bool :=
  (((((!(((value).length.toUInt64) == (0 : UInt64))) && (((value).length.toUInt64) <= (128 : UInt64))) && ((value).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_c1 : UInt8 := b; ((__vein_c1 == (95 : UInt8)) || (__vein_c1 == (43 : UInt8)) || (__vein_c1 == (46 : UInt8)) || (__vein_c1 == (45 : UInt8)))))))) && (!(value == [(46 : UInt8)]))) && (!(value == [(46 : UInt8), (46 : UInt8)])))

theorem vein_equiv_identifier_identifier (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_051_identifier_identifier

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_count_above_bound ≡ vein-w24-refresh/crates/crunch-kernelscript-core/src/digest.rs:149 count_above_bound
namespace VeinEquiv_052_is_count_above_bound_count_above_bound

def __vein_left (count_items : UInt64) (maximum_items : UInt32) : Bool :=
  (match (let __vein_tf0 : UInt32 := maximum_items; (Except.ok (__vein_tf0).toUInt64 : (Except Unit UInt64))) with | Except.ok __vein_v1 => (let maximum_items_1 : UInt64 := __vein_v1; (count_items > maximum_items_1)) | Except.error _ => false)

def __vein_right (count : UInt64) (maximum : UInt32) : Bool :=
  (let __vein_m1 : (Except Unit UInt64) := (let __vein_tf0 : UInt32 := maximum; (Except.ok (__vein_tf0).toUInt64 : (Except Unit UInt64))); (match __vein_m1 with | Except.ok __vein_v2 => (let maximum_count : UInt64 := __vein_v2; (count > maximum_count)) | Except.error __vein_e3 => false))

theorem vein_equiv_is_count_above_bound_count_above_bound (arg_0 : UInt64) (arg_1 : UInt32) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  first
  | with_reducible rfl
  | rfl
  | ac_rfl
  | grind
  | decide
  | omega
  | simp
  | bv_decide (config := { acNf := true })
  | bv_decide

end VeinEquiv_052_is_count_above_bound_count_above_bound

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_count_above_bound ≡ vein-w24-refresh/crates/crunch-spacewasm-core/src/digest.rs:104 count_exceeds
namespace VeinEquiv_053_is_count_above_bound_count_exceeds

def __vein_left (count_items : UInt64) (maximum_items : UInt32) : Bool :=
  (match (let __vein_tf0 : UInt32 := maximum_items; (Except.ok (__vein_tf0).toUInt64 : (Except Unit UInt64))) with | Except.ok __vein_v1 => (let maximum_items_1 : UInt64 := __vein_v1; (count_items > maximum_items_1)) | Except.error _ => false)

def __vein_right (count_items : UInt64) (maximum_items : UInt32) : Bool :=
  (match (let __vein_tf0 : UInt32 := maximum_items; (Except.ok (__vein_tf0).toUInt64 : (Except Unit UInt64))) with | Except.ok __vein_v1 => (let maximum_items_1 : UInt64 := __vein_v1; (count_items > maximum_items_1)) | Except.error _ => false)

theorem vein_equiv_is_count_above_bound_count_exceeds (arg_0 : UInt64) (arg_1 : UInt32) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  first
  | with_reducible rfl
  | rfl
  | ac_rfl
  | grind
  | decide
  | omega
  | simp
  | bv_decide (config := { acNf := true })
  | bv_decide

end VeinEquiv_053_is_count_above_bound_count_exceeds

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_count_above_bound ≡ vein-w24-refresh/crates/crunch-wasm-component-core/src/digest.rs:187 is_count_above_bound
namespace VeinEquiv_054_is_count_above_bound_is_count_above_bound

def __vein_left (count_items : UInt64) (maximum_items : UInt32) : Bool :=
  (match (let __vein_tf0 : UInt32 := maximum_items; (Except.ok (__vein_tf0).toUInt64 : (Except Unit UInt64))) with | Except.ok __vein_v1 => (let maximum_items_1 : UInt64 := __vein_v1; (count_items > maximum_items_1)) | Except.error _ => false)

def __vein_right (count : UInt64) (maximum : UInt32) : Bool :=
  (let __vein_m1 : (Except Unit UInt64) := (let __vein_tf0 : UInt32 := maximum; (Except.ok (__vein_tf0).toUInt64 : (Except Unit UInt64))); (match __vein_m1 with | Except.ok __vein_v2 => (let maximum_count : UInt64 := __vein_v2; (count > maximum_count)) | Except.error __vein_e3 => false))

theorem vein_equiv_is_count_above_bound_is_count_above_bound (arg_0 : UInt64) (arg_1 : UInt32) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  first
  | with_reducible rfl
  | rfl
  | ac_rfl
  | grind
  | decide
  | omega
  | simp
  | bv_decide (config := { acNf := true })
  | bv_decide

end VeinEquiv_054_is_count_above_bound_is_count_above_bound

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 literal_segment_is_valid ≡ vein-w24-refresh/crates/crunch-android-core/src/lib.rs:211 safe_store_part
namespace VeinEquiv_055_literal_segment_is_valid_safe_store_part

def __vein_left (segment : (List UInt8)) : Bool :=
  ((((!(((segment).length.toUInt64) == (0 : UInt64))) && (!(segment == [(46 : UInt8)]))) && (!(segment == [(46 : UInt8), (46 : UInt8)]))) && ((segment).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_c1 : UInt8 := byte; ((__vein_c1 == (43 : UInt8)) || (__vein_c1 == (46 : UInt8)) || (__vein_c1 == (95 : UInt8)) || (__vein_c1 == (63 : UInt8)) || (__vein_c1 == (61 : UInt8)) || (__vein_c1 == (45 : UInt8))))))))

def __vein_right (part : (List UInt8)) : Bool :=
  ((((!(((part).length.toUInt64) == (0 : UInt64))) && (!(part == [(46 : UInt8)]))) && (!(part == [(46 : UInt8), (46 : UInt8)]))) && ((part).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_c1 : UInt8 := byte; ((__vein_c1 == (43 : UInt8)) || (__vein_c1 == (46 : UInt8)) || (__vein_c1 == (95 : UInt8)) || (__vein_c1 == (63 : UInt8)) || (__vein_c1 == (61 : UInt8)) || (__vein_c1 == (45 : UInt8))))))))

theorem vein_equiv_literal_segment_is_valid_safe_store_part (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_055_literal_segment_is_valid_safe_store_part

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 literal_segment_is_valid ≡ vein-w24-refresh/crates/crunch-remote-core/src/caveat.rs:362 literal_segment_is_valid
namespace VeinEquiv_056_literal_segment_is_valid_literal_segment_is_valid

def __vein_left (segment : (List UInt8)) : Bool :=
  ((((!(((segment).length.toUInt64) == (0 : UInt64))) && (!(segment == [(46 : UInt8)]))) && (!(segment == [(46 : UInt8), (46 : UInt8)]))) && ((segment).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_c1 : UInt8 := byte; ((__vein_c1 == (43 : UInt8)) || (__vein_c1 == (46 : UInt8)) || (__vein_c1 == (95 : UInt8)) || (__vein_c1 == (63 : UInt8)) || (__vein_c1 == (61 : UInt8)) || (__vein_c1 == (45 : UInt8))))))))

def __vein_right (segment : (List UInt8)) : Bool :=
  ((((!(((segment).length.toUInt64) == (0 : UInt64))) && (!(segment == [(46 : UInt8)]))) && (!(segment == [(46 : UInt8), (46 : UInt8)]))) && ((segment).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_c1 : UInt8 := byte; ((__vein_c1 == (43 : UInt8)) || (__vein_c1 == (46 : UInt8)) || (__vein_c1 == (95 : UInt8)) || (__vein_c1 == (63 : UInt8)) || (__vein_c1 == (61 : UInt8)) || (__vein_c1 == (45 : UInt8))))))))

theorem vein_equiv_literal_segment_is_valid_literal_segment_is_valid (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_056_literal_segment_is_valid_literal_segment_is_valid

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 literal_segment_is_valid ≡ vein-w24-refresh/src/remote_build/attenuated_admission.rs:139 is_filter_segment
namespace VeinEquiv_057_literal_segment_is_valid_is_filter_segment

def __vein_left (segment : (List UInt8)) : Bool :=
  ((((!(((segment).length.toUInt64) == (0 : UInt64))) && (!(segment == [(46 : UInt8)]))) && (!(segment == [(46 : UInt8), (46 : UInt8)]))) && ((segment).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_c1 : UInt8 := byte; ((__vein_c1 == (43 : UInt8)) || (__vein_c1 == (46 : UInt8)) || (__vein_c1 == (95 : UInt8)) || (__vein_c1 == (63 : UInt8)) || (__vein_c1 == (61 : UInt8)) || (__vein_c1 == (45 : UInt8))))))))

def __vein_right (segment : (List UInt8)) : Bool :=
  ((((!(((segment).length.toUInt64) == (0 : UInt64))) && (!(segment == [(46 : UInt8)]))) && (!(segment == [(46 : UInt8), (46 : UInt8)]))) && ((segment).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_c1 : UInt8 := byte; ((__vein_c1 == (43 : UInt8)) || (__vein_c1 == (46 : UInt8)) || (__vein_c1 == (95 : UInt8)) || (__vein_c1 == (63 : UInt8)) || (__vein_c1 == (61 : UInt8)) || (__vein_c1 == (45 : UInt8))))))))

theorem vein_equiv_literal_segment_is_valid_is_filter_segment (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_057_literal_segment_is_valid_is_filter_segment

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 safe_member_ref ≡ vein-w24-refresh/crates/crunch-android-core/src/lib.rs:731 safe_member
namespace VeinEquiv_058_safe_member_ref_safe_member

def __vein_splitByte (xs : List UInt8) (sep : UInt8) : List (List UInt8) :=
  let rec go : List UInt8 → List UInt8 → List (List UInt8)
    | acc, [] => [acc.reverse]
    | acc, b :: rest =>
      if b == sep then acc.reverse :: go [] rest
      else go (b :: acc) rest
  go [] xs

def __vein_left (value : (List UInt8)) : Bool :=
  (((!(((value).length.toUInt64) == (0 : UInt64))) && (((value).length.toUInt64) <= (1024 : UInt64))) && (((__vein_splitByte value (47 : UInt8))).all (fun part : (List UInt8) => ((((!(((part).length.toUInt64) == (0 : UInt64))) && (!(part == [(46 : UInt8)]))) && (!(part == [(46 : UInt8), (46 : UInt8)]))) && ((part).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_m1 : UInt8 := b; (if ((__vein_m1 == (46 : UInt8)) || (__vein_m1 == (95 : UInt8)) || (__vein_m1 == (45 : UInt8)) || (__vein_m1 == (43 : UInt8))) then true else false)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  (((!(((value).length.toUInt64) == (0 : UInt64))) && (((value).length.toUInt64) <= (1024 : UInt64))) && (((__vein_splitByte value (47 : UInt8))).all (fun part : (List UInt8) => ((((!(((part).length.toUInt64) == (0 : UInt64))) && (!(part == [(46 : UInt8)]))) && (!(part == [(46 : UInt8), (46 : UInt8)]))) && ((part).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_m1 : UInt8 := byte; (if ((__vein_m1 == (46 : UInt8)) || (__vein_m1 == (95 : UInt8)) || (__vein_m1 == (45 : UInt8)) || (__vein_m1 == (43 : UInt8))) then true else false)))))))))

theorem vein_equiv_safe_member_ref_safe_member (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun part : (List UInt8) => ((((!(((part).length.toUInt64) == (0 : UInt64))) && (!(part == [(46 : UInt8)]))) && (!(part == [(46 : UInt8), (46 : UInt8)]))) && ((part).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_m1 : UInt8 := b; (if ((__vein_m1 == (46 : UInt8)) || (__vein_m1 == (95 : UInt8)) || (__vein_m1 == (45 : UInt8)) || (__vein_m1 == (43 : UInt8))) then true else false))))))) = (fun part : (List UInt8) => ((((!(((part).length.toUInt64) == (0 : UInt64))) && (!(part == [(46 : UInt8)]))) && (!(part == [(46 : UInt8), (46 : UInt8)]))) && ((part).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_m1 : UInt8 := byte; (if ((__vein_m1 == (46 : UInt8)) || (__vein_m1 == (95 : UInt8)) || (__vein_m1 == (45 : UInt8)) || (__vein_m1 == (43 : UInt8))) then true else false))))))) by funext __vein_x; (try rw [show (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_m1 : UInt8 := b; (if ((__vein_m1 == (46 : UInt8)) || (__vein_m1 == (95 : UInt8)) || (__vein_m1 == (45 : UInt8)) || (__vein_m1 == (43 : UInt8))) then true else false)))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_m1 : UInt8 := byte; (if ((__vein_m1 == (46 : UInt8)) || (__vein_m1 == (95 : UInt8)) || (__vein_m1 == (45 : UInt8)) || (__vein_m1 == (43 : UInt8))) then true else false)))) by funext __vein_y; first | (revert __vein_y; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]); (first | bv_decide (config := { acNf := true }) | bv_decide | grind | decide)]
  all_goals try rw [show (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_m1 : UInt8 := b; (if ((__vein_m1 == (46 : UInt8)) || (__vein_m1 == (95 : UInt8)) || (__vein_m1 == (45 : UInt8)) || (__vein_m1 == (43 : UInt8))) then true else false)))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_m1 : UInt8 := byte; (if ((__vein_m1 == (46 : UInt8)) || (__vein_m1 == (95 : UInt8)) || (__vein_m1 == (45 : UInt8)) || (__vein_m1 == (43 : UInt8))) then true else false)))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_058_safe_member_ref_safe_member

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 safe_member_ref ≡ vein-w24-refresh/crates/crunch-android-core/src/native.rs:47 member
namespace VeinEquiv_059_safe_member_ref_member

def __vein_splitByte (xs : List UInt8) (sep : UInt8) : List (List UInt8) :=
  let rec go : List UInt8 → List UInt8 → List (List UInt8)
    | acc, [] => [acc.reverse]
    | acc, b :: rest =>
      if b == sep then acc.reverse :: go [] rest
      else go (b :: acc) rest
  go [] xs

def __vein_left (value : (List UInt8)) : Bool :=
  (((!(((value).length.toUInt64) == (0 : UInt64))) && (((value).length.toUInt64) <= (1024 : UInt64))) && (((__vein_splitByte value (47 : UInt8))).all (fun part : (List UInt8) => ((((!(((part).length.toUInt64) == (0 : UInt64))) && (!(part == [(46 : UInt8)]))) && (!(part == [(46 : UInt8), (46 : UInt8)]))) && ((part).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_m1 : UInt8 := b; (if ((__vein_m1 == (46 : UInt8)) || (__vein_m1 == (95 : UInt8)) || (__vein_m1 == (45 : UInt8)) || (__vein_m1 == (43 : UInt8))) then true else false)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  (((!(((value).length.toUInt64) == (0 : UInt64))) && (((value).length.toUInt64) <= (1024 : UInt64))) && (((__vein_splitByte value (47 : UInt8))).all (fun part : (List UInt8) => ((((!(((part).length.toUInt64) == (0 : UInt64))) && (!(part == [(46 : UInt8)]))) && (!(part == [(46 : UInt8), (46 : UInt8)]))) && ((part).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_m1 : UInt8 := b; (if ((__vein_m1 == (46 : UInt8)) || (__vein_m1 == (95 : UInt8)) || (__vein_m1 == (45 : UInt8)) || (__vein_m1 == (43 : UInt8))) then true else false)))))))))

theorem vein_equiv_safe_member_ref_member (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_059_safe_member_ref_member

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 safe_member_ref ≡ vein-w24-refresh/crates/crunch-esp-idf-core/src/lib.rs:80 safe_member_ref
namespace VeinEquiv_060_safe_member_ref_safe_member_ref

def __vein_splitByte (xs : List UInt8) (sep : UInt8) : List (List UInt8) :=
  let rec go : List UInt8 → List UInt8 → List (List UInt8)
    | acc, [] => [acc.reverse]
    | acc, b :: rest =>
      if b == sep then acc.reverse :: go [] rest
      else go (b :: acc) rest
  go [] xs

def __vein_left (value : (List UInt8)) : Bool :=
  (((!(((value).length.toUInt64) == (0 : UInt64))) && (((value).length.toUInt64) <= (1024 : UInt64))) && (((__vein_splitByte value (47 : UInt8))).all (fun part : (List UInt8) => ((((!(((part).length.toUInt64) == (0 : UInt64))) && (!(part == [(46 : UInt8)]))) && (!(part == [(46 : UInt8), (46 : UInt8)]))) && ((part).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_m1 : UInt8 := b; (if ((__vein_m1 == (46 : UInt8)) || (__vein_m1 == (95 : UInt8)) || (__vein_m1 == (45 : UInt8)) || (__vein_m1 == (43 : UInt8))) then true else false)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  (((!(((value).length.toUInt64) == (0 : UInt64))) && (((value).length.toUInt64) <= (1024 : UInt64))) && (((__vein_splitByte value (47 : UInt8))).all (fun part : (List UInt8) => ((((!(((part).length.toUInt64) == (0 : UInt64))) && (!(part == [(46 : UInt8)]))) && (!(part == [(46 : UInt8), (46 : UInt8)]))) && ((part).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_c1 : UInt8 := b; ((__vein_c1 == (45 : UInt8)) || (__vein_c1 == (95 : UInt8)) || (__vein_c1 == (46 : UInt8)) || (__vein_c1 == (43 : UInt8)))))))))))

theorem vein_equiv_safe_member_ref_safe_member_ref (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun part : (List UInt8) => ((((!(((part).length.toUInt64) == (0 : UInt64))) && (!(part == [(46 : UInt8)]))) && (!(part == [(46 : UInt8), (46 : UInt8)]))) && ((part).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_m1 : UInt8 := b; (if ((__vein_m1 == (46 : UInt8)) || (__vein_m1 == (95 : UInt8)) || (__vein_m1 == (45 : UInt8)) || (__vein_m1 == (43 : UInt8))) then true else false))))))) = (fun part : (List UInt8) => ((((!(((part).length.toUInt64) == (0 : UInt64))) && (!(part == [(46 : UInt8)]))) && (!(part == [(46 : UInt8), (46 : UInt8)]))) && ((part).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_c1 : UInt8 := b; ((__vein_c1 == (45 : UInt8)) || (__vein_c1 == (95 : UInt8)) || (__vein_c1 == (46 : UInt8)) || (__vein_c1 == (43 : UInt8))))))))) by funext __vein_x; (try rw [show (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_m1 : UInt8 := b; (if ((__vein_m1 == (46 : UInt8)) || (__vein_m1 == (95 : UInt8)) || (__vein_m1 == (45 : UInt8)) || (__vein_m1 == (43 : UInt8))) then true else false)))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_c1 : UInt8 := b; ((__vein_c1 == (45 : UInt8)) || (__vein_c1 == (95 : UInt8)) || (__vein_c1 == (46 : UInt8)) || (__vein_c1 == (43 : UInt8)))))) by funext __vein_y; first | (revert __vein_y; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]); (first | bv_decide (config := { acNf := true }) | bv_decide | grind | decide)]
  all_goals try rw [show (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_m1 : UInt8 := b; (if ((__vein_m1 == (46 : UInt8)) || (__vein_m1 == (95 : UInt8)) || (__vein_m1 == (45 : UInt8)) || (__vein_m1 == (43 : UInt8))) then true else false)))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_c1 : UInt8 := b; ((__vein_c1 == (45 : UInt8)) || (__vein_c1 == (95 : UInt8)) || (__vein_c1 == (46 : UInt8)) || (__vein_c1 == (43 : UInt8)))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_060_safe_member_ref_safe_member_ref

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 content_bound_requirement_mode_is_supported_borrowed ≡ vein-w24-refresh/crates/crunch-release-core/src/content_bound_requirements.rs:604 content_bound_requirement_mode_is_supported_borrowed
namespace VeinEquiv_061_content_bound_requirement_mode_is_supported_borrowed_content_bound_requirement_mode_is_supported_borrowed

def __vein_left (mode : (List UInt8)) : Bool :=
  ((mode == [(111 : UInt8), (112 : UInt8), (116 : UInt8), (105 : UInt8), (111 : UInt8), (110 : UInt8), (97 : UInt8), (108 : UInt8)]) || (mode == [(114 : UInt8), (101 : UInt8), (113 : UInt8), (117 : UInt8), (105 : UInt8), (114 : UInt8), (101 : UInt8), (100 : UInt8)]))

def __vein_right (mode : (List UInt8)) : Bool :=
  ((mode == [(111 : UInt8), (112 : UInt8), (116 : UInt8), (105 : UInt8), (111 : UInt8), (110 : UInt8), (97 : UInt8), (108 : UInt8)]) || (mode == [(114 : UInt8), (101 : UInt8), (113 : UInt8), (117 : UInt8), (105 : UInt8), (114 : UInt8), (101 : UInt8), (100 : UInt8)]))

theorem vein_equiv_content_bound_requirement_mode_is_supported_borrowed_content_bound_requirement_mode_is_supported_borrowed (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_061_content_bound_requirement_mode_is_supported_borrowed_content_bound_requirement_mode_is_supported_borrowed

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 content_bound_requirement_mode_is_supported_borrowed ≡ vein-w24-refresh/crates/crunch-release-core/src/manifest.rs:1308 stack_provenance_mode_is_supported
namespace VeinEquiv_062_content_bound_requirement_mode_is_supported_borrowed_stack_provenance_mode_is_supported

def __vein_left (mode : (List UInt8)) : Bool :=
  ((mode == [(111 : UInt8), (112 : UInt8), (116 : UInt8), (105 : UInt8), (111 : UInt8), (110 : UInt8), (97 : UInt8), (108 : UInt8)]) || (mode == [(114 : UInt8), (101 : UInt8), (113 : UInt8), (117 : UInt8), (105 : UInt8), (114 : UInt8), (101 : UInt8), (100 : UInt8)]))

def __vein_right (mode : (List UInt8)) : Bool :=
  ((mode == [(111 : UInt8), (112 : UInt8), (116 : UInt8), (105 : UInt8), (111 : UInt8), (110 : UInt8), (97 : UInt8), (108 : UInt8)]) || (mode == [(114 : UInt8), (101 : UInt8), (113 : UInt8), (117 : UInt8), (105 : UInt8), (114 : UInt8), (101 : UInt8), (100 : UInt8)]))

theorem vein_equiv_content_bound_requirement_mode_is_supported_borrowed_stack_provenance_mode_is_supported (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_062_content_bound_requirement_mode_is_supported_borrowed_stack_provenance_mode_is_supported

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 count_with_overflow_marker ≡ vein-w24-refresh/crates/crunch-attestation-core/src/policy.rs:595 count_with_overflow_marker
namespace VeinEquiv_063_count_with_overflow_marker_count_with_overflow_marker

def __vein_left (value_count : UInt64) (overflow_floor : UInt32) : UInt32 :=
  (let __vein_m1 : (Except Unit UInt32) := (let __vein_tf0 : UInt64 := value_count; (if ((__vein_tf0 <= (4294967295 : UInt64))) then (Except.ok (__vein_tf0).toUInt32 : (Except Unit UInt32)) else (Except.error Unit.unit : (Except Unit UInt32)))); (match __vein_m1 with | Except.ok __vein_v2 => (let value : UInt32 := __vein_v2; value) | Except.error __vein_e3 => (let __vein_a4 : UInt32 := overflow_floor; let __vein_b5 : UInt32 := (1 : UInt32); let __vein_s6 : UInt32 := (__vein_a4 + __vein_b5); if (__vein_s6 < __vein_a4) then (4294967295 : UInt32) else __vein_s6)))

def __vein_right (value_count : UInt64) (overflow_floor : UInt32) : UInt32 :=
  (let __vein_m1 : (Except Unit UInt32) := (let __vein_tf0 : UInt64 := value_count; (if ((__vein_tf0 <= (4294967295 : UInt64))) then (Except.ok (__vein_tf0).toUInt32 : (Except Unit UInt32)) else (Except.error Unit.unit : (Except Unit UInt32)))); (match __vein_m1 with | Except.ok __vein_v2 => (let value : UInt32 := __vein_v2; value) | Except.error __vein_e3 => (let __vein_a4 : UInt32 := overflow_floor; let __vein_b5 : UInt32 := (1 : UInt32); let __vein_s6 : UInt32 := (__vein_a4 + __vein_b5); if (__vein_s6 < __vein_a4) then (4294967295 : UInt32) else __vein_s6)))

theorem vein_equiv_count_with_overflow_marker_count_with_overflow_marker (arg_0 : UInt64) (arg_1 : UInt32) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  first
  | with_reducible rfl
  | rfl
  | ac_rfl
  | grind
  | decide
  | omega
  | simp
  | bv_decide (config := { acNf := true })
  | bv_decide

end VeinEquiv_063_count_with_overflow_marker_count_with_overflow_marker

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 count_with_overflow_marker ≡ vein-w24-refresh/crates/crunch-attestation-core/src/release.rs:696 count_with_overflow_marker
namespace VeinEquiv_064_count_with_overflow_marker_count_with_overflow_marker

def __vein_left (value_count : UInt64) (overflow_floor : UInt32) : UInt32 :=
  (let __vein_m1 : (Except Unit UInt32) := (let __vein_tf0 : UInt64 := value_count; (if ((__vein_tf0 <= (4294967295 : UInt64))) then (Except.ok (__vein_tf0).toUInt32 : (Except Unit UInt32)) else (Except.error Unit.unit : (Except Unit UInt32)))); (match __vein_m1 with | Except.ok __vein_v2 => (let value : UInt32 := __vein_v2; value) | Except.error __vein_e3 => (let __vein_a4 : UInt32 := overflow_floor; let __vein_b5 : UInt32 := (1 : UInt32); let __vein_s6 : UInt32 := (__vein_a4 + __vein_b5); if (__vein_s6 < __vein_a4) then (4294967295 : UInt32) else __vein_s6)))

def __vein_right (value_count : UInt64) (overflow_floor : UInt32) : UInt32 :=
  (let __vein_m1 : (Except Unit UInt32) := (let __vein_tf0 : UInt64 := value_count; (if ((__vein_tf0 <= (4294967295 : UInt64))) then (Except.ok (__vein_tf0).toUInt32 : (Except Unit UInt32)) else (Except.error Unit.unit : (Except Unit UInt32)))); (match __vein_m1 with | Except.ok __vein_v2 => (let value : UInt32 := __vein_v2; value) | Except.error __vein_e3 => (let __vein_a4 : UInt32 := overflow_floor; let __vein_b5 : UInt32 := (1 : UInt32); let __vein_s6 : UInt32 := (__vein_a4 + __vein_b5); if (__vein_s6 < __vein_a4) then (4294967295 : UInt32) else __vein_s6)))

theorem vein_equiv_count_with_overflow_marker_count_with_overflow_marker (arg_0 : UInt64) (arg_1 : UInt32) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  first
  | with_reducible rfl
  | rfl
  | ac_rfl
  | grind
  | decide
  | omega
  | simp
  | bv_decide (config := { acNf := true })
  | bv_decide

end VeinEquiv_064_count_with_overflow_marker_count_with_overflow_marker

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_canonical_digest ≡ vein-w24-refresh/crates/crunch-store/src/roots.rs:965 is_blake3_identity
namespace VeinEquiv_065_is_canonical_digest_is_blake3_identity

def __vein_stripPrefix {α : Type} [BEq α] : List α → List α → Option (List α)
  | rest, [] => Option.some rest
  | x :: rest, p :: ps => if x == p then __vein_stripPrefix rest ps else Option.none
  | [], _ :: _ => Option.none

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let v_prefix : (List UInt8) := [(98 : UInt8), (51 : UInt8), (58 : UInt8)]; (match (__vein_stripPrefix value_1 v_prefix) with | Option.some __vein_v0 => (let digest : (List UInt8) := __vein_v0; ((((digest).length.toUInt64) == (64 : UInt64)) && ((digest).all (fun byte : UInt8 => ((let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (48 : UInt8)) && (__vein_ch1 <= (57 : UInt8)))) || (let __vein_r2 : UInt8 := byte; ((__vein_r2 >= (97 : UInt8)) && (__vein_r2 <= (102 : UInt8))))))))) | Option.none => false)))

def __vein_right (value : (List UInt8)) : Bool :=
  (let __vein_m0 : (Option (List UInt8)) := (__vein_stripPrefix value [(98 : UInt8), (51 : UInt8), (58 : UInt8)]); (match __vein_m0 with | Option.some __vein_v1 => (let hex : (List UInt8) := __vein_v1; ((((hex).length.toUInt64) == (64 : UInt64)) && ((hex).all (fun byte : UInt8 => ((let __vein_ch2 : UInt8 := byte; (((__vein_ch2 >= (48 : UInt8)) && (__vein_ch2 <= (57 : UInt8))) || ((__vein_ch2 >= (65 : UInt8)) && (__vein_ch2 <= (70 : UInt8))) || ((__vein_ch2 >= (97 : UInt8)) && (__vein_ch2 <= (102 : UInt8))))) && (!(let __vein_ch3 : UInt8 := byte; ((__vein_ch3 >= (65 : UInt8)) && (__vein_ch3 <= (90 : UInt8)))))))))) | Option.none => false))

theorem vein_equiv_is_canonical_digest_is_blake3_identity (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (48 : UInt8)) && (__vein_ch1 <= (57 : UInt8)))) || (let __vein_r2 : UInt8 := byte; ((__vein_r2 >= (97 : UInt8)) && (__vein_r2 <= (102 : UInt8)))))) = (fun byte : UInt8 => ((let __vein_ch2 : UInt8 := byte; (((__vein_ch2 >= (48 : UInt8)) && (__vein_ch2 <= (57 : UInt8))) || ((__vein_ch2 >= (65 : UInt8)) && (__vein_ch2 <= (70 : UInt8))) || ((__vein_ch2 >= (97 : UInt8)) && (__vein_ch2 <= (102 : UInt8))))) && (!(let __vein_ch3 : UInt8 := byte; ((__vein_ch3 >= (65 : UInt8)) && (__vein_ch3 <= (90 : UInt8))))))) by funext __vein_x; first | (revert __vein_x; decide) | grind | bv_decide (config := { acNf := true }) | bv_decide | decide]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_065_is_canonical_digest_is_blake3_identity

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_canonical_digest ≡ vein-w24-refresh/crates/crunch-verification-bridge-core/src/lib.rs:191 is_canonical_digest
namespace VeinEquiv_066_is_canonical_digest_is_canonical_digest

def __vein_stripPrefix {α : Type} [BEq α] : List α → List α → Option (List α)
  | rest, [] => Option.some rest
  | x :: rest, p :: ps => if x == p then __vein_stripPrefix rest ps else Option.none
  | [], _ :: _ => Option.none

def __vein_left (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let v_prefix : (List UInt8) := [(98 : UInt8), (51 : UInt8), (58 : UInt8)]; (match (__vein_stripPrefix value_1 v_prefix) with | Option.some __vein_v0 => (let digest : (List UInt8) := __vein_v0; ((((digest).length.toUInt64) == (64 : UInt64)) && ((digest).all (fun byte : UInt8 => ((let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (48 : UInt8)) && (__vein_ch1 <= (57 : UInt8)))) || (let __vein_r2 : UInt8 := byte; ((__vein_r2 >= (97 : UInt8)) && (__vein_r2 <= (102 : UInt8))))))))) | Option.none => false)))

def __vein_right (packaging_identity : (List UInt8)) : Bool :=
  (match (__vein_stripPrefix packaging_identity [(98 : UInt8), (51 : UInt8), (58 : UInt8)]) with | Option.some __vein_v0 => (let hex : (List UInt8) := __vein_v0; ((((hex).length.toUInt64) == (64 : UInt64)) && ((hex).all (fun byte : UInt8 => ((let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (48 : UInt8)) && (__vein_ch1 <= (57 : UInt8)))) || (let __vein_r2 : UInt8 := byte; ((__vein_r2 >= (97 : UInt8)) && (__vein_r2 <= (102 : UInt8))))))))) | Option.none => false)

theorem vein_equiv_is_canonical_digest_is_canonical_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_066_is_canonical_digest_is_canonical_digest

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_plan_store_name_character ≡ vein-w24-refresh/src/foreign_executable_plan.rs:1123 is_plan_store_name_character
namespace VeinEquiv_067_is_plan_store_name_character_is_plan_store_name_character

def __vein_left (character : Char) : Bool :=
  ((let __vein_ch0 : Char := character; ((((__vein_ch0).val >= (48 : UInt32)) && ((__vein_ch0).val <= (57 : UInt32))) || (((__vein_ch0).val >= (65 : UInt32)) && ((__vein_ch0).val <= (90 : UInt32))) || (((__vein_ch0).val >= (97 : UInt32)) && ((__vein_ch0).val <= (122 : UInt32))))) || (let __vein_m1 : Char := character; (if ((__vein_m1 == (Char.ofNat 43)) || (__vein_m1 == (Char.ofNat 45)) || (__vein_m1 == (Char.ofNat 46)) || (__vein_m1 == (Char.ofNat 95)) || (__vein_m1 == (Char.ofNat 63)) || (__vein_m1 == (Char.ofNat 61))) then true else false)))

def __vein_right (character : Char) : Bool :=
  ((let __vein_ch0 : Char := character; ((((__vein_ch0).val >= (48 : UInt32)) && ((__vein_ch0).val <= (57 : UInt32))) || (((__vein_ch0).val >= (65 : UInt32)) && ((__vein_ch0).val <= (90 : UInt32))) || (((__vein_ch0).val >= (97 : UInt32)) && ((__vein_ch0).val <= (122 : UInt32))))) || (let __vein_m1 : Char := character; (if ((__vein_m1 == (Char.ofNat 43)) || (__vein_m1 == (Char.ofNat 45)) || (__vein_m1 == (Char.ofNat 46)) || (__vein_m1 == (Char.ofNat 95)) || (__vein_m1 == (Char.ofNat 63)) || (__vein_m1 == (Char.ofNat 61))) then true else false)))

theorem vein_equiv_is_plan_store_name_character_is_plan_store_name_character (arg_0 : Char) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  first
  | with_reducible rfl
  | rfl
  | ac_rfl
  | grind
  | decide
  | omega
  | simp
  | bv_decide (config := { acNf := true })
  | bv_decide

end VeinEquiv_067_is_plan_store_name_character_is_plan_store_name_character

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_plan_store_name_character ≡ vein-w24-refresh/src/foreign_graph_compiler.rs:1721 is_store_name_character
namespace VeinEquiv_068_is_plan_store_name_character_is_store_name_character

def __vein_left (character : Char) : Bool :=
  ((let __vein_ch0 : Char := character; ((((__vein_ch0).val >= (48 : UInt32)) && ((__vein_ch0).val <= (57 : UInt32))) || (((__vein_ch0).val >= (65 : UInt32)) && ((__vein_ch0).val <= (90 : UInt32))) || (((__vein_ch0).val >= (97 : UInt32)) && ((__vein_ch0).val <= (122 : UInt32))))) || (let __vein_m1 : Char := character; (if ((__vein_m1 == (Char.ofNat 43)) || (__vein_m1 == (Char.ofNat 45)) || (__vein_m1 == (Char.ofNat 46)) || (__vein_m1 == (Char.ofNat 95)) || (__vein_m1 == (Char.ofNat 63)) || (__vein_m1 == (Char.ofNat 61))) then true else false)))

def __vein_right (character : Char) : Bool :=
  ((let __vein_ch0 : Char := character; ((((__vein_ch0).val >= (48 : UInt32)) && ((__vein_ch0).val <= (57 : UInt32))) || (((__vein_ch0).val >= (65 : UInt32)) && ((__vein_ch0).val <= (90 : UInt32))) || (((__vein_ch0).val >= (97 : UInt32)) && ((__vein_ch0).val <= (122 : UInt32))))) || (let __vein_m1 : Char := character; (if ((__vein_m1 == (Char.ofNat 43)) || (__vein_m1 == (Char.ofNat 45)) || (__vein_m1 == (Char.ofNat 46)) || (__vein_m1 == (Char.ofNat 95)) || (__vein_m1 == (Char.ofNat 63)) || (__vein_m1 == (Char.ofNat 61))) then true else false)))

theorem vein_equiv_is_plan_store_name_character_is_store_name_character (arg_0 : Char) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  first
  | with_reducible rfl
  | rfl
  | ac_rfl
  | grind
  | decide
  | omega
  | simp
  | bv_decide (config := { acNf := true })
  | bv_decide

end VeinEquiv_068_is_plan_store_name_character_is_store_name_character

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_ref ≡ vein-w24-refresh/crates/crunch-composition-core/src/lib.rs:922 is_ref
namespace VeinEquiv_069_is_ref_is_ref

def __vein_stripPrefix {α : Type} [BEq α] : List α → List α → Option (List α)
  | rest, [] => Option.some rest
  | x :: rest, p :: ps => if x == p then __vein_stripPrefix rest ps else Option.none
  | [], _ :: _ => Option.none

def __vein_left (value : (List UInt8)) (v_prefix : (List UInt8)) : Bool :=
  (match (__vein_stripPrefix value v_prefix) with | Option.some __vein_v0 => (let digest : (List UInt8) := __vein_v0; ((((digest).length.toUInt64) == (64 : UInt64)) && ((digest).all (fun byte : UInt8 => ((let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (48 : UInt8)) && (__vein_ch1 <= (57 : UInt8)))) || (let __vein_r2 : UInt8 := byte; ((__vein_r2 >= (97 : UInt8)) && (__vein_r2 <= (102 : UInt8))))))))) | Option.none => false)

def __vein_right (value : (List UInt8)) (v_prefix : (List UInt8)) : Bool :=
  (match (__vein_stripPrefix value v_prefix) with | Option.some __vein_v0 => (let digest : (List UInt8) := __vein_v0; ((((digest).length.toUInt64) == (64 : UInt64)) && ((digest).all (fun byte : UInt8 => ((let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (48 : UInt8)) && (__vein_ch1 <= (57 : UInt8)))) || (let __vein_r2 : UInt8 := byte; ((__vein_r2 >= (97 : UInt8)) && (__vein_r2 <= (102 : UInt8))))))))) | Option.none => false)

theorem vein_equiv_is_ref_is_ref (arg_0 : (List UInt8)) (arg_1 : (List UInt8)) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_069_is_ref_is_ref

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_ref ≡ vein-w24-refresh/crates/crunch-eval-budget-core/src/lib.rs:786 is_ref
namespace VeinEquiv_070_is_ref_is_ref

def __vein_stripPrefix {α : Type} [BEq α] : List α → List α → Option (List α)
  | rest, [] => Option.some rest
  | x :: rest, p :: ps => if x == p then __vein_stripPrefix rest ps else Option.none
  | [], _ :: _ => Option.none

def __vein_left (value : (List UInt8)) (v_prefix : (List UInt8)) : Bool :=
  (match (__vein_stripPrefix value v_prefix) with | Option.some __vein_v0 => (let digest : (List UInt8) := __vein_v0; ((((digest).length.toUInt64) == (64 : UInt64)) && ((digest).all (fun byte : UInt8 => ((let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (48 : UInt8)) && (__vein_ch1 <= (57 : UInt8)))) || (let __vein_r2 : UInt8 := byte; ((__vein_r2 >= (97 : UInt8)) && (__vein_r2 <= (102 : UInt8))))))))) | Option.none => false)

def __vein_right (value : (List UInt8)) (v_prefix : (List UInt8)) : Bool :=
  (match (__vein_stripPrefix value v_prefix) with | Option.some __vein_v0 => (let digest : (List UInt8) := __vein_v0; ((((digest).length.toUInt64) == (64 : UInt64)) && ((digest).all (fun byte : UInt8 => ((let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (48 : UInt8)) && (__vein_ch1 <= (57 : UInt8)))) || (let __vein_r2 : UInt8 := byte; ((__vein_r2 >= (97 : UInt8)) && (__vein_r2 <= (102 : UInt8))))))))) | Option.none => false)

theorem vein_equiv_is_ref_is_ref (arg_0 : (List UInt8)) (arg_1 : (List UInt8)) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_070_is_ref_is_ref

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_valid_derivation_name ≡ vein-w24-refresh/src/cargo_import.rs:951 is_valid_derivation_name
namespace VeinEquiv_071_is_valid_derivation_name_is_valid_derivation_name

def __vein_left (value : (List UInt8)) : Bool :=
  (if ((((value).length.toUInt64) == (0 : UInt64)) || (((value).length.toUInt64) > (128 : UInt64))) then false else ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_m1 : UInt8 := byte; (if ((__vein_m1 == (43 : UInt8)) || (__vein_m1 == (46 : UInt8)) || (__vein_m1 == (95 : UInt8)) || (__vein_m1 == (63 : UInt8)) || (__vein_m1 == (61 : UInt8)) || (__vein_m1 == (45 : UInt8))) then true else false))))))

def __vein_right (value : (List UInt8)) : Bool :=
  (if ((((value).length.toUInt64) == (0 : UInt64)) || (((value).length.toUInt64) > (128 : UInt64))) then false else ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_m1 : UInt8 := byte; (if ((__vein_m1 == (43 : UInt8)) || (__vein_m1 == (46 : UInt8)) || (__vein_m1 == (95 : UInt8)) || (__vein_m1 == (63 : UInt8)) || (__vein_m1 == (61 : UInt8)) || (__vein_m1 == (45 : UInt8))) then true else false))))))

theorem vein_equiv_is_valid_derivation_name_is_valid_derivation_name (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_071_is_valid_derivation_name_is_valid_derivation_name

-- vein-w24-refresh/crates/crunch-digest-core/src/lib.rs:1 is_valid_derivation_name ≡ vein-w24-refresh/src/offline_cargo.rs:677 is_valid_derivation_name
namespace VeinEquiv_072_is_valid_derivation_name_is_valid_derivation_name

def __vein_left (value : (List UInt8)) : Bool :=
  (if ((((value).length.toUInt64) == (0 : UInt64)) || (((value).length.toUInt64) > (128 : UInt64))) then false else ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_m1 : UInt8 := byte; (if ((__vein_m1 == (43 : UInt8)) || (__vein_m1 == (46 : UInt8)) || (__vein_m1 == (95 : UInt8)) || (__vein_m1 == (63 : UInt8)) || (__vein_m1 == (61 : UInt8)) || (__vein_m1 == (45 : UInt8))) then true else false))))))

def __vein_right (value : (List UInt8)) : Bool :=
  (if ((((value).length.toUInt64) == (0 : UInt64)) || (((value).length.toUInt64) > (128 : UInt64))) then false else ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (90 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (122 : UInt8))))) || (let __vein_m1 : UInt8 := byte; (if ((__vein_m1 == (43 : UInt8)) || (__vein_m1 == (46 : UInt8)) || (__vein_m1 == (95 : UInt8)) || (__vein_m1 == (63 : UInt8)) || (__vein_m1 == (61 : UInt8)) || (__vein_m1 == (45 : UInt8))) then true else false))))))

theorem vein_equiv_is_valid_derivation_name_is_valid_derivation_name (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | bv_decide (config := { acNf := true })
    | bv_decide
    | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide)
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide | (exfalso; first | grind | omega | bv_decide (config := { acNf := true }) | bv_decide) | (repeat (first | apply congrArg Option.some | apply congrArg Except.ok | apply congrArg Except.error | apply congrArg₂ Prod.mk); try congr 1; all_goals first | with_reducible rfl | rfl | ac_rfl | grind | decide | omega | simp | bv_decide (config := { acNf := true }) | bv_decide))

end VeinEquiv_072_is_valid_derivation_name_is_valid_derivation_name
