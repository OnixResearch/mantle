#![forbid(unsafe_code)]

//! Post-POSIX Cross-OS Determinism Contract Seam (Leap D4):
//!
//! 1. **Canonical α-Equivalent NSSA IR Canonicalizer (`mantle.nssa-ir.v1`):** Parses and
//!    canonicalizes structured SSA IR modules, deterministically α-renaming local SSA identifiers
//!    (`%0`, `%1`, `%2`, ...) in topological definition order while stripping comments, whitespace,
//!    debug spans, and host OS/path metadata.
//! 2. **Zero-Path Content-Addressed `npkg` Manifest (`mantle.npkg.v1`):** Binds dependencies
//!    exclusively by 32-byte BLAKE3 content & ABI digests, declares explicit capability sets, and
//!    fails closed if any host OS path or impure network capability appears in a pure build.
//! 3. **Cross-OS Deterministic Build Unikernel Plan (`mantle.deterministic-unikernel.v1`):** Binds
//!    a sealed Composefs `fs-verity` rootfs digest, pinned virtual clock (`virtual_epoch_ns == 0`),
//!    deterministic input-derived RNG seed (or `RngDenied`), unlinked network stack
//!    (`network_stack_linked == false`), and sorted virtual tmpfs into a linear non-forgeable
//!    [`VerifiedDeterministicUnikernel`] witness whose canonical execution digest is bit-for-bit
//!    identical across `LinuxKvm`, `DarwinHypervisorFramework`, `WindowsWhpx`, and `PortableWasi`.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

/// Schema identifier for canonical α-equivalent NSSA IR modules.
pub const NSSA_IR_SCHEMA_V1: &str = "mantle.nssa-ir.v1";

/// Schema identifier for zero-path content-addressed `npkg` manifests.
pub const NPKG_MANIFEST_SCHEMA_V1: &str = "mantle.npkg.v1";

/// Schema identifier for deterministic cross-OS build unikernel plans.
pub const DETERMINISTIC_UNIKERNEL_SCHEMA_V1: &str = "mantle.deterministic-unikernel.v1";

/// Maximum number of functions permitted in a single NSSA module.
pub const MAX_NSSA_FUNCTIONS: usize = 256;

/// Maximum number of parameters permitted per NSSA function.
pub const MAX_NSSA_PARAMS: usize = 64;

/// Maximum number of SSA instructions permitted per NSSA function.
pub const MAX_NSSA_INSTRS_PER_FN: usize = 4_096;

/// Maximum number of content-addressed dependencies per `npkg` manifest.
pub const MAX_NPKG_DEPS: usize = 256;

/// Maximum number of capability entries per `npkg` manifest.
pub const MAX_NPKG_CAPABILITIES: usize = 16;

/// Maximum number of virtual tmpfs entries in a deterministic unikernel plan.
pub const MAX_TMPFS_ENTRIES: usize = 256;

/// Minimum allowed unikernel guest RAM in MiB.
pub const MIN_UNIKERNEL_MEMORY_MIB: u32 = 16;

/// Maximum allowed unikernel guest RAM in MiB.
pub const MAX_UNIKERNEL_MEMORY_MIB: u32 = 65_536;

/// Exact required vCPU count for deterministic non-SMP execution.
pub const DETERMINISTIC_VCPU_COUNT: u8 = 1;

const DIGEST_BYTES_LEN: usize = 32;
const DIGEST_HEX_LEN: usize = 64;

const NSSA_IR_HASH_DOMAIN: &[u8] = b"mantle.nssa-ir.v1\0";
const NPKG_MANIFEST_HASH_DOMAIN: &[u8] = b"mantle.npkg.v1\0";
const UNIKERNEL_PLAN_HASH_DOMAIN: &[u8] = b"mantle.deterministic-unikernel.v1\0";
const UNIKERNEL_RNG_SEED_DOMAIN: &[u8] = b"mantle.deterministic-unikernel.rng.v1\0";

/// Fail-closed error taxonomy for the NSSA / `npkg` / deterministic unikernel seam.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeamError {
    /// Expected a 64-character lowercase hexadecimal 32-byte digest.
    InvalidDigestHex { field: String },
    /// Schema string did not match the required v1 schema identifier.
    SchemaMismatch { expected: &'static str, actual: String },
    /// Required identifier or field was empty or malformed.
    InvalidIdentifier { field: String, detail: String },
    /// Input exceeded a static deterministic upper bound.
    BoundExceeded {
        field: &'static str,
        actual: usize,
        max: usize,
    },
    /// Duplicate function symbol encountered in an NSSA module.
    DuplicateFunctionSymbol { symbol: String },
    /// Duplicate SSA value definition encountered within a function.
    DuplicateSsaDefinition { function: String, value: String },
    /// Instruction referenced an SSA value not yet defined in topological order.
    UndefinedSsaValue { function: String, value: String },
    /// Malformed SSA instruction shape (e.g. `Return` with result binding or non-`Return` without).
    MalformedSsaInstruction {
        function: String,
        index: usize,
        detail: String,
    },
    /// Instruction exercised an effect not declared by its enclosing function.
    UndeclaredEffect { function: String, effect: NssaEffect },
    /// Textual NSSA IR parser failure.
    ParseError { line: usize, detail: String },
    /// Host OS filesystem path or drive letter leaked into a zero-path artifact.
    HostPathForbidden { field: String, offender: String },
    /// Duplicate dependency role encountered in an `npkg` manifest.
    DuplicateDependencyRole { role: String },
    /// Impure capability requested for a deterministic pure build.
    ImpureCapabilityRejected { capability: &'static str },
    /// Pure build manifest omitted mandatory `NetDenied` capability.
    MissingNetDeniedCapability,
    /// `npkg` manifest IR digest did not match the canonical NSSA IR digest.
    IrDigestMismatch {
        manifest_hex: String,
        canonical_hex: String,
    },
    /// Unikernel spec failed to pin the virtual clock to epoch 0.
    NonZeroVirtualClock { virtual_epoch_ns: u64 },
    /// Unikernel spec attempted to link a guest network stack.
    NetworkStackForbidden,
    /// Unikernel spec used a non-deterministic vCPU count or out-of-bounds memory size.
    InvalidUnikernelResources { detail: String },
    /// Unikernel spec requested deterministic RNG without `RngDeterministic` capability in `npkg`.
    MissingDeterministicRngCapability,
    /// Virtual tmpfs entry path was invalid, non-normalized, duplicated, or had a non-canonical
    /// mode.
    InvalidTmpfsEntry { path: String, detail: String },
}

impl fmt::Display for SeamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDigestHex { field } => {
                write!(f, "field `{field}` must be a 64-character lowercase hex 32-byte digest")
            }
            Self::SchemaMismatch { expected, actual } => {
                write!(f, "schema mismatch: expected `{expected}`, got `{actual}`")
            }
            Self::InvalidIdentifier { field, detail } => {
                write!(f, "invalid identifier in `{field}`: {detail}")
            }
            Self::BoundExceeded { field, actual, max } => {
                write!(f, "bound exceeded for `{field}`: {actual} > {max}")
            }
            Self::DuplicateFunctionSymbol { symbol } => {
                write!(f, "duplicate NSSA function symbol `{symbol}`")
            }
            Self::DuplicateSsaDefinition { function, value } => {
                write!(f, "duplicate SSA definition `{value}` in function `{function}`")
            }
            Self::UndefinedSsaValue { function, value } => {
                write!(f, "undefined SSA value `{value}` referenced in function `{function}`")
            }
            Self::MalformedSsaInstruction {
                function,
                index,
                detail,
            } => {
                write!(f, "malformed SSA instruction #{index} in function `{function}`: {detail}")
            }
            Self::UndeclaredEffect { function, effect } => {
                write!(f, "undeclared effect `{}` in function `{function}`", effect.as_str())
            }
            Self::ParseError { line, detail } => {
                write!(f, "NSSA parse error on line {line}: {detail}")
            }
            Self::HostPathForbidden { field, offender } => {
                write!(f, "forbidden host path in `{field}`: `{offender}`")
            }
            Self::DuplicateDependencyRole { role } => {
                write!(f, "duplicate npkg dependency role `{role}`")
            }
            Self::ImpureCapabilityRejected { capability } => {
                write!(f, "impure capability `{capability}` rejected for pure deterministic build")
            }
            Self::MissingNetDeniedCapability => f.write_str("pure npkg manifest must explicitly declare `NetDenied`"),
            Self::IrDigestMismatch {
                manifest_hex,
                canonical_hex,
            } => {
                write!(
                    f,
                    "npkg ir_digest_hex `{manifest_hex}` does not match canonical NSSA IR digest `{canonical_hex}`"
                )
            }
            Self::NonZeroVirtualClock { virtual_epoch_ns } => {
                write!(f, "deterministic unikernel requires virtual_epoch_ns == 0, got {virtual_epoch_ns}")
            }
            Self::NetworkStackForbidden => {
                f.write_str("deterministic unikernel requires network_stack_linked == false")
            }
            Self::InvalidUnikernelResources { detail } => {
                write!(f, "invalid deterministic unikernel resources: {detail}")
            }
            Self::MissingDeterministicRngCapability => {
                f.write_str("DeterministicInputDerived RNG requires `RngDeterministic` in npkg capabilities")
            }
            Self::InvalidTmpfsEntry { path, detail } => {
                write!(f, "invalid virtual tmpfs entry `{path}`: {detail}")
            }
        }
    }
}

/// Validates and decodes a 64-character lowercase hexadecimal 32-byte digest.
pub fn parse_digest_hex_64(field: &str, hex: &str) -> Result<[u8; DIGEST_BYTES_LEN], SeamError> {
    if hex.len() != DIGEST_HEX_LEN {
        return Err(SeamError::InvalidDigestHex {
            field: field.to_string(),
        });
    }
    let bytes = hex.as_bytes();
    let mut out = [0u8; DIGEST_BYTES_LEN];
    for (idx, chunk) in bytes.chunks_exact(2).enumerate() {
        let hi = decode_lower_nibble(chunk[0]).ok_or_else(|| SeamError::InvalidDigestHex {
            field: field.to_string(),
        })?;
        let lo = decode_lower_nibble(chunk[1]).ok_or_else(|| SeamError::InvalidDigestHex {
            field: field.to_string(),
        })?;
        out[idx] = (hi << 4) | lo;
    }
    Ok(out)
}

