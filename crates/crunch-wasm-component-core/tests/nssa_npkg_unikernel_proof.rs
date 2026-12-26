#![forbid(unsafe_code)]

//! End-to-end proof harness for Cross-OS Determinism Leap D4:
//! - Canonical α-equivalent NSSA IR digest invariance (100/100 randomized α-renamings, host OS /
//!   debug metadata stripping, whitespace/comment stripping, and 100% mutation sensitivity).
//! - Zero-path content-addressed `npkg` manifest fail-closed validation against POSIX/Windows host
//!   path injections and impure network capabilities.
//! - Cross-OS deterministic build unikernel linear witness (`VerifiedDeterministicUnikernel`)
//!   bit-for-bit identical canonical execution digest across all 4 host hypervisor/sandbox backends
//!   (`LinuxKvm`, `DarwinHypervisorFramework`, `WindowsWhpx`, `PortableWasi`).

use std::collections::BTreeMap;

use crunch_wasm_component_core::unikernel_npkg_seam::CanonicalNpkgManifest;
use crunch_wasm_component_core::unikernel_npkg_seam::CanonicalNssaModule;
use crunch_wasm_component_core::unikernel_npkg_seam::DETERMINISTIC_UNIKERNEL_SCHEMA_V1;
use crunch_wasm_component_core::unikernel_npkg_seam::DeterministicUnikernelSpec;
use crunch_wasm_component_core::unikernel_npkg_seam::HypervisorBackend;
use crunch_wasm_component_core::unikernel_npkg_seam::NPKG_MANIFEST_SCHEMA_V1;
use crunch_wasm_component_core::unikernel_npkg_seam::NpkgCapability;
use crunch_wasm_component_core::unikernel_npkg_seam::NpkgDep;
use crunch_wasm_component_core::unikernel_npkg_seam::NpkgManifest;
use crunch_wasm_component_core::unikernel_npkg_seam::NssaBinOp;
use crunch_wasm_component_core::unikernel_npkg_seam::NssaConst;
use crunch_wasm_component_core::unikernel_npkg_seam::NssaDebugMetadata;
use crunch_wasm_component_core::unikernel_npkg_seam::NssaEffect;
use crunch_wasm_component_core::unikernel_npkg_seam::NssaFunction;
use crunch_wasm_component_core::unikernel_npkg_seam::NssaInstr;
use crunch_wasm_component_core::unikernel_npkg_seam::NssaInstrKind;
use crunch_wasm_component_core::unikernel_npkg_seam::NssaModule;
use crunch_wasm_component_core::unikernel_npkg_seam::NssaParam;
use crunch_wasm_component_core::unikernel_npkg_seam::NssaType;
use crunch_wasm_component_core::unikernel_npkg_seam::NssaUnaryOp;
use crunch_wasm_component_core::unikernel_npkg_seam::SeamError;
use crunch_wasm_component_core::unikernel_npkg_seam::UnikernelRngPolicy;
use crunch_wasm_component_core::unikernel_npkg_seam::VirtualTmpfsEntry;
use crunch_wasm_component_core::unikernel_npkg_seam::canonicalize_nssa_module;
use crunch_wasm_component_core::unikernel_npkg_seam::parse_nssa_text;
use crunch_wasm_component_core::unikernel_npkg_seam::validate_and_seal_npkg;
use crunch_wasm_component_core::unikernel_npkg_seam::verify_deterministic_unikernel;

const ALPHA_RENAMING_TRIALS: usize = 100;

/// Deterministic BLAKE3-based token stream for reproducible randomized α-renamings.
struct DeterministicTokenStream {
    counter: u64,
}

impl DeterministicTokenStream {
    const fn new(seed: u64) -> Self {
        Self { counter: seed }
    }

    fn next_token(&mut self) -> u64 {
        let mut input = [0u8; 16];
        input[..8].copy_from_slice(&self.counter.to_le_bytes());
        input[8..].copy_from_slice(b"mantled4");
        self.counter = self.counter.wrapping_add(1);
        let digest = blake3::hash(&input);
        let mut out = [0u8; 8];
        out.copy_from_slice(&digest.as_bytes()[..8]);
        u64::from_le_bytes(out)
    }

    fn next_ident(&mut self, prefix: &str, idx: usize) -> String {
        let token = self.next_token();
        format!("%{prefix}_{idx}_{token:016x}")
    }
}

