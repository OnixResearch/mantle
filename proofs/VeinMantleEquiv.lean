-- Auto-generated Lean 4 cross-crate equivalence proof suite for OnixResearch/mantle.
-- Extracted & verified by `vein --find-algo-equiv --min-tokens 3 --emit-lean-proofs --verify-lake`.
--
-- Total verified equivalence pairs discovered by vein: 430 (142 non-syntactic e-graph rewrites).
-- Star-topology spanning set below covers every function across all 7 verified families
-- (all 430 pairwise equivalences follow directly by symmetry and transitivity of `Eq`).
import Std.Tactic.BVDecide

set_option linter.unusedVariables false

-- ===========================================================================
-- Family 1: 28 functions, 378 verified pairs
-- Canonical IR: (and (eq (len $P0) int(64)) (iter_all (bytes $P0) $B0 (is_ascii_lower_hex $B0)))
-- Canonical root: crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest`
-- ===========================================================================

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/crunch-build/src/artifact_auth.rs:914 `valid_digest`
namespace MantleFam01_01_valid_digest_valid_digest

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_valid_digest_valid_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_01_valid_digest_valid_digest

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/crunch-build/src/distributed/remote_failure_debug.rs:1169 `is_blake3_hex_digest`
namespace MantleFam01_02_valid_digest_is_blake3_hex_digest

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_m1 : UInt8 := byte; (if ((__vein_m1 >= (97 : UInt8)) && (__vein_m1 <= (102 : UInt8))) then true else false))))))

theorem vein_equiv_valid_digest_is_blake3_hex_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_m1 : UInt8 := byte; (if ((__vein_m1 >= (97 : UInt8)) && (__vein_m1 <= (102 : UInt8))) then true else false)))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_02_valid_digest_is_blake3_hex_digest

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/crunch-build/src/distributed/remote_resources.rs:1048 `is_blake3_digest`
namespace MantleFam01_03_valid_digest_is_blake3_digest

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_m1 : UInt8 := byte; (if ((__vein_m1 >= (97 : UInt8)) && (__vein_m1 <= (102 : UInt8))) then true else false))))))

theorem vein_equiv_valid_digest_is_blake3_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_m1 : UInt8 := byte; (if ((__vein_m1 >= (97 : UInt8)) && (__vein_m1 <= (102 : UInt8))) then true else false)))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_03_valid_digest_is_blake3_digest

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/crunch-build/src/workspace.rs:1326 `is_blake3_hex`
namespace MantleFam01_04_valid_digest_is_blake3_hex

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_valid_digest_is_blake3_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_04_valid_digest_is_blake3_hex

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/crunch-eval/src/eval_cache.rs:910 `is_valid_blake3_hex`
namespace MantleFam01_05_valid_digest_is_valid_blake3_hex

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => (let __vein_m0 : UInt8 := byte; (if (((__vein_m0 >= (48 : UInt8)) && (__vein_m0 <= (57 : UInt8))) || ((__vein_m0 >= (97 : UInt8)) && (__vein_m0 <= (102 : UInt8)))) then true else false)))))

theorem vein_equiv_valid_digest_is_valid_blake3_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => (let __vein_m0 : UInt8 := byte; (if (((__vein_m0 >= (48 : UInt8)) && (__vein_m0 <= (57 : UInt8))) || ((__vein_m0 >= (97 : UInt8)) && (__vein_m0 <= (102 : UInt8)))) then true else false))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_05_valid_digest_is_valid_blake3_hex

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/crunch-fpga-core/src/lib.rs:218 `is_digest`
namespace MantleFam01_06_valid_digest_is_digest

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun c : UInt8 => ((let __vein_ch0 : UInt8 := c; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := c; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_is_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun c : UInt8 => ((let __vein_ch0 : UInt8 := c; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := c; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_06_valid_digest_is_digest

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/crunch-release-core/src/cairn_handoff.rs:605 `valid_blake3`
namespace MantleFam01_07_valid_digest_valid_blake3

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_valid_blake3 (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_07_valid_digest_valid_blake3

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/crunch-release-core/src/chapter_transport.rs:754 `is_blake3_hex`
namespace MantleFam01_08_valid_digest_is_blake3_hex

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_is_blake3_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_08_valid_digest_is_blake3_hex

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/crunch-remote-core/src/attempt.rs:1187 `is_blake3_hex_digest`
namespace MantleFam01_09_valid_digest_is_blake3_hex_digest

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_is_blake3_hex_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_09_valid_digest_is_blake3_hex_digest

-- [egraph-rewrite] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/crunch-remote-core/src/attempt_log.rs:667 `digest_is_valid`
namespace MantleFam01_10_valid_digest_digest_is_valid

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_valid_digest_digest_is_valid (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_10_valid_digest_digest_is_valid

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/crunch-remote-core/src/demand.rs:221 `is_digest`
namespace MantleFam01_11_valid_digest_is_digest

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_is_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_11_valid_digest_is_digest

-- [egraph-rewrite] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/crunch-remote-core/src/output.rs:356 `is_blake3_hex_digest`
namespace MantleFam01_12_valid_digest_is_blake3_hex_digest

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_valid_digest_is_blake3_hex_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_12_valid_digest_is_blake3_hex_digest

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/crunch-remote-core/src/trellis_projection.rs:198 `valid_digest`
namespace MantleFam01_13_valid_digest_valid_digest

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_valid_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_13_valid_digest_valid_digest

-- [egraph-rewrite] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/crunch-rust-cache-core/src/cas_http.rs:683 `is_valid_iroh_endpoint_hex`
namespace MantleFam01_14_valid_digest_is_valid_iroh_endpoint_hex

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (raw : (List UInt8)) : Bool :=
  ((((raw).length.toUInt64) == (64 : UInt64)) && ((raw).all (fun byte : UInt8 => (let __vein_m0 : UInt8 := byte; (if (((__vein_m0 >= (48 : UInt8)) && (__vein_m0 <= (57 : UInt8))) || ((__vein_m0 >= (97 : UInt8)) && (__vein_m0 <= (102 : UInt8)))) then true else false)))))

theorem vein_equiv_valid_digest_is_valid_iroh_endpoint_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => (let __vein_m0 : UInt8 := byte; (if (((__vein_m0 >= (48 : UInt8)) && (__vein_m0 <= (57 : UInt8))) || ((__vein_m0 >= (97 : UInt8)) && (__vein_m0 <= (102 : UInt8)))) then true else false))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_14_valid_digest_is_valid_iroh_endpoint_hex

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/crunch-rust-cache-core/src/cc.rs:453 `valid_digest`
namespace MantleFam01_15_valid_digest_valid_digest

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (text : (List UInt8)) : Bool :=
  ((((text).length.toUInt64) == (64 : UInt64)) && ((text).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_valid_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_15_valid_digest_valid_digest

-- [egraph-rewrite] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/crunch-rust-cache/src/cc.rs:112 `valid_digest`
namespace MantleFam01_16_valid_digest_valid_digest

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_valid_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_16_valid_digest_valid_digest

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/crunch-service-readiness-core/src/admission.rs:344 `valid_digest`
namespace MantleFam01_17_valid_digest_valid_digest

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_valid_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_17_valid_digest_valid_digest

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/crunch-test-core/src/lib.rs:173 `hex`
namespace MantleFam01_18_valid_digest_hex

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := b; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_valid_digest_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := b; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_18_valid_digest_hex

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/crunch-zephyr-core/src/lib.rs:116 `digest`
namespace MantleFam01_19_valid_digest_digest

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_19_valid_digest_digest

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/mantle-application-contract/src/remote_execution.rs:337 `is_digest`
namespace MantleFam01_20_valid_digest_is_digest

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_is_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_20_valid_digest_is_digest

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/mantlepkgs-core/src/updates.rs:2483 `is_blake3`
namespace MantleFam01_21_valid_digest_is_blake3

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_is_blake3 (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_21_valid_digest_is_blake3

-- [egraph-rewrite] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ crates/mantlepkgs-core/src/versions.rs:2204 `is_blake3`
namespace MantleFam01_22_valid_digest_is_blake3

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  (let value_1 : (List UInt8) := value; (let length : UInt64 := (64 : UInt64); ((((value_1).length.toUInt64) == length) && ((value_1).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))))

theorem vein_equiv_valid_digest_is_blake3 (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_22_valid_digest_is_blake3

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ src/cargo_import.rs:1423 `is_sha256_hex`
namespace MantleFam01_23_valid_digest_is_sha256_hex

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_valid_digest_is_sha256_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_23_valid_digest_is_sha256_hex

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ src/foreign_executable_plan.rs:1264 `is_blake3_hex`
namespace MantleFam01_24_valid_digest_is_blake3_hex

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_is_blake3_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_24_valid_digest_is_blake3_hex

-- [egraph-rewrite] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ src/offline_cargo.rs:686 `is_blake3_hex`
namespace MantleFam01_25_valid_digest_is_blake3_hex

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

theorem vein_equiv_valid_digest_is_blake3_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_25_valid_digest_is_blake3_hex

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ src/source_built_fixed_point_dev_cache.rs:236 `is_lower_hex_digest`
namespace MantleFam01_26_valid_digest_is_lower_hex_digest

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_is_lower_hex_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_26_valid_digest_is_lower_hex_digest

-- [syntactic] crates/crunch-action-result-core/src/artifact_auth.rs:362 `valid_digest` ≡ src/source_built_fixed_point_resume.rs:253 `is_lower_hex_digest`
namespace MantleFam01_27_valid_digest_is_lower_hex_digest

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_valid_digest_is_lower_hex_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam01_27_valid_digest_is_lower_hex_digest
-- ===========================================================================
-- Family 2: 9 functions, 36 verified pairs
-- Canonical IR: (and (eq $P1 (len $P0)) (iter_all (bytes $P0) $B0 (is_ascii_lower_hex $B0)))
-- Canonical root: crates/crunch-kernelscript-core/src/digest.rs:156 `is_lower_hex`
-- ===========================================================================

-- [syntactic] crates/crunch-kernelscript-core/src/digest.rs:156 `is_lower_hex` ≡ crates/crunch-kernelscript-core/src/profile.rs:645 `lower_hex`
namespace MantleFam02_28_is_lower_hex_lower_hex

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
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam02_28_is_lower_hex_lower_hex

-- [syntactic] crates/crunch-kernelscript-core/src/digest.rs:156 `is_lower_hex` ≡ crates/crunch-spacewasm-core/src/digest.rs:100 `is_lower_hex`
namespace MantleFam02_29_is_lower_hex_is_lower_hex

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
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam02_29_is_lower_hex_is_lower_hex

-- [syntactic] crates/crunch-kernelscript-core/src/digest.rs:156 `is_lower_hex` ≡ crates/crunch-wasm-component-core/src/digest.rs:183 `is_lower_hex`
namespace MantleFam02_30_is_lower_hex_is_lower_hex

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
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam02_30_is_lower_hex_is_lower_hex

-- [syntactic] crates/crunch-kernelscript-core/src/digest.rs:156 `is_lower_hex` ≡ crates/mantle-cargo-build-bundle-core/src/lib.rs:745 `is_hex`
namespace MantleFam02_31_is_lower_hex_is_hex

def __vein_left (value : (List UInt8)) (expected_length : UInt64) : Bool :=
  ((((value).length.toUInt64) == expected_length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) (bytes : UInt64) : Bool :=
  ((((value).length.toUInt64) == bytes) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_is_lower_hex_is_hex (arg_0 : (List UInt8)) (arg_1 : UInt64) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam02_31_is_lower_hex_is_hex

-- [syntactic] crates/crunch-kernelscript-core/src/digest.rs:156 `is_lower_hex` ≡ crates/mantlepkgs-core/src/domains.rs:2107 `is_lower_hex_length`
namespace MantleFam02_32_is_lower_hex_is_lower_hex_length

def __vein_left (value : (List UInt8)) (expected_length : UInt64) : Bool :=
  ((((value).length.toUInt64) == expected_length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) (length : UInt64) : Bool :=
  ((((value).length.toUInt64) == length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_is_lower_hex_is_lower_hex_length (arg_0 : (List UInt8)) (arg_1 : UInt64) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam02_32_is_lower_hex_is_lower_hex_length

-- [syntactic] crates/crunch-kernelscript-core/src/digest.rs:156 `is_lower_hex` ≡ crates/mantlepkgs-core/src/manifest.rs:450 `is_lower_hex_length`
namespace MantleFam02_33_is_lower_hex_is_lower_hex_length

def __vein_left (value : (List UInt8)) (expected_length : UInt64) : Bool :=
  ((((value).length.toUInt64) == expected_length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) (length : UInt64) : Bool :=
  ((((value).length.toUInt64) == length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_is_lower_hex_is_lower_hex_length (arg_0 : (List UInt8)) (arg_1 : UInt64) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam02_33_is_lower_hex_is_lower_hex_length

-- [syntactic] crates/crunch-kernelscript-core/src/digest.rs:156 `is_lower_hex` ≡ crates/mantlepkgs-core/src/versions.rs:2208 `is_lower_hex`
namespace MantleFam02_34_is_lower_hex_is_lower_hex

def __vein_left (value : (List UInt8)) (expected_length : UInt64) : Bool :=
  ((((value).length.toUInt64) == expected_length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8)))))))))

def __vein_right (value : (List UInt8)) (length : UInt64) : Bool :=
  ((((value).length.toUInt64) == length) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8))))))))

theorem vein_equiv_is_lower_hex_is_lower_hex (arg_0 : (List UInt8)) (arg_1 : UInt64) :
    __vein_left arg_0 arg_1 = __vein_right arg_0 arg_1 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := byte; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam02_34_is_lower_hex_is_lower_hex

-- [syntactic] crates/crunch-kernelscript-core/src/digest.rs:156 `is_lower_hex` ≡ src/oci_projection.rs:526 `lower_hex`
namespace MantleFam02_35_is_lower_hex_lower_hex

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
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam02_35_is_lower_hex_lower_hex
-- ===========================================================================
-- Family 3: 5 functions, 10 verified pairs
-- Canonical IR: (and (eq (len $P0) int(64)) (iter_all (bytes $P0) $B0 (is_ascii_hexdigit $B0)))
-- Canonical root: src/distributed_eval_assessment.rs:183 `is_blake3_hex`
-- ===========================================================================

-- [egraph-rewrite] src/distributed_eval_assessment.rs:183 `is_blake3_hex` ≡ src/nix_free_demo_bundle.rs:426 `is_blake3_hex`
namespace MantleFam03_36_is_blake3_hex_is_blake3_hex

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => (let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => (let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))))))

theorem vein_equiv_is_blake3_hex_is_blake3_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam03_36_is_blake3_hex_is_blake3_hex

-- [syntactic] src/distributed_eval_assessment.rs:183 `is_blake3_hex` ≡ src/nix_producer.rs:262 `is_blake3_hex`
namespace MantleFam03_37_is_blake3_hex_is_blake3_hex

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => (let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => (let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))))))

theorem vein_equiv_is_blake3_hex_is_blake3_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam03_37_is_blake3_hex_is_blake3_hex

-- [syntactic] src/distributed_eval_assessment.rs:183 `is_blake3_hex` ≡ src/picolibc_comparison.rs:137 `is_blake3_hex`
namespace MantleFam03_38_is_blake3_hex_is_blake3_hex

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => (let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => (let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))))))

theorem vein_equiv_is_blake3_hex_is_blake3_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam03_38_is_blake3_hex_is_blake3_hex

-- [syntactic] src/distributed_eval_assessment.rs:183 `is_blake3_hex` ≡ src/vendor_source_manifest.rs:231 `is_blake3_hex`
namespace MantleFam03_39_is_blake3_hex_is_blake3_hex

def __vein_left (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => (let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))))))

def __vein_right (value : (List UInt8)) : Bool :=
  ((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => (let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))))))

theorem vein_equiv_is_blake3_hex_is_blake3_hex (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam03_39_is_blake3_hex_is_blake3_hex
-- ===========================================================================
-- Family 4: 3 functions, 3 verified pairs
-- Canonical IR: (and (and (eq (len $P0) int(64)) (iter_all (bytes $P0) $B0 (is_ascii_lower_hex $B0))) (iter_any (bytes $P0) $B0 (ne $B0 byte(48))))
-- Canonical root: crates/crunch-android-core/src/lib.rs:140 `valid_record_blake3`
-- ===========================================================================

-- [syntactic] crates/crunch-android-core/src/lib.rs:140 `valid_record_blake3` ≡ crates/crunch-esp-idf-core/src/lib.rs:90 `digest`
namespace MantleFam04_40_valid_record_blake3_digest

def __vein_left (value : (List UInt8)) : Bool :=
  (((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))))) && ((value).any (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8))))))

def __vein_right (value : (List UInt8)) : Bool :=
  (((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))))) && ((value).any (fun b_1 : UInt8 => (!(b_1 == (48 : UInt8))))))

theorem vein_equiv_valid_record_blake3_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try simp only [List.any_eq_not_all_not, Bool.not_not]
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b_1 : UInt8 => !(!(b_1 == (48 : UInt8)))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b_1 : UInt8 => (!(b_1 == (48 : UInt8)))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals try rw [show (fun byte_1 : UInt8 => !(!(byte_1 == (48 : UInt8)))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals try rw [show (fun byte_1 : UInt8 => !(!(byte_1 == (48 : UInt8)))) = (fun b_1 : UInt8 => !(!(b_1 == (48 : UInt8)))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals try rw [show (fun byte_1 : UInt8 => !(!(byte_1 == (48 : UInt8)))) = (fun b_1 : UInt8 => (!(b_1 == (48 : UInt8)))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals try rw [show (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8)))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals try rw [show (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8)))) = (fun b_1 : UInt8 => !(!(b_1 == (48 : UInt8)))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals try rw [show (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8)))) = (fun b_1 : UInt8 => (!(b_1 == (48 : UInt8)))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam04_40_valid_record_blake3_digest

-- [syntactic] crates/crunch-android-core/src/lib.rs:140 `valid_record_blake3` ≡ crates/crunch-model-conversion-core/src/lib.rs:73 `digest`
namespace MantleFam04_41_valid_record_blake3_digest

def __vein_left (value : (List UInt8)) : Bool :=
  (((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))))) && ((value).any (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8))))))

def __vein_right (value : (List UInt8)) : Bool :=
  (((((value).length.toUInt64) == (64 : UInt64)) && ((value).all (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))))) && ((value).any (fun b_1 : UInt8 => (!(b_1 == (48 : UInt8))))))

theorem vein_equiv_valid_record_blake3_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try simp only [List.any_eq_not_all_not, Bool.not_not]
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b_1 : UInt8 => !(!(b_1 == (48 : UInt8)))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch0 : UInt8 := byte; (((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8))) || ((__vein_ch0 >= (65 : UInt8)) && (__vein_ch0 <= (70 : UInt8))) || ((__vein_ch0 >= (97 : UInt8)) && (__vein_ch0 <= (102 : UInt8))))) && (!(let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (65 : UInt8)) && (__vein_ch1 <= (90 : UInt8))))))) = (fun b_1 : UInt8 => (!(b_1 == (48 : UInt8)))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals try rw [show (fun byte_1 : UInt8 => !(!(byte_1 == (48 : UInt8)))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals try rw [show (fun byte_1 : UInt8 => !(!(byte_1 == (48 : UInt8)))) = (fun b_1 : UInt8 => !(!(b_1 == (48 : UInt8)))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals try rw [show (fun byte_1 : UInt8 => !(!(byte_1 == (48 : UInt8)))) = (fun b_1 : UInt8 => (!(b_1 == (48 : UInt8)))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals try rw [show (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8)))) = (fun b : UInt8 => ((let __vein_ch0 : UInt8 := b; ((__vein_ch0 >= (48 : UInt8)) && (__vein_ch0 <= (57 : UInt8)))) || (let __vein_r1 : UInt8 := b; ((__vein_r1 >= (97 : UInt8)) && (__vein_r1 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals try rw [show (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8)))) = (fun b_1 : UInt8 => !(!(b_1 == (48 : UInt8)))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals try rw [show (fun byte_1 : UInt8 => (!(byte_1 == (48 : UInt8)))) = (fun b_1 : UInt8 => (!(b_1 == (48 : UInt8)))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam04_41_valid_record_blake3_digest
-- ===========================================================================
-- Family 5: 2 functions, 1 verified pairs
-- Canonical IR: (opt_is_some_and (strip_prefix $P0 $P1) $B0 (and (eq (len $B0) int(64)) (iter_all (bytes $B0) $B1 (is_ascii_lower_hex $B1))))
-- Canonical root: crates/crunch-composition-core/src/lib.rs:922 `is_ref`
-- ===========================================================================

-- [syntactic] crates/crunch-composition-core/src/lib.rs:922 `is_ref` ≡ crates/crunch-eval-budget-core/src/lib.rs:786 `is_ref`
namespace MantleFam05_42_is_ref_is_ref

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
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam05_42_is_ref_is_ref
-- ===========================================================================
-- Family 6: 2 functions, 1 verified pairs
-- Canonical IR: (opt_is_some_and (strip_prefix $P0 str("b3:")) $B0 (and (eq (len $B0) int(64)) (iter_all (bytes $B0) $B1 (is_ascii_lower_hex $B1))))
-- Canonical root: crates/crunch-store/src/roots.rs:965 `is_blake3_identity`
-- ===========================================================================

-- [egraph-rewrite] crates/crunch-store/src/roots.rs:965 `is_blake3_identity` ≡ crates/crunch-verification-bridge-core/src/lib.rs:191 `is_canonical_digest`
namespace MantleFam06_43_is_blake3_identity_is_canonical_digest

def __vein_stripPrefix {α : Type} [BEq α] : List α → List α → Option (List α)
  | rest, [] => Option.some rest
  | x :: rest, p :: ps => if x == p then __vein_stripPrefix rest ps else Option.none
  | [], _ :: _ => Option.none

def __vein_left (value : (List UInt8)) : Bool :=
  (let __vein_m0 : (Option (List UInt8)) := (__vein_stripPrefix value [(98 : UInt8), (51 : UInt8), (58 : UInt8)]); (match __vein_m0 with | Option.some __vein_v1 => (let hex : (List UInt8) := __vein_v1; ((((hex).length.toUInt64) == (64 : UInt64)) && ((hex).all (fun byte : UInt8 => ((let __vein_ch2 : UInt8 := byte; (((__vein_ch2 >= (48 : UInt8)) && (__vein_ch2 <= (57 : UInt8))) || ((__vein_ch2 >= (65 : UInt8)) && (__vein_ch2 <= (70 : UInt8))) || ((__vein_ch2 >= (97 : UInt8)) && (__vein_ch2 <= (102 : UInt8))))) && (!(let __vein_ch3 : UInt8 := byte; ((__vein_ch3 >= (65 : UInt8)) && (__vein_ch3 <= (90 : UInt8)))))))))) | Option.none => false))

def __vein_right (packaging_identity : (List UInt8)) : Bool :=
  (match (__vein_stripPrefix packaging_identity [(98 : UInt8), (51 : UInt8), (58 : UInt8)]) with | Option.some __vein_v0 => (let hex : (List UInt8) := __vein_v0; ((((hex).length.toUInt64) == (64 : UInt64)) && ((hex).all (fun byte : UInt8 => ((let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (48 : UInt8)) && (__vein_ch1 <= (57 : UInt8)))) || (let __vein_r2 : UInt8 := byte; ((__vein_r2 >= (97 : UInt8)) && (__vein_r2 <= (102 : UInt8))))))))) | Option.none => false)

theorem vein_equiv_is_blake3_identity_is_canonical_digest (arg_0 : (List UInt8)) :
    __vein_left arg_0 = __vein_right arg_0 := by
  unfold __vein_left __vein_right
  all_goals try rw [show (fun byte : UInt8 => ((let __vein_ch2 : UInt8 := byte; (((__vein_ch2 >= (48 : UInt8)) && (__vein_ch2 <= (57 : UInt8))) || ((__vein_ch2 >= (65 : UInt8)) && (__vein_ch2 <= (70 : UInt8))) || ((__vein_ch2 >= (97 : UInt8)) && (__vein_ch2 <= (102 : UInt8))))) && (!(let __vein_ch3 : UInt8 := byte; ((__vein_ch3 >= (65 : UInt8)) && (__vein_ch3 <= (90 : UInt8))))))) = (fun byte : UInt8 => ((let __vein_ch1 : UInt8 := byte; ((__vein_ch1 >= (48 : UInt8)) && (__vein_ch1 <= (57 : UInt8)))) || (let __vein_r2 : UInt8 := byte; ((__vein_r2 >= (97 : UInt8)) && (__vein_r2 <= (102 : UInt8)))))) by funext __vein_x; first | bv_decide (config := { acNf := true }) | bv_decide | grind]
  all_goals
    first
    | with_reducible rfl
    | rfl
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam06_43_is_blake3_identity_is_canonical_digest
-- ===========================================================================
-- Family 7: 2 functions, 1 verified pairs
-- Canonical IR: (or (eq $P0 str("optional")) (eq $P0 str("required")))
-- Canonical root: crates/crunch-release-core/src/content_bound_requirements.rs:604 `content_bound_requirement_mode_is_supported_borrowed`
-- ===========================================================================

-- [syntactic] crates/crunch-release-core/src/content_bound_requirements.rs:604 `content_bound_requirement_mode_is_supported_borrowed` ≡ crates/crunch-release-core/src/manifest.rs:1308 `stack_provenance_mode_is_supported`
namespace MantleFam07_44_content_bound_requirement_mode_is_supported_borrowed_stack_provenance_mode_is_supported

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
    | bv_decide (config := { acNf := true })
    | bv_decide
    | ac_rfl
    | grind
    | decide
    | omega
    | simp
    | (try dsimp only; repeat split; all_goals first | first | with_reducible rfl | rfl | bv_decide (config := { acNf := true }) | bv_decide | ac_rfl | grind | decide | omega | simp | (exfalso; first | bv_decide (config := { acNf := true }) | bv_decide | grind | omega))

end MantleFam07_44_content_bound_requirement_mode_is_supported_borrowed_stack_provenance_mode_is_supported