/// Encodes a 32-byte digest as a 64-character lowercase hexadecimal string.
pub fn encode_digest_hex(bytes: &[u8; DIGEST_BYTES_LEN]) -> String {
    const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(DIGEST_HEX_LEN);
    for &byte in bytes {
        out.push(HEX_DIGITS[usize::from(byte >> 4)] as char);
        out.push(HEX_DIGITS[usize::from(byte & 0x0f)] as char);
    }
    debug_assert_eq!(out.len(), DIGEST_HEX_LEN);
    out
}

fn decode_lower_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

// ============================================================================
// Part A: Canonical α-Equivalent NSSA IR Canonicalizer (`mantle.nssa-ir.v1`)
// ============================================================================

/// Static type vocabulary for the NSSA IR contract seam.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum NssaType {
    Unit,
    Bool,
    I32,
    I64,
    U32,
    U64,
    Bytes,
    Handle { resource_tag: String },
    Tuple(Vec<NssaType>),
}

impl NssaType {
    fn encode_canonical(&self, hasher: &mut blake3::Hasher) {
        match self {
            Self::Unit => {
                hasher.update(&[0x01]);
            }
            Self::Bool => {
                hasher.update(&[0x02]);
            }
            Self::I32 => {
                hasher.update(&[0x03]);
            }
            Self::I64 => {
                hasher.update(&[0x04]);
            }
            Self::U32 => {
                hasher.update(&[0x05]);
            }
            Self::U64 => {
                hasher.update(&[0x06]);
            }
            Self::Bytes => {
                hasher.update(&[0x07]);
            }
            Self::Handle { resource_tag } => {
                hasher.update(&[0x08]);
                hash_str(hasher, resource_tag);
            }
            Self::Tuple(elems) => {
                hasher.update(&[0x09]);
                hash_len(hasher, elems.len());
                for elem in elems {
                    elem.encode_canonical(hasher);
                }
            }
        }
    }

    fn render_canonical(&self) -> String {
        match self {
            Self::Unit => "unit".to_string(),
            Self::Bool => "bool".to_string(),
            Self::I32 => "i32".to_string(),
            Self::I64 => "i64".to_string(),
            Self::U32 => "u32".to_string(),
            Self::U64 => "u64".to_string(),
            Self::Bytes => "bytes".to_string(),
            Self::Handle { resource_tag } => format!("handle<{resource_tag}>"),
            Self::Tuple(elems) => {
                let parts: Vec<String> = elems.iter().map(Self::render_canonical).collect();
                format!("({})", parts.join(", "))
            }
        }
    }
}

/// Deterministic effect classes tracked per NSSA instruction and function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum NssaEffect {
    Pure,
    FsReadOnly,
    ClockVirtual,
    RngDeterministic,
    MemoryAlloc,
    DeterministicTrap,
}

impl NssaEffect {
    /// Canonical stable wire label for this NSSA effect.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pure => "pure",
            Self::FsReadOnly => "fs_read_only",
            Self::ClockVirtual => "clock_virtual",
            Self::RngDeterministic => "rng_deterministic",
            Self::MemoryAlloc => "memory_alloc",
            Self::DeterministicTrap => "deterministic_trap",
        }
    }

    const fn tag(self) -> u8 {
        match self {
            Self::Pure => 0x01,
            Self::FsReadOnly => 0x02,
            Self::ClockVirtual => 0x03,
            Self::RngDeterministic => 0x04,
            Self::MemoryAlloc => 0x05,
            Self::DeterministicTrap => 0x06,
        }
    }
}

/// Constant literals permitted in NSSA IR instructions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NssaConst {
    Unit,
    Bool(bool),
    I32(i32),
    I64(i64),
    U32(u32),
    U64(u64),
    Bytes(Vec<u8>),
}

impl NssaConst {
    fn encode_canonical(&self, hasher: &mut blake3::Hasher) {
        match self {
            Self::Unit => {
                hasher.update(&[0x10]);
            }
            Self::Bool(v) => {
                hasher.update(&[0x11, u8::from(*v)]);
            }
            Self::I32(v) => {
                hasher.update(&[0x12]);
                hasher.update(&v.to_le_bytes());
            }
            Self::I64(v) => {
                hasher.update(&[0x13]);
                hasher.update(&v.to_le_bytes());
            }
            Self::U32(v) => {
                hasher.update(&[0x14]);
                hasher.update(&v.to_le_bytes());
            }
            Self::U64(v) => {
                hasher.update(&[0x15]);
                hasher.update(&v.to_le_bytes());
            }
            Self::Bytes(bytes) => {
                hasher.update(&[0x16]);
                hash_len(hasher, bytes.len());
                hasher.update(bytes);
            }
        }
    }

    fn render_canonical(&self) -> String {
        match self {
            Self::Unit => "unit".to_string(),
            Self::Bool(v) => format!("{v}"),
            Self::I32(v) => format!("{v}i32"),
            Self::I64(v) => format!("{v}i64"),
            Self::U32(v) => format!("{v}u32"),
            Self::U64(v) => format!("{v}u64"),
            Self::Bytes(bytes) => {
                let mut out = String::with_capacity(bytes.len().saturating_mul(2).saturating_add(2));
                out.push_str("0x");
                const HEX: &[u8; 16] = b"0123456789abcdef";
                for &b in bytes {
                    out.push(HEX[usize::from(b >> 4)] as char);
                    out.push(HEX[usize::from(b & 0x0f)] as char);
                }
                out
            }
        }
    }
}

/// Pure unary opcodes in NSSA IR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NssaUnaryOp {
    Neg,
    BitNot,
    BoolNot,
}

impl NssaUnaryOp {
    const fn tag(self) -> u8 {
        match self {
            Self::Neg => 0x20,
            Self::BitNot => 0x21,
            Self::BoolNot => 0x22,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Neg => "neg",
            Self::BitNot => "bitnot",
            Self::BoolNot => "boolnot",
        }
    }
}

/// Pure binary opcodes in NSSA IR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NssaBinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl NssaBinOp {
    const fn tag(self) -> u8 {
        match self {
            Self::Add => 0x30,
            Self::Sub => 0x31,
            Self::Mul => 0x32,
            Self::Div => 0x33,
            Self::Rem => 0x34,
            Self::BitAnd => 0x35,
            Self::BitOr => 0x36,
            Self::BitXor => 0x37,
            Self::Shl => 0x38,
            Self::Shr => 0x39,
            Self::Eq => 0x3a,
            Self::Ne => 0x3b,
            Self::Lt => 0x3c,
            Self::Le => 0x3d,
            Self::Gt => 0x3e,
            Self::Ge => 0x3f,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Sub => "sub",
            Self::Mul => "mul",
            Self::Div => "div",
            Self::Rem => "rem",
            Self::BitAnd => "bitand",
            Self::BitOr => "bitor",
            Self::BitXor => "bitxor",
            Self::Shl => "shl",
            Self::Shr => "shr",
            Self::Eq => "eq",
            Self::Ne => "ne",
            Self::Lt => "lt",
            Self::Le => "le",
            Self::Gt => "gt",
            Self::Ge => "ge",
        }
    }
}

/// Formal parameter of an NSSA function.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NssaParam {
    pub name: String,
    pub ty: NssaType,
}

/// Structured SSA instruction payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NssaInstrKind {
    Const {
        value: NssaConst,
    },
    Unary {
        op: NssaUnaryOp,
        operand: String,
    },
    Binary {
        op: NssaBinOp,
        lhs: String,
        rhs: String,
    },
    Call {
        callee: String,
        args: Vec<String>,
    },
    Select {
        cond: String,
        then_val: String,
        else_val: String,
    },
    TupleMake {
        elems: Vec<String>,
    },
    TupleGet {
        tuple: String,
        index: u32,
    },
    Return {
        value: Option<String>,
    },
}

/// Single SSA instruction, optionally carrying non-semantic debug annotations
/// that are stripped during canonicalization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NssaInstr {
    pub result: Option<String>,
    pub result_ty: NssaType,
    pub kind: NssaInstrKind,
    pub effect: NssaEffect,
    pub debug_comment: Option<String>,
    pub source_span: Option<String>,
}

/// Single NSSA function containing parameters, declared effects, and a
/// topologically ordered SSA instruction sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NssaFunction {
    pub symbol: String,
    pub params: Vec<NssaParam>,
    pub return_ty: NssaType,
    pub declared_effects: Vec<NssaEffect>,
    pub instrs: Vec<NssaInstr>,
    pub debug_notes: Vec<String>,
}

/// Non-semantic host/source debug metadata stripped during NSSA canonicalization.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NssaDebugMetadata {
    pub source_file: Option<String>,
    pub host_os: Option<String>,
    pub host_arch: Option<String>,
    pub build_dir: Option<String>,
    pub comments: Vec<String>,
}

/// Uncanonicalized NSSA IR module input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NssaModule {
    pub module_name: String,
    pub functions: Vec<NssaFunction>,
    pub debug_metadata: NssaDebugMetadata,
}

/// Canonical α-renamed instruction with all debug spans and comments stripped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalNssaInstr {
    pub result: Option<String>,
    pub result_ty: NssaType,
    pub kind: NssaInstrKind,
    pub effect: NssaEffect,
}

/// Canonical α-renamed function with sorted unique effects and normalized `%0`, `%1`, ... values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalNssaFunction {
    pub symbol: String,
    pub params: Vec<NssaParam>,
    pub return_ty: NssaType,
    pub declared_effects: Vec<NssaEffect>,
    pub instrs: Vec<CanonicalNssaInstr>,
}

/// Canonicalized, α-equivalent, host-independent NSSA IR module and its 32-byte BLAKE3 digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalNssaModule {
    schema: String,
    module_name: String,
    functions: Vec<CanonicalNssaFunction>,
    canonical_ir_text: String,
    digest: [u8; DIGEST_BYTES_LEN],
    digest_hex: String,
}

impl CanonicalNssaModule {
    /// Returns the schema identifier (`mantle.nssa-ir.v1`).
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Returns the canonical module name.
    pub fn module_name(&self) -> &str {
        &self.module_name
    }

    /// Returns the canonically sorted, α-renamed functions.
    pub fn functions(&self) -> &[CanonicalNssaFunction] {
        &self.functions
    }

    /// Returns the canonical stripped textual rendering of the α-renamed IR.
    pub fn canonical_ir_text(&self) -> &str {
        &self.canonical_ir_text
    }

    /// Returns the 32-byte canonical semantic BLAKE3 digest.
    pub const fn digest(&self) -> [u8; DIGEST_BYTES_LEN] {
        self.digest
    }