fn baseline_nssa_module() -> NssaModule {
    let helper_fn = NssaFunction {
        symbol: "mix_words".to_string(),
        params: vec![
            NssaParam {
                name: "%seed".to_string(),
                ty: NssaType::U64,
            },
            NssaParam {
                name: "%word".to_string(),
                ty: NssaType::U64,
            },
        ],
        return_ty: NssaType::U64,
        declared_effects: vec![NssaEffect::Pure],
        instrs: vec![
            NssaInstr {
                result: Some("%salt".to_string()),
                result_ty: NssaType::U64,
                kind: NssaInstrKind::Const {
                    value: NssaConst::U64(0x9e37_79b9_7f4a_7c15),
                },
                effect: NssaEffect::Pure,
                debug_comment: Some("golden ratio salt".to_string()),
                source_span: Some("/home/dev/repo/mix.nssa:12:4".to_string()),
            },
            NssaInstr {
                result: Some("%xored".to_string()),
                result_ty: NssaType::U64,
                kind: NssaInstrKind::Binary {
                    op: NssaBinOp::BitXor,
                    lhs: "%seed".to_string(),
                    rhs: "%word".to_string(),
                },
                effect: NssaEffect::Pure,
                debug_comment: Some("mix input word".to_string()),
                source_span: Some("/home/dev/repo/mix.nssa:13:4".to_string()),
            },
            NssaInstr {
                result: Some("%acc".to_string()),
                result_ty: NssaType::U64,
                kind: NssaInstrKind::Binary {
                    op: NssaBinOp::Add,
                    lhs: "%xored".to_string(),
                    rhs: "%salt".to_string(),
                },
                effect: NssaEffect::Pure,
                debug_comment: Some("accumulate".to_string()),
                source_span: Some("/home/dev/repo/mix.nssa:14:4".to_string()),
            },
            NssaInstr {
                result: Some("%flipped".to_string()),
                result_ty: NssaType::U64,
                kind: NssaInstrKind::Unary {
                    op: NssaUnaryOp::BitNot,
                    operand: "%acc".to_string(),
                },
                effect: NssaEffect::Pure,
                debug_comment: None,
                source_span: None,
            },
            NssaInstr {
                result: None,
                result_ty: NssaType::Unit,
                kind: NssaInstrKind::Return {
                    value: Some("%flipped".to_string()),
                },
                effect: NssaEffect::Pure,
                debug_comment: None,
                source_span: None,
            },
        ],
        debug_notes: vec!["origin=linux-x86_64".to_string()],
    };

    let entry_fn = NssaFunction {
        symbol: "build_digest_kernel".to_string(),
        params: vec![
            NssaParam {
                name: "%flag".to_string(),
                ty: NssaType::Bool,
            },
            NssaParam {
                name: "%lhs_in".to_string(),
                ty: NssaType::U64,
            },
            NssaParam {
                name: "%rhs_in".to_string(),
                ty: NssaType::U64,
            },
        ],
        return_ty: NssaType::U64,
        declared_effects: vec![NssaEffect::Pure, NssaEffect::FsReadOnly, NssaEffect::ClockVirtual],
        instrs: vec![
            NssaInstr {
                result: Some("%mixed".to_string()),
                result_ty: NssaType::U64,
                kind: NssaInstrKind::Call {
                    callee: "mix_words".to_string(),
                    args: vec!["%lhs_in".to_string(), "%rhs_in".to_string()],
                },
                effect: NssaEffect::FsReadOnly,
                debug_comment: Some("invoke pure mixer with readonly fs effect tag".to_string()),
                source_span: Some("/home/dev/repo/kernel.nssa:28:8".to_string()),
            },
            NssaInstr {
                result: Some("%pair".to_string()),
                result_ty: NssaType::Tuple(vec![NssaType::U64, NssaType::U64]),
                kind: NssaInstrKind::TupleMake {
                    elems: vec!["%mixed".to_string(), "%rhs_in".to_string()],
                },
                effect: NssaEffect::Pure,
                debug_comment: None,
                source_span: None,
            },
            NssaInstr {
                result: Some("%first".to_string()),
                result_ty: NssaType::U64,
                kind: NssaInstrKind::TupleGet {
                    tuple: "%pair".to_string(),
                    index: 0,
                },
                effect: NssaEffect::Pure,
                debug_comment: None,
                source_span: None,
            },
            NssaInstr {
                result: Some("%chosen".to_string()),
                result_ty: NssaType::U64,
                kind: NssaInstrKind::Select {
                    cond: "%flag".to_string(),
                    then_val: "%first".to_string(),
                    else_val: "%lhs_in".to_string(),
                },
                effect: NssaEffect::ClockVirtual,
                debug_comment: Some("deterministic branchless select".to_string()),
                source_span: Some("/home/dev/repo/kernel.nssa:35:8".to_string()),
            },
            NssaInstr {
                result: None,
                result_ty: NssaType::Unit,
                kind: NssaInstrKind::Return {
                    value: Some("%chosen".to_string()),
                },
                effect: NssaEffect::Pure,
                debug_comment: None,
                source_span: None,
            },
        ],
        debug_notes: vec!["builder=/home/dev/mantle".to_string()],
    };

    NssaModule {
        module_name: "mantle.d4.determinism_kernel".to_string(),
        functions: vec![helper_fn, entry_fn],
        debug_metadata: NssaDebugMetadata {
            source_file: Some("/home/dev/mantle/src/kernel.nssa".to_string()),
            host_os: Some("linux".to_string()),
            host_arch: Some("x86_64".to_string()),
            build_dir: Some("/tmp/build-linux-0".to_string()),
            comments: vec!["linux host build".to_string()],
        },
    }
}

fn alpha_rename_module(base: &NssaModule, rng: &mut DeterministicTokenStream, trial: usize) -> NssaModule {
    const HOST_OSES: [&str; 4] = ["linux", "darwin", "windows", "wasi"];
    const HOST_ARCHES: [&str; 4] = ["x86_64", "aarch64", "riscv64", "wasm32"];
    const HOST_PATHS: [&str; 4] = [
        "/home/ci/workspace/kernel.nssa",
        "/Users/alice/Projects/mantle/kernel.nssa",
        "C:\\Users\\builder\\src\\kernel.nssa",
        "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-src/kernel.nssa",
    ];

    let mut renamed_functions = Vec::with_capacity(base.functions.len());
    for func in &base.functions {
        let mut map: BTreeMap<String, String> = BTreeMap::new();
        let mut new_params = Vec::with_capacity(func.params.len());
        for (p_idx, p) in func.params.iter().enumerate() {
            let fresh = rng.next_ident("my_renamed_param", trial * 32 + p_idx);
            map.insert(p.name.clone(), fresh.clone());
            new_params.push(NssaParam {
                name: fresh,
                ty: p.ty.clone(),
            });
        }

        let mut new_instrs = Vec::with_capacity(func.instrs.len());
        for (i_idx, instr) in func.instrs.iter().enumerate() {
            let remap = |s: &str| map.get(s).cloned().unwrap_or_else(|| s.to_string());
            let new_kind = match &instr.kind {
                NssaInstrKind::Const { value } => NssaInstrKind::Const { value: value.clone() },
                NssaInstrKind::Unary { op, operand } => NssaInstrKind::Unary {
                    op: *op,
                    operand: remap(operand),
                },
                NssaInstrKind::Binary { op, lhs, rhs } => NssaInstrKind::Binary {
                    op: *op,
                    lhs: remap(lhs),
                    rhs: remap(rhs),
                },
                NssaInstrKind::Call { callee, args } => NssaInstrKind::Call {
                    callee: callee.clone(),
                    args: args.iter().map(|a| remap(a)).collect(),
                },
                NssaInstrKind::Select {
                    cond,
                    then_val,
                    else_val,
                } => NssaInstrKind::Select {
                    cond: remap(cond),
                    then_val: remap(then_val),
                    else_val: remap(else_val),
                },
                NssaInstrKind::TupleMake { elems } => NssaInstrKind::TupleMake {
                    elems: elems.iter().map(|e| remap(e)).collect(),
                },
                NssaInstrKind::TupleGet { tuple, index } => NssaInstrKind::TupleGet {
                    tuple: remap(tuple),
                    index: *index,
                },
                NssaInstrKind::Return { value } => NssaInstrKind::Return {
                    value: value.as_ref().map(|v| remap(v)),
                },
            };

            let new_result = instr.result.as_ref().map(|old_def| {
                let fresh = rng.next_ident("my_renamed_var", trial * 64 + i_idx);
                map.insert(old_def.clone(), fresh.clone());
                fresh
            });

            new_instrs.push(NssaInstr {
                result: new_result,
                result_ty: instr.result_ty.clone(),
                kind: new_kind,
                effect: instr.effect,
                debug_comment: Some(format!("trial {trial} instr {i_idx} rand={}", rng.next_token())),
                source_span: Some(format!("{}:{}:1", HOST_PATHS[trial % HOST_PATHS.len()], i_idx + 1)),
            });
        }

        let mut effects = func.declared_effects.clone();
        if trial % 2 == 1 {
            effects.reverse();
            if let Some(&first) = effects.first() {
                effects.push(first);
            }
        }

        renamed_functions.push(NssaFunction {
            symbol: func.symbol.clone(),
            params: new_params,
            return_ty: func.return_ty.clone(),
            declared_effects: effects,
            instrs: new_instrs,
            debug_notes: vec![format!("trial={trial}"), format!("host={}", HOST_OSES[trial % 4])],
        });
    }

    if trial % 2 == 1 {
        renamed_functions.reverse();
    }

    NssaModule {
        module_name: base.module_name.clone(),
        functions: renamed_functions,
        debug_metadata: NssaDebugMetadata {
            source_file: Some(HOST_PATHS[trial % HOST_PATHS.len()].to_string()),
            host_os: Some(HOST_OSES[trial % HOST_OSES.len()].to_string()),
            host_arch: Some(HOST_ARCHES[(trial / 2) % HOST_ARCHES.len()].to_string()),
            build_dir: Some(format!("/tmp/build-dir-trial-{trial}")),
            comments: vec![format!("randomized comment {}", rng.next_token())],
        },
    }
}