    /// Returns the 64-character lowercase hex rendering of [`Self::digest`].
    pub fn digest_hex(&self) -> &str {
        &self.digest_hex
    }
}

/// Canonicalizes an [`NssaModule`] by:
/// - validating SSA topological definition-before-use and single-assignment,
/// - enforcing declared function effects,
/// - sorting functions by symbol name and effects canonically,
/// - α-renaming all local SSA identifiers to `%0`, `%1`, `%2`, ... in definition order,
/// - stripping all debug comments, source spans, file paths, and host OS labels,
/// - computing a domain-separated 32-byte BLAKE3 canonical digest.
pub fn canonicalize_nssa_module(module: &NssaModule) -> Result<CanonicalNssaModule, SeamError> {
    validate_clean_symbol("module_name", &module.module_name)?;
    if module.functions.is_empty() {
        return Err(SeamError::InvalidIdentifier {
            field: "functions".to_string(),
            detail: "NSSA module must contain at least one function".to_string(),
        });
    }
    if module.functions.len() > MAX_NSSA_FUNCTIONS {
        return Err(SeamError::BoundExceeded {
            field: "functions",
            actual: module.functions.len(),
            max: MAX_NSSA_FUNCTIONS,
        });
    }

    let mut ordered_funcs: Vec<&NssaFunction> = module.functions.iter().collect();
    ordered_funcs.sort_by(|a, b| a.symbol.cmp(&b.symbol));

    let mut seen_symbols: BTreeSet<&str> = BTreeSet::new();
    let mut canonical_functions = Vec::with_capacity(ordered_funcs.len());

    for func in ordered_funcs {
        validate_clean_symbol("function.symbol", &func.symbol)?;
        if !seen_symbols.insert(func.symbol.as_str()) {
            return Err(SeamError::DuplicateFunctionSymbol {
                symbol: func.symbol.clone(),
            });
        }
        canonical_functions.push(canonicalize_nssa_function(func)?);
    }

    let mut hasher = blake3::Hasher::new();
    hasher.update(NSSA_IR_HASH_DOMAIN);
    hash_str(&mut hasher, NSSA_IR_SCHEMA_V1);
    hash_str(&mut hasher, &module.module_name);
    hash_len(&mut hasher, canonical_functions.len());

    let mut text = String::new();
    text.push_str("module ");
    text.push_str(&module.module_name);
    text.push('\n');

    for func in &canonical_functions {
        encode_canonical_function(func, &mut hasher);
        render_canonical_function(func, &mut text);
    }

    let digest = *hasher.finalize().as_bytes();
    let digest_hex = encode_digest_hex(&digest);

    Ok(CanonicalNssaModule {
        schema: NSSA_IR_SCHEMA_V1.to_string(),
        module_name: module.module_name.clone(),
        functions: canonical_functions,
        canonical_ir_text: text,
        digest,
        digest_hex,
    })
}

fn canonicalize_nssa_function(func: &NssaFunction) -> Result<CanonicalNssaFunction, SeamError> {
    if func.params.len() > MAX_NSSA_PARAMS {
        return Err(SeamError::BoundExceeded {
            field: "function.params",
            actual: func.params.len(),
            max: MAX_NSSA_PARAMS,
        });
    }
    if func.instrs.len() > MAX_NSSA_INSTRS_PER_FN {
        return Err(SeamError::BoundExceeded {
            field: "function.instrs",
            actual: func.instrs.len(),
            max: MAX_NSSA_INSTRS_PER_FN,
        });
    }
    if func.instrs.is_empty() {
        return Err(SeamError::MalformedSsaInstruction {
            function: func.symbol.clone(),
            index: 0,
            detail: "function body must contain at least one instruction".to_string(),
        });
    }

    let mut effect_set: BTreeSet<NssaEffect> = func.declared_effects.iter().copied().collect();
    if effect_set.is_empty() {
        effect_set.insert(NssaEffect::Pure);
    }

    let mut rename_map: BTreeMap<&str, String> = BTreeMap::new();
    let mut next_ssa_id: u32 = 0;

    let mut canonical_params = Vec::with_capacity(func.params.len());
    for param in &func.params {
        validate_ssa_ident(&func.symbol, &param.name)?;
        if rename_map.contains_key(param.name.as_str()) {
            return Err(SeamError::DuplicateSsaDefinition {
                function: func.symbol.clone(),
                value: param.name.clone(),
            });
        }
        let renamed = format!("%{next_ssa_id}");
        next_ssa_id = next_ssa_id.checked_add(1).ok_or(SeamError::BoundExceeded {
            field: "ssa_value_id",
            actual: usize::MAX,
            max: MAX_NSSA_INSTRS_PER_FN,
        })?;
        rename_map.insert(param.name.as_str(), renamed.clone());
        canonical_params.push(NssaParam {
            name: renamed,
            ty: param.ty.clone(),
        });
    }

    let mut canonical_instrs = Vec::with_capacity(func.instrs.len());
    for (idx, instr) in func.instrs.iter().enumerate() {
        if instr.effect != NssaEffect::Pure && !effect_set.contains(&instr.effect) {
            return Err(SeamError::UndeclaredEffect {
                function: func.symbol.clone(),
                effect: instr.effect,
            });
        }

        // Resolve operand uses strictly BEFORE binding `instr.result` to enforce topological SSA order.
        let renamed_kind = rename_instr_kind(&func.symbol, &instr.kind, &rename_map)?;

        let renamed_result = match (&renamed_kind, &instr.result) {
            (NssaInstrKind::Return { .. }, Some(binding)) => {
                return Err(SeamError::MalformedSsaInstruction {
                    function: func.symbol.clone(),
                    index: idx,
                    detail: format!("Return instruction must not bind result `{binding}`"),
                });
            }
            (NssaInstrKind::Return { .. }, None) => None,
            (_, None) => {
                return Err(SeamError::MalformedSsaInstruction {
                    function: func.symbol.clone(),
                    index: idx,
                    detail: "non-Return instruction must bind an SSA result identifier".to_string(),
                });
            }
            (_, Some(raw_def)) => {
                validate_ssa_ident(&func.symbol, raw_def)?;
                if rename_map.contains_key(raw_def.as_str()) {
                    return Err(SeamError::DuplicateSsaDefinition {
                        function: func.symbol.clone(),
                        value: raw_def.clone(),
                    });
                }
                let renamed = format!("%{next_ssa_id}");
                next_ssa_id = next_ssa_id.checked_add(1).ok_or(SeamError::BoundExceeded {
                    field: "ssa_value_id",
                    actual: usize::MAX,
                    max: MAX_NSSA_INSTRS_PER_FN,
                })?;
                rename_map.insert(raw_def.as_str(), renamed.clone());
                Some(renamed)
            }
        };

        canonical_instrs.push(CanonicalNssaInstr {
            result: renamed_result,
            result_ty: instr.result_ty.clone(),
            kind: renamed_kind,
            effect: instr.effect,
        });
    }

    Ok(CanonicalNssaFunction {
        symbol: func.symbol.clone(),
        params: canonical_params,
        return_ty: func.return_ty.clone(),
        declared_effects: effect_set.into_iter().collect(),
        instrs: canonical_instrs,
    })
}

fn rename_instr_kind(
    function: &str,
    kind: &NssaInstrKind,
    rename_map: &BTreeMap<&str, String>,
) -> Result<NssaInstrKind, SeamError> {
    let lookup = |raw: &str| -> Result<String, SeamError> {
        rename_map.get(raw).cloned().ok_or_else(|| SeamError::UndefinedSsaValue {
            function: function.to_string(),
            value: raw.to_string(),
        })
    };

    match kind {
        NssaInstrKind::Const { value } => Ok(NssaInstrKind::Const { value: value.clone() }),
        NssaInstrKind::Unary { op, operand } => Ok(NssaInstrKind::Unary {
            op: *op,
            operand: lookup(operand)?,
        }),
        NssaInstrKind::Binary { op, lhs, rhs } => Ok(NssaInstrKind::Binary {
            op: *op,
            lhs: lookup(lhs)?,
            rhs: lookup(rhs)?,
        }),
        NssaInstrKind::Call { callee, args } => {
            validate_clean_symbol("call.callee", callee)?;
            let mut renamed_args = Vec::with_capacity(args.len());
            for arg in args {
                renamed_args.push(lookup(arg)?);
            }
            Ok(NssaInstrKind::Call {
                callee: callee.clone(),
                args: renamed_args,
            })
        }
        NssaInstrKind::Select {
            cond,
            then_val,
            else_val,
        } => Ok(NssaInstrKind::Select {
            cond: lookup(cond)?,
            then_val: lookup(then_val)?,
            else_val: lookup(else_val)?,
        }),
        NssaInstrKind::TupleMake { elems } => {
            let mut renamed_elems = Vec::with_capacity(elems.len());
            for elem in elems {
                renamed_elems.push(lookup(elem)?);
            }
            Ok(NssaInstrKind::TupleMake { elems: renamed_elems })
        }
        NssaInstrKind::TupleGet { tuple, index } => Ok(NssaInstrKind::TupleGet {
            tuple: lookup(tuple)?,
            index: *index,
        }),
        NssaInstrKind::Return { value } => {
            let renamed_value = match value {
                Some(raw) => Some(lookup(raw)?),
                None => None,
            };
            Ok(NssaInstrKind::Return { value: renamed_value })
        }
    }
}

fn encode_canonical_function(func: &CanonicalNssaFunction, hasher: &mut blake3::Hasher) {
    hash_str(hasher, &func.symbol);
    hash_len(hasher, func.params.len());
    for param in &func.params {
        hash_str(hasher, &param.name);
        param.ty.encode_canonical(hasher);
    }
    func.return_ty.encode_canonical(hasher);
    hash_len(hasher, func.declared_effects.len());
    for eff in &func.declared_effects {
        hasher.update(&[eff.tag()]);
    }
    hash_len(hasher, func.instrs.len());
    for instr in &func.instrs {
        match &instr.result {
            Some(res) => {
                hasher.update(&[0x01]);
                hash_str(hasher, res);
            }
            None => {
                hasher.update(&[0x00]);
            }
        }
        instr.result_ty.encode_canonical(hasher);
        hasher.update(&[instr.effect.tag()]);
        encode_canonical_instr_kind(&instr.kind, hasher);
    }
}