fn baseline_npkg_manifest(canonical_nssa: &CanonicalNssaModule) -> NpkgManifest {
    NpkgManifest {
        schema: NPKG_MANIFEST_SCHEMA_V1.to_string(),
        package_name: "mantle-d4-kernel".to_string(),
        package_version: "1.0.0".to_string(),
        ir_digest_hex: canonical_nssa.digest_hex().to_string(),
        deps: vec![
            NpkgDep {
                role: "core-runtime".to_string(),
                digest_hex: "11".repeat(32),
                required_abi_digest: "22".repeat(32),
            },
            NpkgDep {
                role: "crypto-primitives".to_string(),
                digest_hex: "33".repeat(32),
                required_abi_digest: "44".repeat(32),
            },
        ],
        capabilities: vec![
            NpkgCapability::Pure,
            NpkgCapability::FsReadOnly,
            NpkgCapability::ClockVirtual,
            NpkgCapability::RngDeterministic,
            NpkgCapability::NetDenied,
        ],
        pure_build: true,
        build_args: vec!["--opt-level=3".to_string(), "--target-abi=nssa-v1".to_string()],
        metadata_tags: vec![
            ("tier".to_string(), "deterministic-pure".to_string()),
            ("seam".to_string(), "mantle-d4".to_string()),
        ],
    }
}

fn baseline_unikernel_spec(backend: HypervisorBackend, reverse_tmpfs: bool) -> DeterministicUnikernelSpec {
    let mut tmpfs = vec![
        VirtualTmpfsEntry {
            virtual_path: "work/input/manifest.bin".to_string(),
            content_digest_hex: "aa".repeat(32),
            mode: 0o444,
        },
        VirtualTmpfsEntry {
            virtual_path: "work/stage/ir.nssa".to_string(),
            content_digest_hex: "bb".repeat(32),
            mode: 0o644,
        },
        VirtualTmpfsEntry {
            virtual_path: "work/bin/runner".to_string(),
            content_digest_hex: "cc".repeat(32),
            mode: 0o555,
        },
    ];
    if reverse_tmpfs {
        tmpfs.reverse();
    }

    DeterministicUnikernelSpec {
        schema: DETERMINISTIC_UNIKERNEL_SCHEMA_V1.to_string(),
        host_backend: backend,
        composefs_fsverity_root_hex: "fe".repeat(32),
        virtual_epoch_ns: 0,
        rng_policy: UnikernelRngPolicy::DeterministicInputDerived,
        network_stack_linked: false,
        virtual_tmpfs_entries: tmpfs,
        memory_mib: 512,
        vcpu_count: 1,
    }
}