fn encode_canonical_instr_kind(kind: &NssaInstrKind, hasher: &mut blake3::Hasher) {
    match kind {
        NssaInstrKind::Const { value } => {
            hasher.update(&[0x40]);
            value.encode_canonical(hasher);
        }
        NssaInstrKind::Unary { op, operand } => {
            hasher.update(&[0x41, op.tag()]);
            hash_str(hasher, operand);
        }
        NssaInstrKind::Binary { op, lhs, rhs } => {
            hasher.update(&[0x42, op.tag()]);
            hash_str(hasher, lhs);
            hash_str(hasher, rhs);
        }
        NssaInstrKind::Call { callee, args } => {
            hasher.update(&[0x43]);
            hash_str(hasher, callee);
            hash_len(hasher, args.len());
            for arg in args {
                hash_str(hasher, arg);
            }
        }
        NssaInstrKind::Select {
            cond,
            then_val,
            else_val,
        } => {
            hasher.update(&[0x44]);
            hash_str(hasher, cond);
            hash_str(hasher, then_val);
            hash_str(hasher, else_val);
        }
        NssaInstrKind::TupleMake { elems } => {
            hasher.update(&[0x45]);
            hash_len(hasher, elems.len());
            for elem in elems {
                hash_str(hasher, elem);
            }
        }
        NssaInstrKind::TupleGet { tuple, index } => {
            hasher.update(&[0x46]);
            hash_str(hasher, tuple);
            hasher.update(&index.to_le_bytes());
        }
        NssaInstrKind::Return { value } => {
            hasher.update(&[0x47]);
            match value {
                Some(v) => {
                    hasher.update(&[0x01]);
                    hash_str(hasher, v);
                }
                None => {
                    hasher.update(&[0x00]);
                }
            }
        }
    }
}

fn render_canonical_function(func: &CanonicalNssaFunction, out: &mut String) {
    let params: Vec<String> = func.params.iter().map(|p| format!("{}: {}", p.name, p.ty.render_canonical())).collect();
    let effects: Vec<&str> = func.declared_effects.iter().map(|e| e.as_str()).collect();
    out.push_str(&format!(
        "fn {}({}) -> {} [{}] {{\n",
        func.symbol,
        params.join(", "),
        func.return_ty.render_canonical(),
        effects.join(", ")
    ));
    for instr in &func.instrs {
        out.push_str("  ");
        if let Some(res) = &instr.result {
            out.push_str(&format!("{res}: {} = ", instr.result_ty.render_canonical()));
        }
        match &instr.kind {
            NssaInstrKind::Const { value } => {
                out.push_str(&format!("const {}", value.render_canonical()));
            }
            NssaInstrKind::Unary { op, operand } => {
                out.push_str(&format!("{} {operand}", op.as_str()));
            }
            NssaInstrKind::Binary { op, lhs, rhs } => {
                out.push_str(&format!("{} {lhs}, {rhs}", op.as_str()));
            }
            NssaInstrKind::Call { callee, args } => {
                out.push_str(&format!("call {callee}({})", args.join(", ")));
            }
            NssaInstrKind::Select {
                cond,
                then_val,
                else_val,
            } => {
                out.push_str(&format!("select {cond}, {then_val}, {else_val}"));
            }
            NssaInstrKind::TupleMake { elems } => {
                out.push_str(&format!("tuple_make({})", elems.join(", ")));
            }
            NssaInstrKind::TupleGet { tuple, index } => {
                out.push_str(&format!("tuple_get {tuple}, {index}"));
            }
            NssaInstrKind::Return { value } => match value {
                Some(v) => out.push_str(&format!("ret {v}")),
                None => out.push_str("ret"),
            },
        }
        out.push_str(&format!(" !{}\n", instr.effect.as_str()));
    }
    out.push_str("}\n");
}

/// Parses a deterministic textual NSSA IR module, ignoring arbitrary whitespace,
/// blank lines, and `// ...` comments, producing an [`NssaModule`] suitable for
/// [`canonicalize_nssa_module`].
pub fn parse_nssa_text(source: &str) -> Result<NssaModule, SeamError> {
    let mut module_name: Option<String> = None;
    let mut functions: Vec<NssaFunction> = Vec::new();
    let mut current_fn: Option<NssaFunction> = None;

    for (zero_idx, raw_line) in source.lines().enumerate() {
        let line_no = zero_idx + 1;
        let stripped = match raw_line.find("//") {
            Some(pos) => &raw_line[..pos],
            None => raw_line,
        };
        let line = stripped.trim();
        if line.is_empty() {
            continue;
        }

        if let Some(rest) = line.strip_prefix("module ") {
            if module_name.is_some() {
                return Err(SeamError::ParseError {
                    line: line_no,
                    detail: "duplicate `module` declaration".to_string(),
                });
            }
            let name = rest.trim();
            validate_clean_symbol("module_name", name)?;
            module_name = Some(name.to_string());
            continue;
        }

        if line == "}" {
            let func = current_fn.take().ok_or_else(|| SeamError::ParseError {
                line: line_no,
                detail: "unexpected `}` outside function body".to_string(),
            })?;
            functions.push(func);
            continue;
        }

        if let Some(rest) = line.strip_prefix("fn ") {
            if current_fn.is_some() {
                return Err(SeamError::ParseError {
                    line: line_no,
                    detail: "nested `fn` declarations are not allowed".to_string(),
                });
            }
            current_fn = Some(parse_fn_header(line_no, rest)?);
            continue;
        }

        let func = current_fn.as_mut().ok_or_else(|| SeamError::ParseError {
            line: line_no,
            detail: "instruction encountered outside function body".to_string(),
        })?;
        func.instrs.push(parse_instr_line(line_no, line)?);
    }

    if current_fn.is_some() {
        return Err(SeamError::ParseError {
            line: source.lines().count(),
            detail: "unclosed function body (missing `}`)".to_string(),
        });
    }

    let module_name = module_name.ok_or_else(|| SeamError::ParseError {
        line: 1,
        detail: "missing `module <name>` header".to_string(),
    })?;

    Ok(NssaModule {
        module_name,
        functions,
        debug_metadata: NssaDebugMetadata::default(),
    })
}

fn parse_fn_header(line_no: usize, rest: &str) -> Result<NssaFunction, SeamError> {
    let body_trimmed = rest.trim();
    let header = body_trimmed
        .strip_suffix('{')
        .ok_or_else(|| SeamError::ParseError {
            line: line_no,
            detail: "function header must end with `{`".to_string(),
        })?
        .trim();

    let open_paren = header.find('(').ok_or_else(|| SeamError::ParseError {
        line: line_no,
        detail: "missing `(` in function header".to_string(),
    })?;
    let close_paren = header.find(')').ok_or_else(|| SeamError::ParseError {
        line: line_no,
        detail: "missing `)` in function header".to_string(),
    })?;
    if close_paren < open_paren {
        return Err(SeamError::ParseError {
            line: line_no,
            detail: "malformed parameter list parentheses".to_string(),
        });
    }

    let symbol = header[..open_paren].trim().to_string();
    let params_raw = header[open_paren + 1..close_paren].trim();
    let mut params = Vec::new();
    if !params_raw.is_empty() {
        for part in params_raw.split(',') {
            let (p_name, p_ty) = part.split_once(':').ok_or_else(|| SeamError::ParseError {
                line: line_no,
                detail: format!("parameter `{part}` missing `: <type>`"),
            })?;
            params.push(NssaParam {
                name: p_name.trim().to_string(),
                ty: parse_nssa_type(line_no, p_ty.trim())?,
            });
        }
    }

    let after_params = header[close_paren + 1..].trim();
    let after_arrow = after_params
        .strip_prefix("->")
        .ok_or_else(|| SeamError::ParseError {
            line: line_no,
            detail: "missing `-> <return_type>` in function header".to_string(),
        })?
        .trim();

    let (ret_part, eff_part) = match after_arrow.find('[') {
        Some(bracket_pos) => {
            let ret_str = after_arrow[..bracket_pos].trim();
            let eff_slice =
                after_arrow[bracket_pos + 1..].trim().strip_suffix(']').ok_or_else(|| SeamError::ParseError {
                    line: line_no,
                    detail: "unclosed `[effects]` list in function header".to_string(),
                })?;
            (ret_str, Some(eff_slice))
        }
        None => (after_arrow, None),
    };

    let return_ty = parse_nssa_type(line_no, ret_part)?;
    let mut declared_effects = Vec::new();
    if let Some(eff_str) = eff_part {
        for item in eff_str.split(',') {
            let trimmed = item.trim();
            if !trimmed.is_empty() {
                declared_effects.push(parse_nssa_effect(line_no, trimmed)?);
            }
        }
    } else {
        declared_effects.push(NssaEffect::Pure);
    }

    Ok(NssaFunction {
        symbol,
        params,
        return_ty,
        declared_effects,
        instrs: Vec::new(),
        debug_notes: Vec::new(),
    })
}