fn verify_semantic_mutations(base: &NssaModule, baseline_digest: [u8; 32]) -> (usize, usize) {
    let mut semantic_mutations_flipped = 0usize;

    // 1. Opcode mutation (`Add` -> `Sub`)
    let mut m_op = base.clone();
    m_op.functions[0].instrs[2].kind = NssaInstrKind::Binary {
        op: NssaBinOp::Sub,
        lhs: "%xored".to_string(),
        rhs: "%salt".to_string(),
    };
    assert_ne!(canonicalize_nssa_module(&m_op).expect("m_op").digest(), baseline_digest);
    semantic_mutations_flipped += 1;

    // 2. Constant mutation (+1 on salt)
    let mut m_const = base.clone();
    m_const.functions[0].instrs[0].kind = NssaInstrKind::Const {
        value: NssaConst::U64(0x9e37_79b9_7f4a_7c16),
    };
    assert_ne!(canonicalize_nssa_module(&m_const).expect("m_const").digest(), baseline_digest);
    semantic_mutations_flipped += 1;

    // 3. Type mutation (`U64` -> `I64` on param)
    let mut m_ty = base.clone();
    m_ty.functions[0].params[0].ty = NssaType::I64;
    assert_ne!(canonicalize_nssa_module(&m_ty).expect("m_ty").digest(), baseline_digest);
    semantic_mutations_flipped += 1;

    // 4. Effect mutation (add `RngDeterministic` to instruction and function effects)
    let mut m_eff = base.clone();
    m_eff.functions[0].declared_effects.push(NssaEffect::RngDeterministic);
    m_eff.functions[0].instrs[2].effect = NssaEffect::RngDeterministic;
    assert_ne!(canonicalize_nssa_module(&m_eff).expect("m_eff").digest(), baseline_digest);
    semantic_mutations_flipped += 1;

    // 5. Operand order mutation (swap Select then/else branches)
    let mut m_sel = base.clone();
    m_sel.functions[1].instrs[3].kind = NssaInstrKind::Select {
        cond: "%flag".to_string(),
        then_val: "%lhs_in".to_string(),
        else_val: "%first".to_string(),
    };
    assert_ne!(canonicalize_nssa_module(&m_sel).expect("m_sel").digest(), baseline_digest);
    semantic_mutations_flipped += 1;

    // 6. Unary opcode mutation (`BitNot` -> `Neg`)
    let mut m_unary = base.clone();
    m_unary.functions[0].instrs[3].kind = NssaInstrKind::Unary {
        op: NssaUnaryOp::Neg,
        operand: "%acc".to_string(),
    };
    assert_ne!(canonicalize_nssa_module(&m_unary).expect("m_unary").digest(), baseline_digest);
    semantic_mutations_flipped += 1;

    // 7. Tuple index mutation (`0` -> `1`)
    let mut m_tget = base.clone();
    m_tget.functions[1].instrs[2].kind = NssaInstrKind::TupleGet {
        tuple: "%pair".to_string(),
        index: 1,
    };
    assert_ne!(canonicalize_nssa_module(&m_tget).expect("m_tget").digest(), baseline_digest);
    semantic_mutations_flipped += 1;

    // 8. Callee symbol mutation
    let mut m_callee = base.clone();
    m_callee.functions[1].instrs[0].kind = NssaInstrKind::Call {
        callee: "mix_words_v2".to_string(),
        args: vec!["%lhs_in".to_string(), "%rhs_in".to_string()],
    };
    assert_ne!(canonicalize_nssa_module(&m_callee).expect("m_callee").digest(), baseline_digest);
    semantic_mutations_flipped += 1;

    // Fail-closed malformed SSA / undeclared effect checks
    let mut invalid_ssa_rejected = 0usize;

    // 9. Undefined SSA use
    let mut m_undef = base.clone();
    m_undef.functions[0].instrs[1].kind = NssaInstrKind::Binary {
        op: NssaBinOp::BitXor,
        lhs: "%never_defined".to_string(),
        rhs: "%word".to_string(),
    };
    assert!(matches!(canonicalize_nssa_module(&m_undef), Err(SeamError::UndefinedSsaValue { .. })));
    invalid_ssa_rejected += 1;

    // 10. Duplicate SSA def
    let mut m_dup = base.clone();
    m_dup.functions[0].instrs[1].result = Some("%salt".to_string());
    assert!(matches!(canonicalize_nssa_module(&m_dup), Err(SeamError::DuplicateSsaDefinition { .. })));
    invalid_ssa_rejected += 1;

    // 11. Undeclared effect
    let mut m_undec_eff = base.clone();
    m_undec_eff.functions[0].instrs[2].effect = NssaEffect::FsReadOnly;
    assert!(matches!(canonicalize_nssa_module(&m_undec_eff), Err(SeamError::UndeclaredEffect { .. })));
    invalid_ssa_rejected += 1;

    (semantic_mutations_flipped, invalid_ssa_rejected)
}

fn verify_npkg_fail_closed_suite(canonical_nssa: &CanonicalNssaModule) -> (CanonicalNpkgManifest, usize) {
    let valid_manifest = baseline_npkg_manifest(canonical_nssa);
    let sealed = validate_and_seal_npkg(&valid_manifest).expect("valid zero-path npkg must seal");

    // Reordering deps/capabilities/tags must produce identical canonical manifest digest.
    let mut reordered = valid_manifest.clone();
    reordered.deps.reverse();
    reordered.capabilities.reverse();
    reordered.metadata_tags.reverse();
    let sealed_reordered = validate_and_seal_npkg(&reordered).expect("reordered npkg must seal");
    assert_eq!(sealed.digest(), sealed_reordered.digest());

    let mut rejected = 0usize;

    // Host path injections across all forbidden prefixes/roots
    let forbidden_paths = [
        "/nix/store/0123456789abcdef0123456789abcdef-glibc-2.40/lib",
        "/usr/lib/libSystem.B.dylib",
        "/opt/homebrew/opt/openssl@3/lib",
        "/Users/alice/.cargo/registry/src",
        "/home/builder/workspace/out",
        "C:\\Windows\\System32\\kernel32.dll",
        "C:\\Users\\runner\\AppData\\Local\\Temp",
        "flag=--sysroot=/nix/store/deadbeef-sysroot",
        "flag=-L/usr/local/lib",
        "flag=-I/Users/dev/include",
    ];
    for bad_path in forbidden_paths {
        let mut injected = valid_manifest.clone();
        injected.build_args.push(bad_path.to_string());
        let err = validate_and_seal_npkg(&injected).expect_err("host path injection must fail closed");
        assert!(
            matches!(err, SeamError::HostPathForbidden { .. }),
            "expected HostPathForbidden for `{bad_path}`, got `{err}`"
        );
        rejected += 1;
    }

    // Host path in metadata tag value
    let mut tag_injected = valid_manifest.clone();
    tag_injected.metadata_tags.push(("cc".to_string(), "/usr/bin/clang".to_string()));
    assert!(matches!(validate_and_seal_npkg(&tag_injected), Err(SeamError::HostPathForbidden { .. })));
    rejected += 1;

    // Impure NetAllowed capability on pure build
    let mut net_allowed = valid_manifest.clone();
    net_allowed.capabilities.push(NpkgCapability::NetAllowed);
    assert!(matches!(validate_and_seal_npkg(&net_allowed), Err(SeamError::ImpureCapabilityRejected { .. })));
    rejected += 1;

    // Missing NetDenied on pure build
    let mut missing_net_denied = valid_manifest.clone();
    missing_net_denied.capabilities.retain(|c| *c != NpkgCapability::NetDenied);
    assert!(matches!(validate_and_seal_npkg(&missing_net_denied), Err(SeamError::MissingNetDeniedCapability)));
    rejected += 1;

    // Malformed digest hex (uppercase / wrong length)
    let mut bad_digest = valid_manifest.clone();
    bad_digest.deps[0].digest_hex = "AA".repeat(32);
    assert!(matches!(validate_and_seal_npkg(&bad_digest), Err(SeamError::InvalidDigestHex { .. })));
    rejected += 1;

    // Duplicate dependency role
    let mut dup_role = valid_manifest.clone();
    dup_role.deps[1].role = dup_role.deps[0].role.clone();
    assert!(matches!(validate_and_seal_npkg(&dup_role), Err(SeamError::DuplicateDependencyRole { .. })));
    rejected += 1;

    (sealed, rejected)
}