fn parse_instr_line(line_no: usize, line: &str) -> Result<NssaInstr, SeamError> {
    let (body_part, effect) = match line.rfind('!') {
        Some(bang_pos) => {
            let eff_str = line[bang_pos + 1..].trim();
            (line[..bang_pos].trim(), parse_nssa_effect(line_no, eff_str)?)
        }
        None => (line, NssaEffect::Pure),
    };

    if let Some(ret_rest) = body_part.strip_prefix("ret")
        && (ret_rest.is_empty() || ret_rest.starts_with(char::is_whitespace))
    {
        let val = ret_rest.trim();
        let value = if val.is_empty() { None } else { Some(val.to_string()) };
        return Ok(NssaInstr {
            result: None,
            result_ty: NssaType::Unit,
            kind: NssaInstrKind::Return { value },
            effect,
            debug_comment: None,
            source_span: None,
        });
    }

    let (lhs_raw, rhs_raw) = body_part.split_once('=').ok_or_else(|| SeamError::ParseError {
        line: line_no,
        detail: "instruction must be either `ret ...` or `%var: type = op ...`".to_string(),
    })?;
    let (res_name, res_ty_str) = lhs_raw.split_once(':').ok_or_else(|| SeamError::ParseError {
        line: line_no,
        detail: "SSA binding must have form `%var: <type>`".to_string(),
    })?;
    let result = Some(res_name.trim().to_string());
    let result_ty = parse_nssa_type(line_no, res_ty_str.trim())?;
    let rhs = rhs_raw.trim();

    let kind = if let Some(const_arg) = rhs.strip_prefix("const ") {
        NssaInstrKind::Const {
            value: parse_nssa_const(line_no, const_arg.trim())?,
        }
    } else if let Some(call_rest) = rhs.strip_prefix("call ") {
        let open = call_rest.find('(').ok_or_else(|| SeamError::ParseError {
            line: line_no,
            detail: "call instruction missing `(`".to_string(),
        })?;
        let close = call_rest.rfind(')').ok_or_else(|| SeamError::ParseError {
            line: line_no,
            detail: "call instruction missing `)`".to_string(),
        })?;
        let callee = call_rest[..open].trim().to_string();
        let args_str = call_rest[open + 1..close].trim();
        let args = if args_str.is_empty() {
            Vec::new()
        } else {
            args_str.split(',').map(|s| s.trim().to_string()).collect()
        };
        NssaInstrKind::Call { callee, args }
    } else if let Some(sel_rest) = rhs.strip_prefix("select ") {
        let parts: Vec<&str> = sel_rest.split(',').map(str::trim).collect();
        if parts.len() != 3 {
            return Err(SeamError::ParseError {
                line: line_no,
                detail: "select requires 3 comma-separated SSA operands".to_string(),
            });
        }
        NssaInstrKind::Select {
            cond: parts[0].to_string(),
            then_val: parts[1].to_string(),
            else_val: parts[2].to_string(),
        }
    } else {
        let mut split = rhs.splitn(2, char::is_whitespace);
        let op_tok = split.next().unwrap_or("");
        let operands_raw = split.next().unwrap_or("").trim();
        if let Some(unary_op) = parse_unary_op(op_tok) {
            NssaInstrKind::Unary {
                op: unary_op,
                operand: operands_raw.to_string(),
            }
        } else if let Some(bin_op) = parse_bin_op(op_tok) {
            let (lhs_op, rhs_op) = operands_raw.split_once(',').ok_or_else(|| SeamError::ParseError {
                line: line_no,
                detail: format!("binary opcode `{op_tok}` requires two comma-separated operands"),
            })?;
            NssaInstrKind::Binary {
                op: bin_op,
                lhs: lhs_op.trim().to_string(),
                rhs: rhs_op.trim().to_string(),
            }
        } else {
            return Err(SeamError::ParseError {
                line: line_no,
                detail: format!("unknown NSSA opcode `{op_tok}`"),
            });
        }
    };

    Ok(NssaInstr {
        result,
        result_ty,
        kind,
        effect,
        debug_comment: None,
        source_span: None,
    })
}

fn parse_nssa_type(line_no: usize, token: &str) -> Result<NssaType, SeamError> {
    match token {
        "unit" => Ok(NssaType::Unit),
        "bool" => Ok(NssaType::Bool),
        "i32" => Ok(NssaType::I32),
        "i64" => Ok(NssaType::I64),
        "u32" => Ok(NssaType::U32),
        "u64" => Ok(NssaType::U64),
        "bytes" => Ok(NssaType::Bytes),
        other => Err(SeamError::ParseError {
            line: line_no,
            detail: format!("unsupported NSSA type `{other}`"),
        }),
    }
}

fn parse_nssa_effect(line_no: usize, token: &str) -> Result<NssaEffect, SeamError> {
    match token {
        "pure" => Ok(NssaEffect::Pure),
        "fs_read_only" => Ok(NssaEffect::FsReadOnly),
        "clock_virtual" => Ok(NssaEffect::ClockVirtual),
        "rng_deterministic" => Ok(NssaEffect::RngDeterministic),
        "memory_alloc" => Ok(NssaEffect::MemoryAlloc),
        "deterministic_trap" => Ok(NssaEffect::DeterministicTrap),
        other => Err(SeamError::ParseError {
            line: line_no,
            detail: format!("unknown NSSA effect `{other}`"),
        }),
    }
}

fn parse_nssa_const(line_no: usize, token: &str) -> Result<NssaConst, SeamError> {
    if token == "unit" {
        return Ok(NssaConst::Unit);
    }
    if token == "true" {
        return Ok(NssaConst::Bool(true));
    }
    if token == "false" {
        return Ok(NssaConst::Bool(false));
    }
    if let Some(num) = token.strip_suffix("u64") {
        let v = num.parse::<u64>().map_err(|_| SeamError::ParseError {
            line: line_no,
            detail: format!("invalid u64 constant `{token}`"),
        })?;
        return Ok(NssaConst::U64(v));
    }
    if let Some(num) = token.strip_suffix("i64") {
        let v = num.parse::<i64>().map_err(|_| SeamError::ParseError {
            line: line_no,
            detail: format!("invalid i64 constant `{token}`"),
        })?;
        return Ok(NssaConst::I64(v));
    }
    if let Some(num) = token.strip_suffix("u32") {
        let v = num.parse::<u32>().map_err(|_| SeamError::ParseError {
            line: line_no,
            detail: format!("invalid u32 constant `{token}`"),
        })?;
        return Ok(NssaConst::U32(v));
    }
    if let Some(num) = token.strip_suffix("i32") {
        let v = num.parse::<i32>().map_err(|_| SeamError::ParseError {
            line: line_no,
            detail: format!("invalid i32 constant `{token}`"),
        })?;
        return Ok(NssaConst::I32(v));
    }
    Err(SeamError::ParseError {
        line: line_no,
        detail: format!("unsupported NSSA constant `{token}`"),
    })
}

fn parse_unary_op(token: &str) -> Option<NssaUnaryOp> {
    match token {
        "neg" => Some(NssaUnaryOp::Neg),
        "bitnot" => Some(NssaUnaryOp::BitNot),
        "boolnot" => Some(NssaUnaryOp::BoolNot),
        _ => None,
    }
}

fn parse_bin_op(token: &str) -> Option<NssaBinOp> {
    match token {
        "add" => Some(NssaBinOp::Add),
        "sub" => Some(NssaBinOp::Sub),
        "mul" => Some(NssaBinOp::Mul),
        "div" => Some(NssaBinOp::Div),
        "rem" => Some(NssaBinOp::Rem),
        "bitand" => Some(NssaBinOp::BitAnd),
        "bitor" => Some(NssaBinOp::BitOr),
        "bitxor" => Some(NssaBinOp::BitXor),
        "shl" => Some(NssaBinOp::Shl),
        "shr" => Some(NssaBinOp::Shr),
        "eq" => Some(NssaBinOp::Eq),
        "ne" => Some(NssaBinOp::Ne),
        "lt" => Some(NssaBinOp::Lt),
        "le" => Some(NssaBinOp::Le),
        "gt" => Some(NssaBinOp::Gt),
        "ge" => Some(NssaBinOp::Ge),
        _ => None,
    }
}

fn validate_clean_symbol(field: &str, value: &str) -> Result<(), SeamError> {
    if value.is_empty() {
        return Err(SeamError::InvalidIdentifier {
            field: field.to_string(),
            detail: "must not be empty".to_string(),
        });
    }
    if !value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')) {
        return Err(SeamError::InvalidIdentifier {
            field: field.to_string(),
            detail: format!("contains disallowed character in `{value}`"),
        });
    }
    Ok(())
}

fn validate_ssa_ident(function: &str, value: &str) -> Result<(), SeamError> {
    let Some(rest) = value.strip_prefix('%') else {
        return Err(SeamError::InvalidIdentifier {
            field: format!("{function}.ssa_ident"),
            detail: format!("SSA identifier `{value}` must start with `%`"),
        });
    };
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(SeamError::InvalidIdentifier {
            field: format!("{function}.ssa_ident"),
            detail: format!("malformed SSA identifier `{value}`"),
        });
    }
    Ok(())
}

// ============================================================================
// Part B: Zero-Path Content-Addressed `npkg` Manifest (`mantle.npkg.v1`)
// ============================================================================

/// Content-addressed `npkg` dependency reference (zero filesystem paths).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NpkgDep {
    pub role: String,
    pub digest_hex: String,
    pub required_abi_digest: String,
}

/// Explicit capability declaration for an `npkg` build unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum NpkgCapability {
    Pure,
    FsReadOnly,
    ClockVirtual,
    RngDeterministic,
    NetDenied,
    NetAllowed,
}

impl NpkgCapability {
    /// Canonical wire label for this `npkg` capability.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pure => "Pure",
            Self::FsReadOnly => "FsReadOnly",
            Self::ClockVirtual => "ClockVirtual",
            Self::RngDeterministic => "RngDeterministic",
            Self::NetDenied => "NetDenied",
            Self::NetAllowed => "NetAllowed",
        }
    }

    const fn tag(self) -> u8 {
        match self {
            Self::Pure => 0x01,
            Self::FsReadOnly => 0x02,
            Self::ClockVirtual => 0x03,
            Self::RngDeterministic => 0x04,
            Self::NetDenied => 0x05,
            Self::NetAllowed => 0x06,
        }
    }
}

/// Unvalidated zero-path `npkg` manifest input (`mantle.npkg.v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NpkgManifest {
    pub schema: String,
    pub package_name: String,
    pub package_version: String,
    pub ir_digest_hex: String,
    pub deps: Vec<NpkgDep>,
    pub capabilities: Vec<NpkgCapability>,
    pub pure_build: bool,
    pub build_args: Vec<String>,
    pub metadata_tags: Vec<(String, String)>,
}

/// Validated, canonicalized, zero-path `npkg` dependency with decoded 32-byte digests.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CanonicalNpkgDep {
    pub role: String,
    pub digest: [u8; DIGEST_BYTES_LEN],
    pub digest_hex: String,
    pub required_abi_digest: [u8; DIGEST_BYTES_LEN],
    pub required_abi_digest_hex: String,
}

/// Validated, canonicalized, zero-path content-addressed `npkg` manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalNpkgManifest {
    schema: String,
    package_name: String,
    package_version: String,
    ir_digest: [u8; DIGEST_BYTES_LEN],
    ir_digest_hex: String,
    deps: Vec<CanonicalNpkgDep>,
    capabilities: Vec<NpkgCapability>,
    pure_build: bool,
    build_args: Vec<String>,
    metadata_tags: Vec<(String, String)>,
    digest: [u8; DIGEST_BYTES_LEN],
    digest_hex: String,
}

impl CanonicalNpkgManifest {
    /// Returns the schema identifier (`mantle.npkg.v1`).
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Returns the validated package name.
    pub fn package_name(&self) -> &str {
        &self.package_name
    }

    /// Returns the validated package version.
    pub fn package_version(&self) -> &str {
        &self.package_version
    }

    /// Returns the 32-byte canonical NSSA IR digest bound to this manifest.
    pub const fn ir_digest(&self) -> [u8; DIGEST_BYTES_LEN] {
        self.ir_digest
    }

    /// Returns the 64-character lowercase hex NSSA IR digest.
    pub fn ir_digest_hex(&self) -> &str {
        &self.ir_digest_hex
    }

    /// Returns the canonically sorted content-addressed dependencies.
    pub fn deps(&self) -> &[CanonicalNpkgDep] {
        &self.deps
    }

    /// Returns the canonically sorted capability set.
    pub fn capabilities(&self) -> &[NpkgCapability] {
        &self.capabilities
    }

    /// Returns whether this manifest is locked to a pure deterministic build.
    pub const fn pure_build(&self) -> bool {
        self.pure_build
    }

    /// Returns true if the capability set contains `cap`.
    pub fn has_capability(&self, cap: NpkgCapability) -> bool {
        self.capabilities.contains(&cap)
    }

    /// Returns the 32-byte canonical BLAKE3 digest of this sealed `npkg` manifest.
    pub const fn digest(&self) -> [u8; DIGEST_BYTES_LEN] {
        self.digest
    }

    /// Returns the 64-character lowercase hex rendering of [`Self::digest`].
    pub fn digest_hex(&self) -> &str {
        &self.digest_hex
    }
}

/// Validates and canonicalizes an [`NpkgManifest`], failing closed on any host OS
/// filesystem path, malformed 32-byte digest, duplicate dependency role, or impure
/// `NetAllowed` capability in a pure build.
pub fn validate_and_seal_npkg(manifest: &NpkgManifest) -> Result<CanonicalNpkgManifest, SeamError> {
    if manifest.schema != NPKG_MANIFEST_SCHEMA_V1 {
        return Err(SeamError::SchemaMismatch {
            expected: NPKG_MANIFEST_SCHEMA_V1,
            actual: manifest.schema.clone(),
        });
    }
    if manifest.deps.len() > MAX_NPKG_DEPS {
        return Err(SeamError::BoundExceeded {
            field: "npkg.deps",
            actual: manifest.deps.len(),
            max: MAX_NPKG_DEPS,
        });
    }
    if manifest.capabilities.len() > MAX_NPKG_CAPABILITIES {
        return Err(SeamError::BoundExceeded {
            field: "npkg.capabilities",
            actual: manifest.capabilities.len(),
            max: MAX_NPKG_CAPABILITIES,
        });
    }

    reject_host_path("package_name", &manifest.package_name)?;
    validate_clean_symbol("package_name", &manifest.package_name)?;
    reject_host_path("package_version", &manifest.package_version)?;
    validate_clean_symbol("package_version", &manifest.package_version)?;
    reject_host_path("ir_digest_hex", &manifest.ir_digest_hex)?;

    let ir_digest = parse_digest_hex_64("ir_digest_hex", &manifest.ir_digest_hex)?;

    let mut canonical_deps = Vec::with_capacity(manifest.deps.len());
    let mut seen_roles: BTreeSet<&str> = BTreeSet::new();
    for dep in &manifest.deps {
        reject_host_path("dep.role", &dep.role)?;
        validate_clean_symbol("dep.role", &dep.role)?;
        if !seen_roles.insert(dep.role.as_str()) {
            return Err(SeamError::DuplicateDependencyRole { role: dep.role.clone() });
        }
        reject_host_path("dep.digest_hex", &dep.digest_hex)?;
        reject_host_path("dep.required_abi_digest", &dep.required_abi_digest)?;
        let digest = parse_digest_hex_64("dep.digest_hex", &dep.digest_hex)?;
        let required_abi_digest = parse_digest_hex_64("dep.required_abi_digest", &dep.required_abi_digest)?;
        canonical_deps.push(CanonicalNpkgDep {
            role: dep.role.clone(),
            digest,
            digest_hex: dep.digest_hex.clone(),
            required_abi_digest,
            required_abi_digest_hex: dep.required_abi_digest.clone(),
        });
    }
    canonical_deps.sort();

    for (idx, arg) in manifest.build_args.iter().enumerate() {
        reject_host_path(&format!("build_args[{idx}]"), arg)?;
    }

    let mut sorted_tags = Vec::with_capacity(manifest.metadata_tags.len());
    for (idx, (k, v)) in manifest.metadata_tags.iter().enumerate() {
        reject_host_path(&format!("metadata_tags[{idx}].key"), k)?;
        reject_host_path(&format!("metadata_tags[{idx}].value"), v)?;
        sorted_tags.push((k.clone(), v.clone()));
    }
    sorted_tags.sort();

    let cap_set: BTreeSet<NpkgCapability> = manifest.capabilities.iter().copied().collect();
    if cap_set.is_empty() {
        return Err(SeamError::InvalidIdentifier {
            field: "capabilities".to_string(),
            detail: "npkg manifest must declare at least one capability".to_string(),
        });
    }
    if cap_set.contains(&NpkgCapability::NetAllowed)
        && (manifest.pure_build
            || cap_set.contains(&NpkgCapability::Pure)
            || cap_set.contains(&NpkgCapability::NetDenied))
    {
        return Err(SeamError::ImpureCapabilityRejected {
            capability: NpkgCapability::NetAllowed.as_str(),
        });
    }
    if manifest.pure_build && !cap_set.contains(&NpkgCapability::NetDenied) {
        return Err(SeamError::MissingNetDeniedCapability);
    }

    let canonical_caps: Vec<NpkgCapability> = cap_set.into_iter().collect();

    let mut hasher = blake3::Hasher::new();
    hasher.update(NPKG_MANIFEST_HASH_DOMAIN);
    hash_str(&mut hasher, NPKG_MANIFEST_SCHEMA_V1);
    hash_str(&mut hasher, &manifest.package_name);
    hash_str(&mut hasher, &manifest.package_version);
    hasher.update(&ir_digest);
    hasher.update(&[u8::from(manifest.pure_build)]);
    hash_len(&mut hasher, canonical_deps.len());
    for dep in &canonical_deps {
        hash_str(&mut hasher, &dep.role);
        hasher.update(&dep.digest);
        hasher.update(&dep.required_abi_digest);
    }
    hash_len(&mut hasher, canonical_caps.len());
    for cap in &canonical_caps {
        hasher.update(&[cap.tag()]);
    }
    hash_len(&mut hasher, manifest.build_args.len());
    for arg in &manifest.build_args {
        hash_str(&mut hasher, arg);
    }
    hash_len(&mut hasher, sorted_tags.len());
    for (k, v) in &sorted_tags {
        hash_str(&mut hasher, k);
        hash_str(&mut hasher, v);
    }

    let digest = *hasher.finalize().as_bytes();
    let digest_hex = encode_digest_hex(&digest);

    Ok(CanonicalNpkgManifest {
        schema: NPKG_MANIFEST_SCHEMA_V1.to_string(),
        package_name: manifest.package_name.clone(),
        package_version: manifest.package_version.clone(),
        ir_digest,
        ir_digest_hex: manifest.ir_digest_hex.clone(),
        deps: canonical_deps,
        capabilities: canonical_caps,
        pure_build: manifest.pure_build,
        build_args: manifest.build_args.clone(),
        metadata_tags: sorted_tags,
        digest,
        digest_hex,
    })
}

/// Scans any string field for leaked host OS filesystem paths (POSIX absolute
/// store/system/user roots, Windows drive-letter paths, and UNC prefixes).
pub fn contains_forbidden_host_path(value: &str) -> bool {
    let bytes = value.as_bytes();

    // Detect Windows drive roots (`C:\`, `c:\`, `D:/`, etc.) or UNC prefixes (`\\`).
    for idx in 0..bytes.len() {
        if idx + 2 < bytes.len()
            && bytes[idx].is_ascii_alphabetic()
            && bytes[idx + 1] == b':'
            && (bytes[idx + 2] == b'\\' || bytes[idx + 2] == b'/')
        {
            return true;
        }
        if idx + 1 < bytes.len() && bytes[idx] == b'\\' && bytes[idx + 1] == b'\\' {
            return true;
        }
    }

    // Detect POSIX absolute roots at start of string or embedded after any `/`.
    if value.starts_with('/') {
        return true;
    }

    for (idx, ch) in value.char_indices() {
        if ch != '/' {
            continue;
        }
        let after = &value[idx + 1..];
        let first_seg = after.split('/').next().unwrap_or("");
        if first_seg.eq_ignore_ascii_case("users")
            || matches!(first_seg, "usr" | "opt" | "home" | "var" | "etc" | "tmp" | "private" | "System" | "Library")
        {
            return true;
        }
        if first_seg == "nix" {
            let mut segs = after.split('/');
            let _ = segs.next();
            if segs.next() == Some("store") {
                return true;
            }
        }
    }

    false
}

fn reject_host_path(field: &str, value: &str) -> Result<(), SeamError> {
    if contains_forbidden_host_path(value) {
        return Err(SeamError::HostPathForbidden {
            field: field.to_string(),
            offender: value.to_string(),
        });
    }
    Ok(())
}

// ============================================================================
// Part C: Cross-OS Deterministic Build Unikernel Plan + Linear Sealed Witness
// ============================================================================

/// Host hypervisor / isolation backend executing the sealed deterministic unikernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum HypervisorBackend {
    LinuxKvm,
    DarwinHypervisorFramework,
    WindowsWhpx,
    PortableWasi,
}

impl HypervisorBackend {
    /// Complete ordered list of all 4 supported cross-OS build unikernel backends.
    pub const ALL: [Self; 4] = [
        Self::LinuxKvm,
        Self::DarwinHypervisorFramework,
        Self::WindowsWhpx,
        Self::PortableWasi,
    ];

    /// Canonical wire name for this host hypervisor backend.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LinuxKvm => "linux-kvm",
            Self::DarwinHypervisorFramework => "darwin-hypervisor-framework",
            Self::WindowsWhpx => "windows-whpx",
            Self::PortableWasi => "portable-wasi",
        }
    }
}

/// Deterministic guest entropy policy for the build unikernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum UnikernelRngPolicy {
    /// Guest has no entropy device or RNG syscall access.
    RngDenied,
    /// Guest receives a deterministic 32-byte seed derived strictly from
    /// canonical inputs (`composefs_fsverity_root`, `npkg`, and `nssa` digests).
    DeterministicInputDerived,
}

impl UnikernelRngPolicy {
    const fn tag(self) -> u8 {
        match self {
            Self::RngDenied => 0x01,
            Self::DeterministicInputDerived => 0x02,
        }
    }
}

/// Virtual tmpfs overlay entry mounted inside the build unikernel.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct VirtualTmpfsEntry {
    pub virtual_path: String,
    pub content_digest_hex: String,
    pub mode: u16,
}