fn verify_unikernel_fail_closed_suite(nssa: &CanonicalNssaModule, npkg: &CanonicalNpkgManifest) -> usize {
    let mut rejected = 0usize;

    // Non-zero virtual clock
    let mut bad_clock = baseline_unikernel_spec(HypervisorBackend::LinuxKvm, false);
    bad_clock.virtual_epoch_ns = 1_700_000_000_000_000_000;
    assert!(matches!(
        verify_deterministic_unikernel(&bad_clock, nssa, npkg),
        Err(SeamError::NonZeroVirtualClock { .. })
    ));
    rejected += 1;

    // Linked network stack
    let mut bad_net = baseline_unikernel_spec(HypervisorBackend::DarwinHypervisorFramework, false);
    bad_net.network_stack_linked = true;
    assert!(matches!(
        verify_deterministic_unikernel(&bad_net, nssa, npkg),
        Err(SeamError::NetworkStackForbidden)
    ));
    rejected += 1;

    // Multi-vCPU SMP nondeterminism
    let mut bad_vcpu = baseline_unikernel_spec(HypervisorBackend::WindowsWhpx, false);
    bad_vcpu.vcpu_count = 4;
    assert!(matches!(
        verify_deterministic_unikernel(&bad_vcpu, nssa, npkg),
        Err(SeamError::InvalidUnikernelResources { .. })
    ));
    rejected += 1;

    // Host path leaked into virtual tmpfs
    let mut bad_tmpfs = baseline_unikernel_spec(HypervisorBackend::PortableWasi, false);
    bad_tmpfs.virtual_tmpfs_entries.push(VirtualTmpfsEntry {
        virtual_path: "/nix/store/aaaa-evil/file".to_string(),
        content_digest_hex: "dd".repeat(32),
        mode: 0o444,
    });
    assert!(matches!(
        verify_deterministic_unikernel(&bad_tmpfs, nssa, npkg),
        Err(SeamError::HostPathForbidden { .. })
    ));
    rejected += 1;

    // IR digest mismatch between NSSA module and npkg manifest
    let mut other_mod = baseline_nssa_module();
    other_mod.functions[0].instrs[0].kind = NssaInstrKind::Const {
        value: NssaConst::U64(42),
    };
    let other_nssa = canonicalize_nssa_module(&other_mod).expect("other_nssa");
    let spec = baseline_unikernel_spec(HypervisorBackend::LinuxKvm, false);
    assert!(matches!(
        verify_deterministic_unikernel(&spec, &other_nssa, npkg),
        Err(SeamError::IrDigestMismatch { .. })
    ));
    rejected += 1;

    rejected
}

#[test]
fn duel_10_nssa_npkg_unikernel_end_to_end_proof() {
    let base_module = baseline_nssa_module();
    let baseline_canonical = canonicalize_nssa_module(&base_module).expect("canonicalize baseline NSSA module");
    let baseline_digest = baseline_canonical.digest();

    // 1. 100/100 randomized α-renamings + host metadata & order permutations => 0 divergences
    let mut rng = DeterministicTokenStream::new(0xD4_2026_1226_0001);
    let mut alpha_matches = 0usize;
    let mut alpha_divergences = 0usize;
    for trial in 0..ALPHA_RENAMING_TRIALS {
        let renamed = alpha_rename_module(&base_module, &mut rng, trial);
        let canonical = canonicalize_nssa_module(&renamed).expect("canonicalize renamed trial");
        if canonical.digest() == baseline_digest
            && canonical.canonical_ir_text() == baseline_canonical.canonical_ir_text()
        {
            alpha_matches += 1;
        } else {
            alpha_divergences += 1;
        }
    }
    assert_eq!(alpha_matches, ALPHA_RENAMING_TRIALS);
    assert_eq!(alpha_divergences, 0);

    // 2. Textual NSSA parser whitespace/comment/register-name invariance
    let text_a = r#"
// Built on linux x86_64
module mantle.d4.text_demo
fn sum_xor(%alpha: u64, %beta: u64) -> u64 [pure] {
  %k: u64 = const 7u64 !pure // constant salt
  %t0: u64 = add %alpha, %beta !pure
  %acc: u64 = bitxor %t0, %k !pure
  ret %acc !pure
}
"#;
    let text_b = "\n\nmodule mantle.d4.text_demo\n\n// Built on macOS arm64\nfn sum_xor(  %x_in : u64 , %y_in : u64 ) -> u64 [ pure ] {\n\t%salt_val : u64 = const 7u64 !pure\n\n\t%sum_tmp : u64 = add %x_in , %y_in !pure // different comment\n\t%my_renamed_var : u64 = bitxor %sum_tmp , %salt_val !pure\n\tret %my_renamed_var !pure\n}\n";
    let parsed_a = canonicalize_nssa_module(&parse_nssa_text(text_a).expect("parse text_a")).expect("canon text_a");
    let parsed_b = canonicalize_nssa_module(&parse_nssa_text(text_b).expect("parse text_b")).expect("canon text_b");
    assert_eq!(parsed_a.digest(), parsed_b.digest());

    // 3. Semantic mutation sensitivity (100% flip) + malformed SSA/effect fail-closed checks
    let (mutations_flipped, invalid_ssa_rejected) = verify_semantic_mutations(&base_module, baseline_digest);
    assert_eq!(mutations_flipped, 8);
    assert_eq!(invalid_ssa_rejected, 3);

    // 4. Zero-path `npkg` manifest sealing + fail-closed host path / impure capability rejection
    let (sealed_npkg, npkg_rejections) = verify_npkg_fail_closed_suite(&baseline_canonical);
    assert_eq!(npkg_rejections, 15);

    // 5. Cross-OS 4-backend deterministic unikernel plan bit-for-bit invariance
    let mut backend_digests: Vec<(&'static str, String)> = Vec::with_capacity(HypervisorBackend::ALL.len());
    let mut reference_exec_digest: Option<[u8; 32]> = None;
    let mut reference_rng_seed: Option<[u8; 32]> = None;

    for (idx, backend) in HypervisorBackend::ALL.iter().copied().enumerate() {
        let spec = baseline_unikernel_spec(backend, idx % 2 == 1);
        let witness = verify_deterministic_unikernel(&spec, &baseline_canonical, &sealed_npkg)
            .expect("valid deterministic unikernel spec must mint witness");

        assert_eq!(witness.host_backend(), backend);
        assert_eq!(witness.virtual_epoch_ns(), 0);
        assert!(!witness.network_stack_linked());
        assert_eq!(witness.vcpu_count(), 1);
        assert_eq!(witness.sorted_tmpfs_count(), 3);
        assert_eq!(witness.nssa_ir_digest(), baseline_digest);
        assert_eq!(witness.npkg_manifest_digest(), sealed_npkg.digest());
        assert!(witness.derived_rng_seed().is_some());

        let exec_digest = witness.canonical_execution_digest();
        let exec_hex = witness.canonical_execution_digest_hex();
        let rng_seed = witness.derived_rng_seed();

        if let Some(expected) = reference_exec_digest {
            assert_eq!(exec_digest, expected, "backend {} diverged!", backend.as_str());
        } else {
            reference_exec_digest = Some(exec_digest);
        }
        if let Some(expected_seed) = reference_rng_seed {
            assert_eq!(rng_seed, Some(expected_seed));
        } else {
            reference_rng_seed = rng_seed;
        }

        // Consume linear witness cleanly.
        let consumed_digest = witness.into_execution_digest();
        assert_eq!(consumed_digest, exec_digest);

        backend_digests.push((backend.as_str(), exec_hex));
    }

    // Also verify `RngDenied` invariance across all 4 backends (distinct from
    // DeterministicInputDerived).
    let mut rng_denied_digest: Option<[u8; 32]> = None;
    for backend in HypervisorBackend::ALL {
        let mut spec = baseline_unikernel_spec(backend, false);
        spec.rng_policy = UnikernelRngPolicy::RngDenied;
        let witness = verify_deterministic_unikernel(&spec, &baseline_canonical, &sealed_npkg)
            .expect("RngDenied unikernel spec must mint witness");
        assert!(witness.derived_rng_seed().is_none());
        let d = witness.into_execution_digest();
        assert_ne!(Some(d), reference_exec_digest);
        if let Some(prev) = rng_denied_digest {
            assert_eq!(d, prev);
        } else {
            rng_denied_digest = Some(d);
        }
    }

    let unikernel_rejections = verify_unikernel_fail_closed_suite(&baseline_canonical, &sealed_npkg);
    assert_eq!(unikernel_rejections, 5);

    let canonical_exec_hex = backend_digests[0].1.clone();
    let payload = serde_json::json!({
        "passed": true,
        "alpha_renaming_trials": ALPHA_RENAMING_TRIALS,
        "alpha_renaming_matches": alpha_matches,
        "alpha_renaming_divergences": alpha_divergences,
        "text_whitespace_comment_invariant": true,
        "semantic_mutations_tested": mutations_flipped,
        "semantic_mutations_flipped": mutations_flipped,
        "invalid_ssa_forms_rejected": invalid_ssa_rejected,
        "npkg_fail_closed_rejections": npkg_rejections,
        "unikernel_fail_closed_rejections": unikernel_rejections,
        "unikernel_backends_verified": HypervisorBackend::ALL.len(),
        "unikernel_backends_identical": true,
        "unikernel_rng_denied_identical": true,
        "backends": backend_digests.iter().map(|(name, digest)| serde_json::json!({
            "backend": name,
            "canonical_execution_digest_hex": digest,
        })).collect::<Vec<_>>(),
        "canonical_nssa_digest_hex": baseline_canonical.digest_hex(),
        "canonical_npkg_digest_hex": sealed_npkg.digest_hex(),
        "canonical_unikernel_execution_digest_hex": canonical_exec_hex,
    });

    println!("DUEL_10_JSON:{}", payload);
}