/// Unverified cross-OS deterministic build unikernel execution specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeterministicUnikernelSpec {
    pub schema: String,
    pub host_backend: HypervisorBackend,
    pub composefs_fsverity_root_hex: String,
    pub virtual_epoch_ns: u64,
    pub rng_policy: UnikernelRngPolicy,
    pub network_stack_linked: bool,
    pub virtual_tmpfs_entries: Vec<VirtualTmpfsEntry>,
    pub memory_mib: u32,
    pub vcpu_count: u8,
}

/// Linear, non-forgeable cryptographic witness certifying that a deterministic
/// cross-OS build unikernel plan binds a sealed Composefs `fs-verity` rootfs,
/// α-canonical NSSA IR, zero-path `npkg` manifest, pinned virtual clock (`0`),
/// deterministic RNG policy, unlinked network stack, and sorted virtual tmpfs.
///
/// # Security Invariants
/// - Strictly private fields: cannot be constructed via struct literal outside
///   `crunch_wasm_component_core::unikernel_npkg_seam`.
/// - No `pub fn new`, no `Default`, no `Deserialize`.
/// - Linear resource (no `Clone`, no `Copy`): cannot be duplicated once minted.
///
/// ```compile_fail
/// use crunch_wasm_component_core::unikernel_npkg_seam::HypervisorBackend;
/// use crunch_wasm_component_core::unikernel_npkg_seam::UnikernelRngPolicy;
/// use crunch_wasm_component_core::unikernel_npkg_seam::VerifiedDeterministicUnikernel;
///
/// let _forged = VerifiedDeterministicUnikernel {
///     host_backend: HypervisorBackend::LinuxKvm,
///     composefs_fsverity_root: [0u8; 32],
///     nssa_ir_digest: [0u8; 32],
///     npkg_manifest_digest: [0u8; 32],
///     virtual_epoch_ns: 0,
///     rng_policy: UnikernelRngPolicy::RngDenied,
///     derived_rng_seed: None,
///     network_stack_linked: false,
///     sorted_tmpfs_count: 0,
///     memory_mib: 256,
///     vcpu_count: 1,
///     canonical_execution_digest: [0u8; 32],
/// };
/// ```
///
/// ```compile_fail
/// use crunch_wasm_component_core::unikernel_npkg_seam::VerifiedDeterministicUnikernel;
///
/// let _forged: VerifiedDeterministicUnikernel = Default::default();
/// ```
///
/// ```compile_fail
/// use crunch_wasm_component_core::unikernel_npkg_seam::HypervisorBackend;
/// use crunch_wasm_component_core::unikernel_npkg_seam::VerifiedDeterministicUnikernel;
///
/// let _forged = VerifiedDeterministicUnikernel::new(HypervisorBackend::LinuxKvm, [0u8; 32]);
/// ```
///
/// ```compile_fail
/// use crunch_wasm_component_core::unikernel_npkg_seam::VerifiedDeterministicUnikernel;
///
/// fn duplicate_linear_witness(w: &VerifiedDeterministicUnikernel) -> VerifiedDeterministicUnikernel {
///     w.clone()
/// }
/// ```
///
/// ```compile_fail
/// use crunch_wasm_component_core::unikernel_npkg_seam::VerifiedDeterministicUnikernel;
///
/// fn assert_copy<T: Copy>() {}
/// fn check() {
///     assert_copy::<VerifiedDeterministicUnikernel>();
/// }
/// ```
///
/// ```compile_fail
/// use crunch_wasm_component_core::unikernel_npkg_seam::VerifiedDeterministicUnikernel;
///
/// fn assert_deserialize<'de, T: serde::Deserialize<'de>>() {}
/// fn check() {
///     assert_deserialize::<VerifiedDeterministicUnikernel>();
/// }
/// ```
#[derive(Debug, PartialEq, Eq)]
pub struct VerifiedDeterministicUnikernel {
    host_backend: HypervisorBackend,
    composefs_fsverity_root: [u8; DIGEST_BYTES_LEN],
    nssa_ir_digest: [u8; DIGEST_BYTES_LEN],
    npkg_manifest_digest: [u8; DIGEST_BYTES_LEN],
    virtual_epoch_ns: u64,
    rng_policy: UnikernelRngPolicy,
    derived_rng_seed: Option<[u8; DIGEST_BYTES_LEN]>,
    network_stack_linked: bool,
    sorted_tmpfs_count: u32,
    memory_mib: u32,
    vcpu_count: u8,
    canonical_execution_digest: [u8; DIGEST_BYTES_LEN],
}

impl VerifiedDeterministicUnikernel {
    /// Host hypervisor backend selected for executing this verified plan.
    pub const fn host_backend(&self) -> HypervisorBackend {
        self.host_backend
    }

    /// Sealed Composefs `fs-verity` rootfs digest shared identically across all 4 backends.
    pub const fn composefs_fsverity_root(&self) -> [u8; DIGEST_BYTES_LEN] {
        self.composefs_fsverity_root
    }

    /// Lowercase hex rendering of the Composefs `fs-verity` rootfs digest.
    pub fn composefs_fsverity_root_hex(&self) -> String {
        encode_digest_hex(&self.composefs_fsverity_root)
    }

    /// Canonical α-equivalent NSSA IR digest bound to this execution plan.
    pub const fn nssa_ir_digest(&self) -> [u8; DIGEST_BYTES_LEN] {
        self.nssa_ir_digest
    }

    /// Lowercase hex rendering of the canonical NSSA IR digest.
    pub fn nssa_ir_digest_hex(&self) -> String {
        encode_digest_hex(&self.nssa_ir_digest)
    }

    /// Canonical zero-path `npkg` manifest digest bound to this execution plan.
    pub const fn npkg_manifest_digest(&self) -> [u8; DIGEST_BYTES_LEN] {
        self.npkg_manifest_digest
    }

    /// Lowercase hex rendering of the canonical `npkg` manifest digest.
    pub fn npkg_manifest_digest_hex(&self) -> String {
        encode_digest_hex(&self.npkg_manifest_digest)
    }

    /// Pinned virtual guest clock epoch in nanoseconds (guaranteed `0`).
    pub const fn virtual_epoch_ns(&self) -> u64 {
        self.virtual_epoch_ns
    }

    /// Deterministic RNG policy enforced by this unikernel.
    pub const fn rng_policy(&self) -> UnikernelRngPolicy {
        self.rng_policy
    }

    /// Deterministic 32-byte input-derived RNG seed, if `DeterministicInputDerived`.
    pub const fn derived_rng_seed(&self) -> Option<[u8; DIGEST_BYTES_LEN]> {
        self.derived_rng_seed
    }

    /// Whether a network stack is linked into the guest (guaranteed `false`).
    pub const fn network_stack_linked(&self) -> bool {
        self.network_stack_linked
    }

    /// Number of canonically sorted virtual tmpfs entries mounted in the guest.
    pub const fn sorted_tmpfs_count(&self) -> u32 {
        self.sorted_tmpfs_count
    }

    /// Validated guest RAM size in MiB.
    pub const fn memory_mib(&self) -> u32 {
        self.memory_mib
    }

    /// Validated guest vCPU count (guaranteed `1`).
    pub const fn vcpu_count(&self) -> u8 {
        self.vcpu_count
    }

    /// Host-independent 32-byte canonical execution plan digest, bit-for-bit
    /// identical across `LinuxKvm`, `DarwinHypervisorFramework`, `WindowsWhpx`,
    /// and `PortableWasi`.
    pub const fn canonical_execution_digest(&self) -> [u8; DIGEST_BYTES_LEN] {
        self.canonical_execution_digest
    }

    /// Lowercase hex rendering of [`Self::canonical_execution_digest`].
    pub fn canonical_execution_digest_hex(&self) -> String {
        encode_digest_hex(&self.canonical_execution_digest)
    }

    /// Consumes this linear witness and yields its verified canonical execution digest.
    pub const fn into_execution_digest(self) -> [u8; DIGEST_BYTES_LEN] {
        self.canonical_execution_digest
    }
}

/// Verifies every cross-OS determinism invariant and mints a linear
/// [`VerifiedDeterministicUnikernel`] witness.
///
/// The resulting [`VerifiedDeterministicUnikernel::canonical_execution_digest`]
/// depends solely on the sealed Composefs `fs-verity` rootfs digest, canonical
/// α-equivalent NSSA IR digest, zero-path `npkg` manifest digest, virtual epoch
/// (`0`), deterministic RNG policy & seed, unlinked network stack (`false`),
/// guest resource envelope, and canonically sorted virtual tmpfs — never on the
/// host OS or hypervisor backend.
pub fn verify_deterministic_unikernel(
    spec: &DeterministicUnikernelSpec,
    nssa: &CanonicalNssaModule,
    npkg: &CanonicalNpkgManifest,
) -> Result<VerifiedDeterministicUnikernel, SeamError> {
    if spec.schema != DETERMINISTIC_UNIKERNEL_SCHEMA_V1 {
        return Err(SeamError::SchemaMismatch {
            expected: DETERMINISTIC_UNIKERNEL_SCHEMA_V1,
            actual: spec.schema.clone(),
        });
    }
    if npkg.ir_digest() != nssa.digest() {
        return Err(SeamError::IrDigestMismatch {
            manifest_hex: npkg.ir_digest_hex().to_string(),
            canonical_hex: nssa.digest_hex().to_string(),
        });
    }
    if !npkg.pure_build() || !npkg.has_capability(NpkgCapability::NetDenied) {
        return Err(SeamError::MissingNetDeniedCapability);
    }
    if npkg.has_capability(NpkgCapability::NetAllowed) {
        return Err(SeamError::ImpureCapabilityRejected {
            capability: NpkgCapability::NetAllowed.as_str(),
        });
    }
    if spec.virtual_epoch_ns != 0 {
        return Err(SeamError::NonZeroVirtualClock {
            virtual_epoch_ns: spec.virtual_epoch_ns,
        });
    }
    if spec.network_stack_linked {
        return Err(SeamError::NetworkStackForbidden);
    }
    if spec.vcpu_count != DETERMINISTIC_VCPU_COUNT {
        return Err(SeamError::InvalidUnikernelResources {
            detail: format!(
                "vcpu_count must equal {DETERMINISTIC_VCPU_COUNT} for deterministic execution, got {}",
                spec.vcpu_count
            ),
        });
    }
    if spec.memory_mib < MIN_UNIKERNEL_MEMORY_MIB || spec.memory_mib > MAX_UNIKERNEL_MEMORY_MIB {
        return Err(SeamError::InvalidUnikernelResources {
            detail: format!(
                "memory_mib must be within [{MIN_UNIKERNEL_MEMORY_MIB}, {MAX_UNIKERNEL_MEMORY_MIB}], got {}",
                spec.memory_mib
            ),
        });
    }
    if spec.virtual_tmpfs_entries.len() > MAX_TMPFS_ENTRIES {
        return Err(SeamError::BoundExceeded {
            field: "virtual_tmpfs_entries",
            actual: spec.virtual_tmpfs_entries.len(),
            max: MAX_TMPFS_ENTRIES,
        });
    }

    reject_host_path("composefs_fsverity_root_hex", &spec.composefs_fsverity_root_hex)?;
    let composefs_fsverity_root =
        parse_digest_hex_64("composefs_fsverity_root_hex", &spec.composefs_fsverity_root_hex)?;

    let derived_rng_seed = match spec.rng_policy {
        UnikernelRngPolicy::RngDenied => None,
        UnikernelRngPolicy::DeterministicInputDerived => {
            if !npkg.has_capability(NpkgCapability::RngDeterministic) {
                return Err(SeamError::MissingDeterministicRngCapability);
            }
            let mut seed_hasher = blake3::Hasher::new();
            seed_hasher.update(UNIKERNEL_RNG_SEED_DOMAIN);
            seed_hasher.update(&composefs_fsverity_root);
            seed_hasher.update(&npkg.digest());
            seed_hasher.update(&nssa.digest());
            Some(*seed_hasher.finalize().as_bytes())
        }
    };

    let mut canonical_tmpfs: Vec<(&str, [u8; DIGEST_BYTES_LEN], u16)> =
        Vec::with_capacity(spec.virtual_tmpfs_entries.len());
    let mut seen_paths: BTreeSet<&str> = BTreeSet::new();
    for entry in &spec.virtual_tmpfs_entries {
        validate_virtual_tmpfs_path(&entry.virtual_path)?;
        if !seen_paths.insert(entry.virtual_path.as_str()) {
            return Err(SeamError::InvalidTmpfsEntry {
                path: entry.virtual_path.clone(),
                detail: "duplicate virtual tmpfs path".to_string(),
            });
        }
        if !matches!(entry.mode, 0o444 | 0o555 | 0o644 | 0o755) {
            return Err(SeamError::InvalidTmpfsEntry {
                path: entry.virtual_path.clone(),
                detail: format!("non-canonical file mode {:o}", entry.mode),
            });
        }
        let content_digest = parse_digest_hex_64("tmpfs.content_digest_hex", &entry.content_digest_hex)?;
        canonical_tmpfs.push((entry.virtual_path.as_str(), content_digest, entry.mode));
    }
    canonical_tmpfs.sort_by(|a, b| a.0.cmp(b.0));

    let mut plan_hasher = blake3::Hasher::new();
    plan_hasher.update(UNIKERNEL_PLAN_HASH_DOMAIN);
    hash_str(&mut plan_hasher, DETERMINISTIC_UNIKERNEL_SCHEMA_V1);
    plan_hasher.update(&composefs_fsverity_root);
    plan_hasher.update(&nssa.digest());
    plan_hasher.update(&npkg.digest());
    plan_hasher.update(&spec.virtual_epoch_ns.to_le_bytes());
    plan_hasher.update(&[spec.rng_policy.tag()]);
    match &derived_rng_seed {
        Some(seed) => {
            plan_hasher.update(&[0x01]);
            plan_hasher.update(seed);
        }
        None => {
            plan_hasher.update(&[0x00]);
        }
    }
    plan_hasher.update(&[u8::from(spec.network_stack_linked)]);
    plan_hasher.update(&spec.memory_mib.to_le_bytes());
    plan_hasher.update(&[spec.vcpu_count]);
    hash_len(&mut plan_hasher, canonical_tmpfs.len());
    for (vpath, digest, mode) in &canonical_tmpfs {
        hash_str(&mut plan_hasher, vpath);
        plan_hasher.update(digest);
        plan_hasher.update(&mode.to_le_bytes());
    }

    let canonical_execution_digest = *plan_hasher.finalize().as_bytes();
    let sorted_tmpfs_count = u32::try_from(canonical_tmpfs.len()).map_err(|_| SeamError::BoundExceeded {
        field: "virtual_tmpfs_entries",
        actual: canonical_tmpfs.len(),
        max: MAX_TMPFS_ENTRIES,
    })?;

    debug_assert_eq!(spec.virtual_epoch_ns, 0);
    debug_assert!(!spec.network_stack_linked);
    debug_assert_eq!(spec.vcpu_count, DETERMINISTIC_VCPU_COUNT);

    Ok(VerifiedDeterministicUnikernel {
        host_backend: spec.host_backend,
        composefs_fsverity_root,
        nssa_ir_digest: nssa.digest(),
        npkg_manifest_digest: npkg.digest(),
        virtual_epoch_ns: spec.virtual_epoch_ns,
        rng_policy: spec.rng_policy,
        derived_rng_seed,
        network_stack_linked: spec.network_stack_linked,
        sorted_tmpfs_count,
        memory_mib: spec.memory_mib,
        vcpu_count: spec.vcpu_count,
        canonical_execution_digest,
    })
}

fn validate_virtual_tmpfs_path(path: &str) -> Result<(), SeamError> {
    if path.is_empty() {
        return Err(SeamError::InvalidTmpfsEntry {
            path: path.to_string(),
            detail: "virtual tmpfs path must not be empty".to_string(),
        });
    }
    if contains_forbidden_host_path(path) || path.contains('\\') || path.starts_with('/') || path.ends_with('/') {
        return Err(SeamError::HostPathForbidden {
            field: "virtual_tmpfs_entries.virtual_path".to_string(),
            offender: path.to_string(),
        });
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(SeamError::InvalidTmpfsEntry {
                path: path.to_string(),
                detail: format!("non-canonical path segment `{segment}`"),
            });
        }
        if !segment.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')) {
            return Err(SeamError::InvalidTmpfsEntry {
                path: path.to_string(),
                detail: format!("disallowed character in segment `{segment}`"),
            });
        }
    }
    Ok(())
}

fn hash_len(hasher: &mut blake3::Hasher, len: usize) {
    let len_u64 = u64::try_from(len).unwrap_or(u64::MAX);
    hasher.update(&len_u64.to_le_bytes());
}

fn hash_str(hasher: &mut blake3::Hasher, value: &str) {
    hash_len(hasher, value.len());
    hasher.update(value.as_bytes());
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    fn sample_nssa_module() -> NssaModule {
        NssaModule {
            module_name: "mantle.build.unit".to_string(),
            functions: vec![NssaFunction {
                symbol: "eval_step".to_string(),
                params: vec![
                    NssaParam {
                        name: "%lhs".to_string(),
                        ty: NssaType::U64,
                    },
                    NssaParam {
                        name: "%rhs".to_string(),
                        ty: NssaType::U64,
                    },
                ],
                return_ty: NssaType::U64,
                declared_effects: vec![NssaEffect::Pure],
                instrs: vec![
                    NssaInstr {
                        result: Some("%sum".to_string()),
                        result_ty: NssaType::U64,
                        kind: NssaInstrKind::Binary {
                            op: NssaBinOp::Add,
                            lhs: "%lhs".to_string(),
                            rhs: "%rhs".to_string(),
                        },
                        effect: NssaEffect::Pure,
                        debug_comment: Some("compute sum".to_string()),
                        source_span: Some("unit.nssa:10:5".to_string()),
                    },
                    NssaInstr {
                        result: None,
                        result_ty: NssaType::Unit,
                        kind: NssaInstrKind::Return {
                            value: Some("%sum".to_string()),
                        },
                        effect: NssaEffect::Pure,
                        debug_comment: None,
                        source_span: None,
                    },
                ],
                debug_notes: vec!["compiled on host A".to_string()],
            }],
            debug_metadata: NssaDebugMetadata {
                source_file: Some("src/unit.nssa".to_string()),
                host_os: Some("linux".to_string()),
                host_arch: Some("x86_64".to_string()),
                build_dir: Some("work/a".to_string()),
                comments: vec!["debug metadata".to_string()],
            },
        }
    }

    #[test]
    fn alpha_renaming_and_metadata_stripping_preserve_digest() {
        let m1 = sample_nssa_module();
        let mut m2 = sample_nssa_module();
        m2.functions[0].params[0].name = "%alpha_x".to_string();
        m2.functions[0].params[1].name = "%alpha_y".to_string();
        m2.functions[0].instrs[0].result = Some("%my_renamed_acc".to_string());
        m2.functions[0].instrs[0].kind = NssaInstrKind::Binary {
            op: NssaBinOp::Add,
            lhs: "%alpha_x".to_string(),
            rhs: "%alpha_y".to_string(),
        };
        m2.functions[0].instrs[0].debug_comment = Some("different comment".to_string());
        m2.functions[0].instrs[1].kind = NssaInstrKind::Return {
            value: Some("%my_renamed_acc".to_string()),
        };
        m2.debug_metadata.host_os = Some("darwin".to_string());
        m2.debug_metadata.host_arch = Some("aarch64".to_string());

        let c1 = canonicalize_nssa_module(&m1).expect("canonicalize m1");
        let c2 = canonicalize_nssa_module(&m2).expect("canonicalize m2");
        assert_eq!(c1.digest(), c2.digest());
        assert_eq!(c1.canonical_ir_text(), c2.canonical_ir_text());
    }

    #[test]
    fn text_parser_ignores_whitespace_and_comments() {
        let ir_a = r#"
// Header comment
module mantle.build.unit
fn eval_step(%lhs: u64, %rhs: u64) -> u64 [pure] {
  %sum: u64 = add %lhs, %rhs !pure // inline comment
  ret %sum !pure
}
"#;
        let ir_b = "module mantle.build.unit\n\n\nfn eval_step(  %a : u64 , %b : u64 ) -> u64 [ pure ] {\n\t\t%acc : u64 = add %a , %b !pure\n\n\tret %acc !pure\n}\n";

        let c_struct = canonicalize_nssa_module(&sample_nssa_module()).expect("struct");
        let c_a = canonicalize_nssa_module(&parse_nssa_text(ir_a).expect("parse a")).expect("canon a");
        let c_b = canonicalize_nssa_module(&parse_nssa_text(ir_b).expect("parse b")).expect("canon b");
        assert_eq!(c_struct.digest(), c_a.digest());
        assert_eq!(c_a.digest(), c_b.digest());
    }
}
