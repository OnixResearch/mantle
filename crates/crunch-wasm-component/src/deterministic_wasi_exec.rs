#![forbid(unsafe_code)]
//! Pure-Rust, zero-dependency, fuel-metered Deterministic WebAssembly 1.0 +
//! WASI-preview1 Build-Script & Codegen Runtime (`mantle.deterministic-wasi.v1`).
//!
//! Replaces uncontained native `build.rs` scripts and host-tainted codegen
//! processes with a 100% portable (Linux, macOS, Windows), hermetic,
//! deterministic WebAssembly execution engine that has zero host filesystem,
//! zero host environment, zero host wall-clock, and zero network access.
//!
//! Key guarantees:
//! - Real WebAssembly 1.0 binary parser (`\0asm\x01\x00\x00\x00`: Custom, Type, Import, Function,
//!   Table, Memory, Global, Export, Start, Code, and Data sections with strict LEB128 decoding and
//!   bounds checks — zero panics).
//! - Real stack-machine executor supporting `i32`/`i64`/`f32`/`f64` arithmetic, **canonical
//!   IEEE-754 NaN normalization** (`0x7fc0_0000` / `0x7ff8_0000_0000_0000`) on every floating-point
//!   operation to eliminate x86 vs ARM NaN payload bit-drift, locals, globals, bounds-checked
//!   linear memory, structured control flow (`block`, `loop`, `if`/`else`, `br`, `br_if`,
//!   `br_table`, `call`, `return`), and deterministic instruction fuel metering
//!   (`DeterministicWasiError::FuelExhausted` on infinite loops).
//! - Deterministic WASI-preview1 + virtual read-only VFS host surface:
//!   - `wasi_snapshot_preview1::fd_write` (captures stdout, stderr, and fd-3 codegen output into
//!     deterministic buffers)
//!   - `wasi_snapshot_preview1::clock_time_get` (pinned strictly to `VIRTUAL_EPOCH_NS = 0` +
//!     deterministic monotonic step)
//!   - `wasi_snapshot_preview1::random_get` (denied fail-closed in
//!     [`WasiEntropyPolicy::StrictPure`]; deterministic `BLAKE3(domain || module_digest ||
//!     vfs_digest || counter)` in [`WasiEntropyPolicy::SeededDeterministic`])
//!   - `wasi_snapshot_preview1::environ_sizes_get` & `environ_get` (returns only sorted declared
//!     `BTreeMap` environment pairs — zero host env)
//!   - `wasi_snapshot_preview1::proc_exit`
//!   - `mantle::mantle_vfs_read` (virtual read-only `BTreeMap<String, Vec<u8>>` VFS — zero host
//!     filesystem or sockets)
//! - Mints a linear, non-forgeable [`VerifiedWasiExecution`] witness sealing every digest, output
//!   buffer, and host call transcript.
//!
//! # Unforgeability Invariants (`VerifiedWasiExecution`)
//!
//! 1. Direct struct-literal forgery is rejected (all fields are private):
//! ```compile_fail
//! use crunch_wasm_component::deterministic_wasi_exec::{
//!     VerifiedWasiExecution, WasiEntropyPolicy,
//! };
//! let _forged = VerifiedWasiExecution {
//!     schema: "mantle.deterministic-wasi.v1",
//!     entry_export: "_start".to_string(),
//!     module_blake3_hex: "00".repeat(32),
//!     vfs_blake3_hex: "11".repeat(32),
//!     env_blake3_hex: "22".repeat(32),
//!     stdout: Vec::new(),
//!     stderr: Vec::new(),
//!     codegen_output: Vec::new(),
//!     stdout_blake3_hex: "33".repeat(32),
//!     stderr_blake3_hex: "44".repeat(32),
//!     codegen_blake3_hex: "55".repeat(32),
//!     transcript_blake3_hex: "66".repeat(32),
//!     witness_digest_hex: "77".repeat(32),
//!     return_values: Vec::new(),
//!     exit_code: 0,
//!     fuel_consumed: 0,
//!     fuel_limit: 1000,
//!     nan_normalizations: 0,
//!     host_calls: Vec::new(),
//!     entropy_policy: WasiEntropyPolicy::StrictPure,
//!     memory_pages: 1,
//! };
//! ```
//!
//! 2. `Default` construction is rejected:
//! ```compile_fail
//! use crunch_wasm_component::deterministic_wasi_exec::VerifiedWasiExecution;
//! let _forged = VerifiedWasiExecution::default();
//! ```
//!
//! 3. Linear ownership: `Clone` is not implemented:
//! ```compile_fail
//! use crunch_wasm_component::deterministic_wasi_exec::VerifiedWasiExecution;
//! fn require_clone<T: Clone>() {}
//! require_clone::<VerifiedWasiExecution>();
//! ```
//!
//! 4. Linear ownership: `Copy` is not implemented:
//! ```compile_fail
//! use crunch_wasm_component::deterministic_wasi_exec::VerifiedWasiExecution;
//! fn require_copy<T: Copy>() {}
//! require_copy::<VerifiedWasiExecution>();
//! ```
//!
//! 5. Deserialization forgery is rejected (`serde::Deserialize` is not implemented):
//! ```compile_fail
//! use crunch_wasm_component::deterministic_wasi_exec::VerifiedWasiExecution;
//! fn require_deserialize<'de, T: serde::Deserialize<'de>>() {}
//! require_deserialize::<VerifiedWasiExecution>();
//! ```
//!
//! 6. No raw `pub fn new` constructor exists:
//! ```compile_fail
//! use crunch_wasm_component::deterministic_wasi_exec::VerifiedWasiExecution;
//! let _forged = VerifiedWasiExecution::new();
//! ```

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;

use serde::Serialize;

/// Canonical schema identifier for Mantle's deterministic WASI runtime.
pub const DETERMINISTIC_WASI_SCHEMA_V1: &str = "mantle.deterministic-wasi.v1";

/// Canonical quiet positive IEEE-754 `f32` NaN bit pattern (`0x7fc0_0000`).
pub const CANONICAL_F32_NAN_BITS: u32 = 0x7fc0_0000;

/// Canonical quiet positive IEEE-754 `f64` NaN bit pattern (`0x7ff8_0000_0000_0000`).
pub const CANONICAL_F64_NAN_BITS: u64 = 0x7ff8_0000_0000_0000;

/// Pinned deterministic virtual epoch in nanoseconds (`0` = 1970-01-01T00:00:00Z).
pub const VIRTUAL_EPOCH_NS: u64 = 0;

/// WebAssembly linear memory page size in bytes (64 KiB).
pub const WASM_PAGE_BYTES: usize = 65_536;

/// Default instruction fuel ceiling per execution.
pub const DEFAULT_FUEL_LIMIT: u64 = 1_000_000;

/// Hard maximum instruction fuel ceiling per execution.
pub const MAX_FUEL_LIMIT: u64 = 100_000_000;

/// Default maximum linear memory pages (64 pages = 4 MiB).
pub const DEFAULT_MAX_MEMORY_PAGES: u32 = 64;

/// Hard maximum linear memory pages (256 pages = 16 MiB).
pub const MAX_MEMORY_PAGES: u32 = 256;

/// Default maximum WebAssembly module binary size (8 MiB).
pub const MAX_WASM_MODULE_BYTES: usize = 8 * 1024 * 1024;

/// Default maximum call stack depth.
pub const DEFAULT_MAX_CALL_DEPTH: usize = 128;

/// Hard maximum call stack depth.
pub const MAX_CALL_DEPTH: usize = 512;

/// Hard maximum operand value stack depth.
pub const MAX_VALUE_STACK_DEPTH: usize = 65_536;

/// Default maximum captured bytes per output channel (stdout, stderr, codegen).
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

/// Hard maximum locals per WebAssembly function.
const MAX_LOCALS_PER_FUNC: usize = 4_096;

/// Hard maximum structured control-flow nesting depth per function.
const MAX_CONTROL_DEPTH: usize = 256;

/// Hard maximum sections/elements in a single vector to prevent OOM DoS.
const MAX_VECTOR_LEN: usize = 65_536;

/// Fuel charged per newly grown 64 KiB memory page.
const FUEL_PER_MEMORY_GROW_PAGE: u64 = 1_024;

const WASM_MAGIC: [u8; 4] = [0x00, 0x61, 0x73, 0x6d];
const WASM_VERSION_1: [u8; 4] = [0x01, 0x00, 0x00, 0x00];

const MODULE_DIGEST_DOMAIN: &[u8] = b"mantle.deterministic-wasi.module.v1\0";
const VFS_DIGEST_DOMAIN: &[u8] = b"mantle.deterministic-wasi.vfs.v1\0";
const ENV_DIGEST_DOMAIN: &[u8] = b"mantle.deterministic-wasi.env.v1\0";
const RANDOM_XOF_DOMAIN: &[u8] = b"mantle.deterministic-wasi.random.v1\0";
const TRANSCRIPT_DOMAIN: &[u8] = b"mantle.deterministic-wasi.transcript.v1\0";
const WITNESS_DOMAIN: &[u8] = b"mantle.deterministic-wasi.witness.v1\0";

const WASI_ERRNO_SUCCESS: i32 = 0;
const WASI_ERRNO_BADF: i32 = 8;
const WASI_ERRNO_INVAL: i32 = 28;

/// Entropy policy governing `wasi_snapshot_preview1::random_get`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum WasiEntropyPolicy {
    /// Fail-closed: any invocation of `random_get` traps with
    /// [`DeterministicWasiError::EntropyDenied`].
    StrictPure,
    /// Deterministic XOF PRNG keyed strictly by
    /// `BLAKE3(domain || module_digest || vfs_digest || counter)`.
    SeededDeterministic,
}

impl WasiEntropyPolicy {
    fn tag(self) -> &'static str {
        match self {
            Self::StrictPure => "strict_pure",
            Self::SeededDeterministic => "seeded_deterministic",
        }
    }
}

/// WebAssembly 1.0 value type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum WasmValType {
    I32,
    I64,
    F32,
    F64,
}

impl WasmValType {
    fn name(self) -> &'static str {
        match self {
            Self::I32 => "i32",
            Self::I64 => "i64",
            Self::F32 => "f32",
            Self::F64 => "f64",
        }
    }

    fn zero_value(self) -> WasmVal {
        match self {
            Self::I32 => WasmVal::I32(0),
            Self::I64 => WasmVal::I64(0),
            Self::F32 => WasmVal::F32(0),
            Self::F64 => WasmVal::F64(0),
        }
    }
}

/// WebAssembly 1.0 runtime value with exact bitwise representation for floats.
///
/// Storing `F32` and `F64` as raw IEEE-754 bit patterns allows bit-exact
/// equality assertions (including canonical NaN verification across platforms).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum WasmVal {
    I32(i32),
    I64(i64),
    F32(u32),
    F64(u64),
}

impl WasmVal {
    /// Returns the WebAssembly value type of this value.
    pub fn val_type(self) -> WasmValType {
        match self {
            Self::I32(_) => WasmValType::I32,
            Self::I64(_) => WasmValType::I64,
            Self::F32(_) => WasmValType::F32,
            Self::F64(_) => WasmValType::F64,
        }
    }

    /// Creates an `f32` value from raw IEEE-754 bits (without normalizing, so
    /// callers can pass signaling/negative-payload NaN inputs into WASM).
    pub fn from_f32_bits(bits: u32) -> Self {
        Self::F32(bits)
    }

    /// Creates an `f64` value from raw IEEE-754 bits (without normalizing, so
    /// callers can pass signaling/negative-payload NaN inputs into WASM).
    pub fn from_f64_bits(bits: u64) -> Self {
        Self::F64(bits)
    }

    /// Extracts raw `f32` IEEE-754 bits if this is `WasmVal::F32`.
    pub fn as_f32_bits(self) -> Option<u32> {
        match self {
            Self::F32(bits) => Some(bits),
            _ => None,
        }
    }

    /// Extracts raw `f64` IEEE-754 bits if this is `WasmVal::F64`.
    pub fn as_f64_bits(self) -> Option<u64> {
        match self {
            Self::F64(bits) => Some(bits),
            _ => None,
        }
    }

    /// Extracts an `i32` if this is `WasmVal::I32`.
    pub fn as_i32(self) -> Option<i32> {
        match self {
            Self::I32(v) => Some(v),
            _ => None,
        }
    }

    /// Extracts an `i64` if this is `WasmVal::I64`.
    pub fn as_i64(self) -> Option<i64> {
        match self {
            Self::I64(v) => Some(v),
            _ => None,
        }
    }
}

/// Normalizes any `f32` NaN (signaling, quiet, negative, custom payload) to
/// canonical quiet positive NaN (`0x7fc0_0000`).
pub fn canonicalize_f32_bits(value: f32) -> u32 {
    if value.is_nan() {
        CANONICAL_F32_NAN_BITS
    } else {
        value.to_bits()
    }
}

/// Normalizes any `f64` NaN (signaling, quiet, negative, custom payload) to
/// canonical quiet positive NaN (`0x7ff8_0000_0000_0000`).
pub fn canonicalize_f64_bits(value: f64) -> u64 {
    if value.is_nan() {
        CANONICAL_F64_NAN_BITS
    } else {
        value.to_bits()
    }
}

/// Configuration for a hermetic, deterministic WASI execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeterministicWasiConfig {
    fuel_limit: u64,
    max_memory_pages: u32,
    max_call_depth: usize,
    max_output_bytes: usize,
    clock_step_ns: u64,
    entropy_policy: WasiEntropyPolicy,
    env: BTreeMap<String, String>,
    vfs: BTreeMap<String, Vec<u8>>,
}

impl DeterministicWasiConfig {
    /// Creates a default `StrictPure` deterministic WASI configuration (denies
    /// `random_get`, pinned virtual epoch `0`, empty declared env and VFS).
    pub fn strict_pure() -> Self {
        Self {
            fuel_limit: DEFAULT_FUEL_LIMIT,
            max_memory_pages: DEFAULT_MAX_MEMORY_PAGES,
            max_call_depth: DEFAULT_MAX_CALL_DEPTH,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            clock_step_ns: 1,
            entropy_policy: WasiEntropyPolicy::StrictPure,
            env: BTreeMap::new(),
            vfs: BTreeMap::new(),
        }
    }

    /// Creates a `SeededDeterministic` configuration where `random_get` is
    /// seeded strictly from `BLAKE3(module_digest || vfs_digest || counter)`.
    pub fn seeded_deterministic() -> Self {
        let mut cfg = Self::strict_pure();
        cfg.entropy_policy = WasiEntropyPolicy::SeededDeterministic;
        cfg
    }

    /// Sets the instruction fuel ceiling.
    pub fn with_fuel_limit(mut self, fuel_limit: u64) -> Self {
        self.fuel_limit = fuel_limit;
        self
    }

    /// Sets the maximum linear memory pages allowed.
    pub fn with_max_memory_pages(mut self, max_memory_pages: u32) -> Self {
        self.max_memory_pages = max_memory_pages;
        self
    }

    /// Sets the maximum call stack depth.
    pub fn with_max_call_depth(mut self, max_call_depth: usize) -> Self {
        self.max_call_depth = max_call_depth;
        self
    }

    /// Sets the maximum bytes captured per output channel.
    pub fn with_max_output_bytes(mut self, max_output_bytes: usize) -> Self {
        self.max_output_bytes = max_output_bytes;
        self
    }

    /// Sets the deterministic monotonic nanosecond step added after each
    /// `clock_time_get` call (the first call always returns `VIRTUAL_EPOCH_NS = 0`).
    pub fn with_clock_step_ns(mut self, clock_step_ns: u64) -> Self {
        self.clock_step_ns = clock_step_ns;
        self
    }

    /// Sets the entropy policy.
    pub fn with_entropy_policy(mut self, entropy_policy: WasiEntropyPolicy) -> Self {
        self.entropy_policy = entropy_policy;
        self
    }

    /// Inserts a deterministic declared environment variable pair.
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    /// Inserts a read-only virtual file into the in-memory VFS.
    pub fn with_vfs_file(mut self, path: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Self {
        self.vfs.insert(path.into(), bytes.into());
        self
    }

    /// Validates configuration ceilings and invariants fail-closed.
    pub fn validate(&self) -> Result<(), DeterministicWasiError> {
        if self.fuel_limit == 0 || self.fuel_limit > MAX_FUEL_LIMIT {
            return Err(DeterministicWasiError::InvalidConfig {
                detail: "fuel_limit must be in 1..=MAX_FUEL_LIMIT",
            });
        }
        if self.max_memory_pages == 0 || self.max_memory_pages > MAX_MEMORY_PAGES {
            return Err(DeterministicWasiError::InvalidConfig {
                detail: "max_memory_pages must be in 1..=MAX_MEMORY_PAGES",
            });
        }
        if self.max_call_depth == 0 || self.max_call_depth > MAX_CALL_DEPTH {
            return Err(DeterministicWasiError::InvalidConfig {
                detail: "max_call_depth must be in 1..=MAX_CALL_DEPTH",
            });
        }
        if self.max_output_bytes == 0 {
            return Err(DeterministicWasiError::InvalidConfig {
                detail: "max_output_bytes must be > 0",
            });
        }
        for (k, v) in &self.env {
            if k.is_empty() || k.contains('=') || k.contains('\0') || v.contains('\0') {
                return Err(DeterministicWasiError::InvalidConfig {
                    detail: "env keys must be non-empty without '=' or NUL; values without NUL",
                });
            }
        }
        for path in self.vfs.keys() {
            validate_vfs_path(path)?;
        }
        Ok(())
    }
}

/// Fail-closed error returned by WebAssembly parsing, validation, and
/// deterministic WASI execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeterministicWasiError {
    InvalidConfig {
        detail: &'static str,
    },
    ModuleTooLarge {
        size_bytes: usize,
        max_bytes: usize,
    },
    InvalidMagic,
    UnsupportedVersion(u32),
    UnexpectedEof {
        offset: usize,
    },
    InvalidLeb128 {
        offset: usize,
    },
    InvalidUtf8 {
        offset: usize,
    },
    InvalidSectionId {
        id: u8,
        offset: usize,
    },
    InvalidSectionOrder {
        section_id: u8,
    },
    SectionLengthMismatch {
        section_id: u8,
        expected: usize,
        actual: usize,
    },
    VectorTooLong {
        len: usize,
        max: usize,
    },
    InvalidTypeEncoding {
        byte: u8,
        offset: usize,
    },
    UnsupportedImportKind {
        kind: u8,
    },
    UnknownHostImport {
        module: String,
        name: String,
    },
    HostImportSignatureMismatch {
        module: String,
        name: String,
    },
    FunctionCountMismatch {
        declared: usize,
        bodies: usize,
    },
    TooManyLocals {
        count: usize,
        max: usize,
    },
    InvalidExport {
        name: String,
    },
    ExportNotFound {
        name: String,
    },
    InvalidArgumentCount {
        expected: usize,
        actual: usize,
    },
    InvalidArgumentType {
        index: usize,
        expected: WasmValType,
        actual: WasmValType,
    },
    MemoryLimitExceeded {
        requested_pages: u32,
        max_pages: u32,
    },
    MemoryNotDefined,
    MemoryOutOfBounds {
        addr: u64,
        len: usize,
        memory_len: usize,
    },
    DataSegmentOutOfBounds {
        offset: u64,
        len: usize,
        memory_len: usize,
    },
    FuelExhausted {
        limit: u64,
    },
    CallStackOverflow {
        max_depth: usize,
    },
    ValueStackUnderflow,
    ValueStackOverflow {
        max_depth: usize,
    },
    TypeMismatch {
        expected: &'static str,
        actual: &'static str,
    },
    InvalidLocalIndex {
        index: u32,
    },
    InvalidGlobalIndex {
        index: u32,
    },
    ImmutableGlobalWrite {
        index: u32,
    },
    InvalidFunctionIndex {
        index: u32,
    },
    InvalidTypeIndex {
        index: u32,
    },
    InvalidBranchDepth {
        depth: u32,
    },
    UnsupportedOpcode {
        opcode: u8,
        offset: usize,
    },
    MalformedControlFlow {
        detail: &'static str,
    },
    UnreachableTrap,
    IntegerDivideByZero,
    IntegerOverflow,
    InvalidConversionToInteger,
    EntropyDenied,
    OutputLimitExceeded {
        fd: u32,
        max_bytes: usize,
    },
    InvalidVfsPath {
        path: String,
    },
}

impl fmt::Display for DeterministicWasiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { detail } => write!(f, "invalid config: {detail}"),
            Self::ModuleTooLarge { size_bytes, max_bytes } => {
                write!(f, "wasm module {size_bytes} bytes exceeds limit {max_bytes}")
            }
            Self::InvalidMagic => write!(f, "invalid WebAssembly magic header (expected \\0asm)"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported WebAssembly version {v}"),
            Self::UnexpectedEof { offset } => write!(f, "unexpected EOF at byte offset {offset}"),
            Self::InvalidLeb128 { offset } => write!(f, "invalid LEB128 at byte offset {offset}"),
            Self::InvalidUtf8 { offset } => write!(f, "invalid UTF-8 string at byte offset {offset}"),
            Self::InvalidSectionId { id, offset } => {
                write!(f, "invalid section id {id} at byte offset {offset}")
            }
            Self::InvalidSectionOrder { section_id } => {
                write!(f, "out-of-order or duplicate section id {section_id}")
            }
            Self::SectionLengthMismatch {
                section_id,
                expected,
                actual,
            } => write!(f, "section {section_id} length mismatch: expected {expected}, consumed {actual}"),
            Self::VectorTooLong { len, max } => {
                write!(f, "vector length {len} exceeds ceiling {max}")
            }
            Self::InvalidTypeEncoding { byte, offset } => {
                write!(f, "invalid type byte 0x{byte:02x} at offset {offset}")
            }
            Self::UnsupportedImportKind { kind } => {
                write!(f, "unsupported WebAssembly import kind 0x{kind:02x}")
            }
            Self::UnknownHostImport { module, name } => {
                write!(f, "denied unknown host import `{module}::{name}`")
            }
            Self::HostImportSignatureMismatch { module, name } => {
                write!(f, "host import signature mismatch for `{module}::{name}`")
            }
            Self::FunctionCountMismatch { declared, bodies } => {
                write!(f, "function section declares {declared} functions but code section has {bodies}")
            }
            Self::TooManyLocals { count, max } => {
                write!(f, "function declares {count} locals exceeding ceiling {max}")
            }
            Self::InvalidExport { name } => write!(f, "invalid or duplicate export `{name}`"),
            Self::ExportNotFound { name } => write!(f, "exported function `{name}` not found"),
            Self::InvalidArgumentCount { expected, actual } => {
                write!(f, "argument count mismatch: expected {expected}, got {actual}")
            }
            Self::InvalidArgumentType {
                index,
                expected,
                actual,
            } => write!(f, "argument {index} type mismatch: expected {}, got {}", expected.name(), actual.name()),
            Self::MemoryLimitExceeded {
                requested_pages,
                max_pages,
            } => write!(f, "requested {requested_pages} memory pages exceeds ceiling {max_pages}"),
            Self::MemoryNotDefined => write!(f, "module defines no linear memory"),
            Self::MemoryOutOfBounds { addr, len, memory_len } => {
                write!(f, "memory access [0x{addr:x}..+0x{len:x}] out of bounds for {memory_len}-byte memory")
            }
            Self::DataSegmentOutOfBounds {
                offset,
                len,
                memory_len,
            } => write!(f, "data segment [0x{offset:x}..+0x{len:x}] out of bounds for {memory_len}-byte memory"),
            Self::FuelExhausted { limit } => {
                write!(f, "deterministic instruction fuel exhausted at limit {limit}")
            }
            Self::CallStackOverflow { max_depth } => {
                write!(f, "call stack depth exceeded limit {max_depth}")
            }
            Self::ValueStackUnderflow => write!(f, "operand stack underflow"),
            Self::ValueStackOverflow { max_depth } => {
                write!(f, "operand stack exceeded depth {max_depth}")
            }
            Self::TypeMismatch { expected, actual } => {
                write!(f, "stack type mismatch: expected {expected}, got {actual}")
            }
            Self::InvalidLocalIndex { index } => write!(f, "invalid local index {index}"),
            Self::InvalidGlobalIndex { index } => write!(f, "invalid global index {index}"),
            Self::ImmutableGlobalWrite { index } => {
                write!(f, "attempted write to immutable global {index}")
            }
            Self::InvalidFunctionIndex { index } => write!(f, "invalid function index {index}"),
            Self::InvalidTypeIndex { index } => write!(f, "invalid type index {index}"),
            Self::InvalidBranchDepth { depth } => write!(f, "invalid branch depth {depth}"),
            Self::UnsupportedOpcode { opcode, offset } => {
                write!(f, "unsupported WebAssembly opcode 0x{opcode:02x} at offset {offset}")
            }
            Self::MalformedControlFlow { detail } => {
                write!(f, "malformed structured control flow: {detail}")
            }
            Self::UnreachableTrap => write!(f, "wasm trap: unreachable"),
            Self::IntegerDivideByZero => write!(f, "wasm trap: integer divide by zero"),
            Self::IntegerOverflow => write!(f, "wasm trap: integer overflow"),
            Self::InvalidConversionToInteger => {
                write!(f, "wasm trap: invalid conversion to integer")
            }
            Self::EntropyDenied => {
                write!(f, "wasi_snapshot_preview1::random_get denied under StrictPure policy")
            }
            Self::OutputLimitExceeded { fd, max_bytes } => {
                write!(f, "fd {fd} output exceeded ceiling {max_bytes} bytes")
            }
            Self::InvalidVfsPath { path } => write!(f, "invalid virtual VFS path `{path}`"),
        }
    }
}

impl Error for DeterministicWasiError {}

/// One deterministic host-call entry sealed into the execution transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum WasiHostTranscriptEntry {
    FdWrite {
        fd: u32,
        bytes_written: u32,
        data_blake3_hex: String,
    },
    ClockTimeGet {
        clock_id: u32,
        timestamp_ns: u64,
    },
    RandomGet {
        len: u32,
        counter: u64,
        bytes_blake3_hex: String,
    },
    EnvironSizesGet {
        count: u32,
        buf_size: u32,
    },
    EnvironGet {
        count: u32,
        buf_size: u32,
    },
    MantleVfsRead {
        path: String,
        found: bool,
        bytes_read: u32,
    },
    ProcExit {
        exit_code: u32,
    },
}

/// Linear, non-forgeable witness attesting a deterministic WASI execution.
///
/// All fields are private and `Clone`, `Copy`, `Default`, and `Deserialize`
/// are intentionally omitted. The only way to obtain this witness is through
/// [`execute_deterministic_wasi`] or [`execute_deterministic_wasi_start`].
#[derive(Debug)]
pub struct VerifiedWasiExecution {
    schema: &'static str,
    entry_export: String,
    module_blake3_hex: String,
    vfs_blake3_hex: String,
    env_blake3_hex: String,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    codegen_output: Vec<u8>,
    stdout_blake3_hex: String,
    stderr_blake3_hex: String,
    codegen_blake3_hex: String,
    transcript_blake3_hex: String,
    witness_digest_hex: String,
    return_values: Vec<WasmVal>,
    exit_code: u32,
    fuel_consumed: u64,
    fuel_limit: u64,
    nan_normalizations: u64,
    host_calls: Vec<WasiHostTranscriptEntry>,
    entropy_policy: WasiEntropyPolicy,
    memory_pages: u32,
}

impl VerifiedWasiExecution {
    /// Returns the schema identifier (`mantle.deterministic-wasi.v1`).
    pub fn schema(&self) -> &'static str {
        self.schema
    }

    /// Returns the exported entry function name executed.
    pub fn entry_export(&self) -> &str {
        &self.entry_export
    }

    /// Returns the domain-separated 64-hex BLAKE3 digest of the WASM module bytes.
    pub fn module_blake3_hex(&self) -> &str {
        &self.module_blake3_hex
    }

    /// Returns the domain-separated 64-hex BLAKE3 digest of the virtual VFS snapshot.
    pub fn vfs_blake3_hex(&self) -> &str {
        &self.vfs_blake3_hex
    }

    /// Returns the domain-separated 64-hex BLAKE3 digest of the declared env snapshot.
    pub fn env_blake3_hex(&self) -> &str {
        &self.env_blake3_hex
    }

    /// Returns the deterministic captured stdout bytes (`fd == 1`).
    pub fn stdout(&self) -> &[u8] {
        &self.stdout
    }

    /// Returns stdout as UTF-8 if valid.
    pub fn stdout_utf8(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.stdout)
    }

    /// Returns the deterministic captured stderr bytes (`fd == 2`).
    pub fn stderr(&self) -> &[u8] {
        &self.stderr
    }

    /// Returns the deterministic captured codegen channel bytes (`fd == 3`).
    pub fn codegen_output(&self) -> &[u8] {
        &self.codegen_output
    }

    /// Returns codegen output as UTF-8 if valid.
    pub fn codegen_utf8(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.codegen_output)
    }

    /// Returns the 64-hex BLAKE3 digest of captured stdout bytes.
    pub fn stdout_blake3_hex(&self) -> &str {
        &self.stdout_blake3_hex
    }

    /// Returns the 64-hex BLAKE3 digest of captured stderr bytes.
    pub fn stderr_blake3_hex(&self) -> &str {
        &self.stderr_blake3_hex
    }

    /// Returns the 64-hex BLAKE3 digest of captured codegen output bytes.
    pub fn codegen_blake3_hex(&self) -> &str {
        &self.codegen_blake3_hex
    }

    /// Returns the 64-hex BLAKE3 digest of the complete deterministic execution transcript.
    pub fn transcript_blake3_hex(&self) -> &str {
        &self.transcript_blake3_hex
    }

    /// Returns the sealed witness digest binding schema, inputs, outputs, and transcript.
    pub fn witness_digest_hex(&self) -> &str {
        &self.witness_digest_hex
    }

    /// Returns the return values produced by the entry function.
    pub fn return_values(&self) -> &[WasmVal] {
        &self.return_values
    }

    /// Returns the WASI process exit code (`0` for normal return or `proc_exit(0)`).
    pub fn exit_code(&self) -> u32 {
        self.exit_code
    }

    /// Returns the exact deterministic instruction fuel consumed.
    pub fn fuel_consumed(&self) -> u64 {
        self.fuel_consumed
    }

    /// Returns the configured instruction fuel ceiling.
    pub fn fuel_limit(&self) -> u64 {
        self.fuel_limit
    }

    /// Returns the total number of IEEE-754 NaN values normalized to canonical bits.
    pub fn nan_normalizations(&self) -> u64 {
        self.nan_normalizations
    }

    /// Returns the ordered deterministic transcript of every host import invocation.
    pub fn host_calls(&self) -> &[WasiHostTranscriptEntry] {
        &self.host_calls
    }

    /// Returns the entropy policy enforced during execution.
    pub fn entropy_policy(&self) -> WasiEntropyPolicy {
        self.entropy_policy
    }

    /// Returns the final linear memory page count.
    pub fn memory_pages(&self) -> u32 {
        self.memory_pages
    }

    /// Recomputes and verifies internal witness digest consistency.
    pub fn verify_digest_integrity(&self) -> bool {
        let expected = compute_witness_digest(&WitnessDigestInput {
            schema: self.schema,
            entry_export: &self.entry_export,
            module_blake3_hex: &self.module_blake3_hex,
            vfs_blake3_hex: &self.vfs_blake3_hex,
            env_blake3_hex: &self.env_blake3_hex,
            stdout_blake3_hex: &self.stdout_blake3_hex,
            stderr_blake3_hex: &self.stderr_blake3_hex,
            codegen_blake3_hex: &self.codegen_blake3_hex,
            transcript_blake3_hex: &self.transcript_blake3_hex,
        });
        self.witness_digest_hex == expected
    }
}

/// Validates a portable read-only virtual VFS path (relative, slash-separated,
/// no traversal, no backslashes, no NUL).
fn validate_vfs_path(path: &str) -> Result<(), DeterministicWasiError> {
    if path.is_empty()
        || path.len() > 1_024
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains('\\')
        || path.contains('\0')
    {
        return Err(DeterministicWasiError::InvalidVfsPath { path: path.to_string() });
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(DeterministicWasiError::InvalidVfsPath { path: path.to_string() });
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Internal WebAssembly 1.0 AST & Binary Parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct FuncType {
    params: Vec<WasmValType>,
    results: Vec<WasmValType>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostImportKind {
    WasiFdWrite,
    WasiClockTimeGet,
    WasiRandomGet,
    WasiEnvironSizesGet,
    WasiEnvironGet,
    WasiProcExit,
    MantleVfsRead,
}

impl HostImportKind {
    fn resolve(module: &str, name: &str) -> Option<Self> {
        match (module, name) {
            ("wasi_snapshot_preview1", "fd_write") => Some(Self::WasiFdWrite),
            ("wasi_snapshot_preview1", "clock_time_get") => Some(Self::WasiClockTimeGet),
            ("wasi_snapshot_preview1", "random_get") => Some(Self::WasiRandomGet),
            ("wasi_snapshot_preview1", "environ_sizes_get") => Some(Self::WasiEnvironSizesGet),
            ("wasi_snapshot_preview1", "environ_get") => Some(Self::WasiEnvironGet),
            ("wasi_snapshot_preview1", "proc_exit") => Some(Self::WasiProcExit),
            ("mantle", "mantle_vfs_read") | ("env", "mantle_vfs_read") => Some(Self::MantleVfsRead),
            _ => None,
        }
    }

    fn expected_signature(self) -> (&'static [WasmValType], &'static [WasmValType]) {
        use WasmValType::I32;
        use WasmValType::I64;
        match self {
            Self::WasiFdWrite => (&[I32, I32, I32, I32], &[I32]),
            Self::WasiClockTimeGet => (&[I32, I64, I32], &[I32]),
            Self::WasiRandomGet => (&[I32, I32], &[I32]),
            Self::WasiEnvironSizesGet => (&[I32, I32], &[I32]),
            Self::WasiEnvironGet => (&[I32, I32], &[I32]),
            Self::WasiProcExit => (&[I32], &[]),
            Self::MantleVfsRead => (&[I32, I32, I32, I32], &[I32]),
        }
    }
}

#[derive(Debug, Clone)]
struct ImportedFunc {
    type_idx: u32,
    kind: HostImportKind,
}

#[derive(Debug, Clone, Copy)]
struct MemoryDecl {
    min_pages: u32,
    max_pages: Option<u32>,
}

#[derive(Debug, Clone, Copy)]
struct GlobalDecl {
    mutable: bool,
    init: WasmVal,
}

#[derive(Debug, Clone)]
struct DataSegment {
    offset: u32,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
enum BlockType {
    Empty,
    Val(WasmValType),
    TypeIdx(u32),
}

#[derive(Debug, Clone, Copy)]
struct MemArg {
    offset: u32,
}

#[derive(Debug, Clone)]
enum Instr {
    Unreachable,
    Nop,
    Block {
        block_type: BlockType,
        end_pc: usize,
    },
    Loop {
        block_type: BlockType,
        end_pc: usize,
    },
    If {
        block_type: BlockType,
        else_pc: Option<usize>,
        end_pc: usize,
    },
    Else {
        end_pc: usize,
    },
    End,
    Br(u32),
    BrIf(u32),
    BrTable {
        targets: Vec<u32>,
        default: u32,
    },
    Return,
    Call(u32),
    Drop,
    Select,
    LocalGet(u32),
    LocalSet(u32),
    LocalTee(u32),
    GlobalGet(u32),
    GlobalSet(u32),
    I32Load(MemArg),
    I64Load(MemArg),
    F32Load(MemArg),
    F64Load(MemArg),
    I32Load8S(MemArg),
    I32Load8U(MemArg),
    I32Load16S(MemArg),
    I32Load16U(MemArg),
    I64Load8S(MemArg),
    I64Load8U(MemArg),
    I64Load16S(MemArg),
    I64Load16U(MemArg),
    I64Load32S(MemArg),
    I64Load32U(MemArg),
    I32Store(MemArg),
    I64Store(MemArg),
    F32Store(MemArg),
    F64Store(MemArg),
    I32Store8(MemArg),
    I32Store16(MemArg),
    I64Store8(MemArg),
    I64Store16(MemArg),
    I64Store32(MemArg),
    MemorySize,
    MemoryGrow,
    I32Const(i32),
    I64Const(i64),
    F32Const(u32),
    F64Const(u64),
    I32Eqz,
    I32Eq,
    I32Ne,
    I32LtS,
    I32LtU,
    I32GtS,
    I32GtU,
    I32LeS,
    I32LeU,
    I32GeS,
    I32GeU,
    I64Eqz,
    I64Eq,
    I64Ne,
    I64LtS,
    I64LtU,
    I64GtS,
    I64GtU,
    I64LeS,
    I64LeU,
    I64GeS,
    I64GeU,
    F32Eq,
    F32Ne,
    F32Lt,
    F32Gt,
    F32Le,
    F32Ge,
    F64Eq,
    F64Ne,
    F64Lt,
    F64Gt,
    F64Le,
    F64Ge,
    I32Clz,
    I32Ctz,
    I32Popcnt,
    I32Add,
    I32Sub,
    I32Mul,
    I32DivS,
    I32DivU,
    I32RemS,
    I32RemU,
    I32And,
    I32Or,
    I32Xor,
    I32Shl,
    I32ShrS,
    I32ShrU,
    I32Rotl,
    I32Rotr,
    I64Clz,
    I64Ctz,
    I64Popcnt,
    I64Add,
    I64Sub,
    I64Mul,
    I64DivS,
    I64DivU,
    I64RemS,
    I64RemU,
    I64And,
    I64Or,
    I64Xor,
    I64Shl,
    I64ShrS,
    I64ShrU,
    I64Rotl,
    I64Rotr,
    F32Abs,
    F32Neg,
    F32Ceil,
    F32Floor,
    F32Trunc,
    F32Nearest,
    F32Sqrt,
    F32Add,
    F32Sub,
    F32Mul,
    F32Div,
    F32Min,
    F32Max,
    F32Copysign,
    F64Abs,
    F64Neg,
    F64Ceil,
    F64Floor,
    F64Trunc,
    F64Nearest,
    F64Sqrt,
    F64Add,
    F64Sub,
    F64Mul,
    F64Div,
    F64Min,
    F64Max,
    F64Copysign,
    I32WrapI64,
    I32TruncF32S,
    I32TruncF32U,
    I32TruncF64S,
    I32TruncF64U,
    I64ExtendI32S,
    I64ExtendI32U,
    I64TruncF32S,
    I64TruncF32U,
    I64TruncF64S,
    I64TruncF64U,
    F32ConvertI32S,
    F32ConvertI32U,
    F32ConvertI64S,
    F32ConvertI64U,
    F32DemoteF64,
    F64ConvertI32S,
    F64ConvertI32U,
    F64ConvertI64S,
    F64ConvertI64U,
    F64PromoteF32,
    I32ReinterpretF32,
    I64ReinterpretF64,
    F32ReinterpretI32,
    F64ReinterpretI64,
}

#[derive(Debug, Clone)]
struct DefinedFunc {
    type_idx: u32,
    locals: Vec<WasmValType>,
    body: Vec<Instr>,
}

/// Validated, pre-decoded WebAssembly 1.0 module ready for deterministic execution.
#[derive(Debug, Clone)]
pub struct ParsedWasmModule {
    types: Vec<FuncType>,
    imports: Vec<ImportedFunc>,
    functions: Vec<DefinedFunc>,
    memory: Option<MemoryDecl>,
    globals: Vec<GlobalDecl>,
    func_exports: BTreeMap<String, u32>,
    start_func: Option<u32>,
    data_segments: Vec<DataSegment>,
    module_blake3: [u8; 32],
}

impl ParsedWasmModule {
    /// Returns the number of imported host functions.
    pub fn import_count(&self) -> usize {
        self.imports.len()
    }

    /// Returns the number of defined functions.
    pub fn defined_function_count(&self) -> usize {
        self.functions.len()
    }

    /// Returns sorted exported function names.
    pub fn exported_functions(&self) -> Vec<&str> {
        self.func_exports.keys().map(String::as_str).collect()
    }

    /// Returns the domain-separated 64-hex BLAKE3 digest of the raw module bytes.
    pub fn module_blake3_hex(&self) -> String {
        hex_encode(&self.module_blake3)
    }

    fn func_type(&self, type_idx: u32) -> Result<&FuncType, DeterministicWasiError> {
        self.types
            .get(type_idx as usize)
            .ok_or(DeterministicWasiError::InvalidTypeIndex { index: type_idx })
    }

    fn func_signature(&self, func_idx: u32) -> Result<&FuncType, DeterministicWasiError> {
        let idx = func_idx as usize;
        if let Some(imp) = self.imports.get(idx) {
            return self.func_type(imp.type_idx);
        }
        let def_idx = idx
            .checked_sub(self.imports.len())
            .ok_or(DeterministicWasiError::InvalidFunctionIndex { index: func_idx })?;
        let def = self
            .functions
            .get(def_idx)
            .ok_or(DeterministicWasiError::InvalidFunctionIndex { index: func_idx })?;
        self.func_type(def.type_idx)
    }

    fn block_arities(&self, bt: BlockType) -> Result<(usize, usize, Option<WasmValType>), DeterministicWasiError> {
        match bt {
            BlockType::Empty => Ok((0, 0, None)),
            BlockType::Val(ty) => Ok((0, 1, Some(ty))),
            BlockType::TypeIdx(idx) => {
                let ft = self.func_type(idx)?;
                let single_res = if ft.results.len() == 1 {
                    ft.results.first().copied()
                } else {
                    None
                };
                Ok((ft.params.len(), ft.results.len(), single_res))
            }
        }
    }
}

struct BinaryReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> BinaryReader<'a> {
    fn from_bytes(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn read_u8(&mut self) -> Result<u8, DeterministicWasiError> {
        let byte = *self.bytes.get(self.pos).ok_or(DeterministicWasiError::UnexpectedEof { offset: self.pos })?;
        self.pos += 1;
        Ok(byte)
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], DeterministicWasiError> {
        let end = self.pos.checked_add(len).ok_or(DeterministicWasiError::UnexpectedEof { offset: self.pos })?;
        let slice = self.bytes.get(self.pos..end).ok_or(DeterministicWasiError::UnexpectedEof { offset: self.pos })?;
        self.pos = end;
        Ok(slice)
    }

    fn read_u32_leb128(&mut self) -> Result<u32, DeterministicWasiError> {
        let start = self.pos;
        let mut result: u32 = 0;
        let mut shift: u32 = 0;
        for byte_idx in 0..5 {
            let byte = self.read_u8()?;
            let low = u32::from(byte & 0x7f);
            if byte_idx == 4 && ((byte & 0x80) != 0 || (byte & 0x70) != 0) {
                return Err(DeterministicWasiError::InvalidLeb128 { offset: start });
            }
            result |= low << shift;
            if (byte & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err(DeterministicWasiError::InvalidLeb128 { offset: start })
    }

    fn read_i32_leb128(&mut self) -> Result<i32, DeterministicWasiError> {
        let start = self.pos;
        let mut result: i32 = 0;
        let mut shift: u32 = 0;
        for byte_idx in 0..5 {
            let byte = self.read_u8()?;
            let low = i32::from(byte & 0x7f);
            if byte_idx == 4 {
                if (byte & 0x80) != 0 {
                    return Err(DeterministicWasiError::InvalidLeb128 { offset: start });
                }
                let sign_bit = (byte & 0x08) != 0;
                let upper = byte & 0x70;
                if (!sign_bit && upper != 0x00) || (sign_bit && upper != 0x70) {
                    return Err(DeterministicWasiError::InvalidLeb128 { offset: start });
                }
            }
            result |= low.wrapping_shl(shift);
            shift += 7;
            if (byte & 0x80) == 0 {
                if shift < 32 && (byte & 0x40) != 0 {
                    result |= (!0_i32).wrapping_shl(shift);
                }
                return Ok(result);
            }
        }
        Err(DeterministicWasiError::InvalidLeb128 { offset: start })
    }

    fn read_i64_leb128(&mut self) -> Result<i64, DeterministicWasiError> {
        let start = self.pos;
        let mut result: i64 = 0;
        let mut shift: u32 = 0;
        for byte_idx in 0..10 {
            let byte = self.read_u8()?;
            let low = i64::from(byte & 0x7f);
            if byte_idx == 9 {
                if (byte & 0x80) != 0 {
                    return Err(DeterministicWasiError::InvalidLeb128 { offset: start });
                }
                let sign_bit = (byte & 0x01) != 0;
                let upper = byte & 0x7e;
                if (!sign_bit && upper != 0x00) || (sign_bit && upper != 0x7e) {
                    return Err(DeterministicWasiError::InvalidLeb128 { offset: start });
                }
            }
            result |= low.wrapping_shl(shift);
            shift += 7;
            if (byte & 0x80) == 0 {
                if shift < 64 && (byte & 0x40) != 0 {
                    result |= (!0_i64).wrapping_shl(shift);
                }
                return Ok(result);
            }
        }
        Err(DeterministicWasiError::InvalidLeb128 { offset: start })
    }

    fn read_f32_bits_le(&mut self) -> Result<u32, DeterministicWasiError> {
        let raw = self.read_bytes(4)?;
        let arr: [u8; 4] = raw.try_into().map_err(|_| DeterministicWasiError::UnexpectedEof { offset: self.pos })?;
        Ok(u32::from_le_bytes(arr))
    }

    fn read_f64_bits_le(&mut self) -> Result<u64, DeterministicWasiError> {
        let raw = self.read_bytes(8)?;
        let arr: [u8; 8] = raw.try_into().map_err(|_| DeterministicWasiError::UnexpectedEof { offset: self.pos })?;
        Ok(u64::from_le_bytes(arr))
    }

    fn read_vec_len(&mut self) -> Result<usize, DeterministicWasiError> {
        let len = self.read_u32_leb128()? as usize;
        if len > MAX_VECTOR_LEN {
            return Err(DeterministicWasiError::VectorTooLong {
                len,
                max: MAX_VECTOR_LEN,
            });
        }
        Ok(len)
    }

    fn read_name(&mut self) -> Result<String, DeterministicWasiError> {
        let start = self.pos;
        let len = self.read_vec_len()?;
        let raw = self.read_bytes(len)?;
        let s = std::str::from_utf8(raw).map_err(|_| DeterministicWasiError::InvalidUtf8 { offset: start })?;
        Ok(s.to_string())
    }

    fn read_val_type(&mut self) -> Result<WasmValType, DeterministicWasiError> {
        let offset = self.pos;
        let byte = self.read_u8()?;
        match byte {
            0x7f => Ok(WasmValType::I32),
            0x7e => Ok(WasmValType::I64),
            0x7d => Ok(WasmValType::F32),
            0x7c => Ok(WasmValType::F64),
            _ => Err(DeterministicWasiError::InvalidTypeEncoding { byte, offset }),
        }
    }

    fn read_limits(&mut self) -> Result<(u32, Option<u32>), DeterministicWasiError> {
        let offset = self.pos;
        let flags = self.read_u8()?;
        match flags {
            0x00 => {
                let min = self.read_u32_leb128()?;
                Ok((min, None))
            }
            0x01 => {
                let min = self.read_u32_leb128()?;
                let max = self.read_u32_leb128()?;
                if min > max {
                    return Err(DeterministicWasiError::InvalidTypeEncoding { byte: flags, offset });
                }
                Ok((min, Some(max)))
            }
            _ => Err(DeterministicWasiError::InvalidTypeEncoding { byte: flags, offset }),
        }
    }

    fn read_block_type(&mut self) -> Result<BlockType, DeterministicWasiError> {
        let offset = self.pos;
        let byte = *self.bytes.get(self.pos).ok_or(DeterministicWasiError::UnexpectedEof { offset })?;
        match byte {
            0x40 => {
                self.pos += 1;
                Ok(BlockType::Empty)
            }
            0x7f => {
                self.pos += 1;
                Ok(BlockType::Val(WasmValType::I32))
            }
            0x7e => {
                self.pos += 1;
                Ok(BlockType::Val(WasmValType::I64))
            }
            0x7d => {
                self.pos += 1;
                Ok(BlockType::Val(WasmValType::F32))
            }
            0x7c => {
                self.pos += 1;
                Ok(BlockType::Val(WasmValType::F64))
            }
            _ => {
                let idx = self.read_i32_leb128()?;
                let type_idx =
                    u32::try_from(idx).map_err(|_| DeterministicWasiError::InvalidTypeEncoding { byte, offset })?;
                Ok(BlockType::TypeIdx(type_idx))
            }
        }
    }

    fn read_mem_arg(&mut self) -> Result<MemArg, DeterministicWasiError> {
        let _align = self.read_u32_leb128()?;
        let offset = self.read_u32_leb128()?;
        Ok(MemArg { offset })
    }

    fn read_const_expr(&mut self, expected: WasmValType) -> Result<WasmVal, DeterministicWasiError> {
        let offset = self.pos;
        let opcode = self.read_u8()?;
        let val = match (opcode, expected) {
            (0x41, WasmValType::I32) => WasmVal::I32(self.read_i32_leb128()?),
            (0x42, WasmValType::I64) => WasmVal::I64(self.read_i64_leb128()?),
            (0x43, WasmValType::F32) => WasmVal::F32(self.read_f32_bits_le()?),
            (0x44, WasmValType::F64) => WasmVal::F64(self.read_f64_bits_le()?),
            _ => return Err(DeterministicWasiError::UnsupportedOpcode { opcode, offset }),
        };
        let end_op = self.read_u8()?;
        if end_op != 0x0b {
            return Err(DeterministicWasiError::MalformedControlFlow {
                detail: "const expression must terminate with 0x0b end",
            });
        }
        Ok(val)
    }
}

enum DecodeCtrl {
    Function,
    Block { start_pc: usize },
    Loop { start_pc: usize },
    If { start_pc: usize, else_pc: Option<usize> },
}

fn decode_function_body(reader: &mut BinaryReader<'_>, body_end: usize) -> Result<Vec<Instr>, DeterministicWasiError> {
    let mut instrs = Vec::new();
    let mut ctrl_stack = vec![DecodeCtrl::Function];

    while reader.pos < body_end {
        let opcode_offset = reader.pos;
        let opcode = reader.read_u8()?;
        let pc = instrs.len();

        let instr = match opcode {
            0x00 => Instr::Unreachable,
            0x01 => Instr::Nop,
            0x02 => {
                if ctrl_stack.len() >= MAX_CONTROL_DEPTH {
                    return Err(DeterministicWasiError::MalformedControlFlow {
                        detail: "control flow nesting depth exceeded",
                    });
                }
                let block_type = reader.read_block_type()?;
                ctrl_stack.push(DecodeCtrl::Block { start_pc: pc });
                Instr::Block { block_type, end_pc: 0 }
            }
            0x03 => {
                if ctrl_stack.len() >= MAX_CONTROL_DEPTH {
                    return Err(DeterministicWasiError::MalformedControlFlow {
                        detail: "control flow nesting depth exceeded",
                    });
                }
                let block_type = reader.read_block_type()?;
                ctrl_stack.push(DecodeCtrl::Loop { start_pc: pc });
                Instr::Loop { block_type, end_pc: 0 }
            }
            0x04 => {
                if ctrl_stack.len() >= MAX_CONTROL_DEPTH {
                    return Err(DeterministicWasiError::MalformedControlFlow {
                        detail: "control flow nesting depth exceeded",
                    });
                }
                let block_type = reader.read_block_type()?;
                ctrl_stack.push(DecodeCtrl::If {
                    start_pc: pc,
                    else_pc: None,
                });
                Instr::If {
                    block_type,
                    else_pc: None,
                    end_pc: 0,
                }
            }
            0x05 => {
                let top = ctrl_stack.last_mut().ok_or(DeterministicWasiError::MalformedControlFlow {
                    detail: "else without matching if",
                })?;
                match top {
                    DecodeCtrl::If { start_pc, else_pc } if else_pc.is_none() => {
                        *else_pc = Some(pc);
                        let if_pc = *start_pc;
                        if let Some(Instr::If {
                            else_pc: target_else, ..
                        }) = instrs.get_mut(if_pc)
                        {
                            *target_else = Some(pc);
                        }
                    }
                    _ => {
                        return Err(DeterministicWasiError::MalformedControlFlow {
                            detail: "else outside if or duplicate else",
                        });
                    }
                }
                Instr::Else { end_pc: 0 }
            }
            0x0b => {
                let popped = ctrl_stack.pop().ok_or(DeterministicWasiError::MalformedControlFlow {
                    detail: "unexpected end opcode",
                })?;
                match popped {
                    DecodeCtrl::Block { start_pc } => {
                        if let Some(Instr::Block { end_pc, .. }) = instrs.get_mut(start_pc) {
                            *end_pc = pc;
                        }
                    }
                    DecodeCtrl::Loop { start_pc } => {
                        if let Some(Instr::Loop { end_pc, .. }) = instrs.get_mut(start_pc) {
                            *end_pc = pc;
                        }
                    }
                    DecodeCtrl::If { start_pc, else_pc } => {
                        if let Some(Instr::If { end_pc, .. }) = instrs.get_mut(start_pc) {
                            *end_pc = pc;
                        }
                        if let Some(epc) = else_pc
                            && let Some(Instr::Else { end_pc }) = instrs.get_mut(epc)
                        {
                            *end_pc = pc;
                        }
                    }
                    DecodeCtrl::Function => {
                        instrs.push(Instr::End);
                        if reader.pos != body_end {
                            return Err(DeterministicWasiError::MalformedControlFlow {
                                detail: "trailing bytes after function end",
                            });
                        }
                        return Ok(instrs);
                    }
                }
                Instr::End
            }
            0x0c => Instr::Br(reader.read_u32_leb128()?),
            0x0d => Instr::BrIf(reader.read_u32_leb128()?),
            0x0e => {
                let count = reader.read_vec_len()?;
                let mut targets = Vec::with_capacity(count);
                for _ in 0..count {
                    targets.push(reader.read_u32_leb128()?);
                }
                let default = reader.read_u32_leb128()?;
                Instr::BrTable { targets, default }
            }
            0x0f => Instr::Return,
            0x10 => Instr::Call(reader.read_u32_leb128()?),
            0x1a => Instr::Drop,
            0x1b => Instr::Select,
            0x20 => Instr::LocalGet(reader.read_u32_leb128()?),
            0x21 => Instr::LocalSet(reader.read_u32_leb128()?),
            0x22 => Instr::LocalTee(reader.read_u32_leb128()?),
            0x23 => Instr::GlobalGet(reader.read_u32_leb128()?),
            0x24 => Instr::GlobalSet(reader.read_u32_leb128()?),
            0x28 => Instr::I32Load(reader.read_mem_arg()?),
            0x29 => Instr::I64Load(reader.read_mem_arg()?),
            0x2a => Instr::F32Load(reader.read_mem_arg()?),
            0x2b => Instr::F64Load(reader.read_mem_arg()?),
            0x2c => Instr::I32Load8S(reader.read_mem_arg()?),
            0x2d => Instr::I32Load8U(reader.read_mem_arg()?),
            0x2e => Instr::I32Load16S(reader.read_mem_arg()?),
            0x2f => Instr::I32Load16U(reader.read_mem_arg()?),
            0x30 => Instr::I64Load8S(reader.read_mem_arg()?),
            0x31 => Instr::I64Load8U(reader.read_mem_arg()?),
            0x32 => Instr::I64Load16S(reader.read_mem_arg()?),
            0x33 => Instr::I64Load16U(reader.read_mem_arg()?),
            0x34 => Instr::I64Load32S(reader.read_mem_arg()?),
            0x35 => Instr::I64Load32U(reader.read_mem_arg()?),
            0x36 => Instr::I32Store(reader.read_mem_arg()?),
            0x37 => Instr::I64Store(reader.read_mem_arg()?),
            0x38 => Instr::F32Store(reader.read_mem_arg()?),
            0x39 => Instr::F64Store(reader.read_mem_arg()?),
            0x3a => Instr::I32Store8(reader.read_mem_arg()?),
            0x3b => Instr::I32Store16(reader.read_mem_arg()?),
            0x3c => Instr::I64Store8(reader.read_mem_arg()?),
            0x3d => Instr::I64Store16(reader.read_mem_arg()?),
            0x3e => Instr::I64Store32(reader.read_mem_arg()?),
            0x3f => {
                let mem_idx = reader.read_u8()?;
                if mem_idx != 0 {
                    return Err(DeterministicWasiError::UnsupportedOpcode {
                        opcode: 0x3f,
                        offset: opcode_offset,
                    });
                }
                Instr::MemorySize
            }
            0x40 => {
                let mem_idx = reader.read_u8()?;
                if mem_idx != 0 {
                    return Err(DeterministicWasiError::UnsupportedOpcode {
                        opcode: 0x40,
                        offset: opcode_offset,
                    });
                }
                Instr::MemoryGrow
            }
            0x41 => Instr::I32Const(reader.read_i32_leb128()?),
            0x42 => Instr::I64Const(reader.read_i64_leb128()?),
            0x43 => Instr::F32Const(reader.read_f32_bits_le()?),
            0x44 => Instr::F64Const(reader.read_f64_bits_le()?),
            0x45 => Instr::I32Eqz,
            0x46 => Instr::I32Eq,
            0x47 => Instr::I32Ne,
            0x48 => Instr::I32LtS,
            0x49 => Instr::I32LtU,
            0x4a => Instr::I32GtS,
            0x4b => Instr::I32GtU,
            0x4c => Instr::I32LeS,
            0x4d => Instr::I32LeU,
            0x4e => Instr::I32GeS,
            0x4f => Instr::I32GeU,
            0x50 => Instr::I64Eqz,
            0x51 => Instr::I64Eq,
            0x52 => Instr::I64Ne,
            0x53 => Instr::I64LtS,
            0x54 => Instr::I64LtU,
            0x55 => Instr::I64GtS,
            0x56 => Instr::I64GtU,
            0x57 => Instr::I64LeS,
            0x58 => Instr::I64LeU,
            0x59 => Instr::I64GeS,
            0x5a => Instr::I64GeU,
            0x5b => Instr::F32Eq,
            0x5c => Instr::F32Ne,
            0x5d => Instr::F32Lt,
            0x5e => Instr::F32Gt,
            0x5f => Instr::F32Le,
            0x60 => Instr::F32Ge,
            0x61 => Instr::F64Eq,
            0x62 => Instr::F64Ne,
            0x63 => Instr::F64Lt,
            0x64 => Instr::F64Gt,
            0x65 => Instr::F64Le,
            0x66 => Instr::F64Ge,
            0x67 => Instr::I32Clz,
            0x68 => Instr::I32Ctz,
            0x69 => Instr::I32Popcnt,
            0x6a => Instr::I32Add,
            0x6b => Instr::I32Sub,
            0x6c => Instr::I32Mul,
            0x6d => Instr::I32DivS,
            0x6e => Instr::I32DivU,
            0x6f => Instr::I32RemS,
            0x70 => Instr::I32RemU,
            0x71 => Instr::I32And,
            0x72 => Instr::I32Or,
            0x73 => Instr::I32Xor,
            0x74 => Instr::I32Shl,
            0x75 => Instr::I32ShrS,
            0x76 => Instr::I32ShrU,
            0x77 => Instr::I32Rotl,
            0x78 => Instr::I32Rotr,
            0x79 => Instr::I64Clz,
            0x7a => Instr::I64Ctz,
            0x7b => Instr::I64Popcnt,
            0x7c => Instr::I64Add,
            0x7d => Instr::I64Sub,
            0x7e => Instr::I64Mul,
            0x7f => Instr::I64DivS,
            0x80 => Instr::I64DivU,
            0x81 => Instr::I64RemS,
            0x82 => Instr::I64RemU,
            0x83 => Instr::I64And,
            0x84 => Instr::I64Or,
            0x85 => Instr::I64Xor,
            0x86 => Instr::I64Shl,
            0x87 => Instr::I64ShrS,
            0x88 => Instr::I64ShrU,
            0x89 => Instr::I64Rotl,
            0x8a => Instr::I64Rotr,
            0x8b => Instr::F32Abs,
            0x8c => Instr::F32Neg,
            0x8d => Instr::F32Ceil,
            0x8e => Instr::F32Floor,
            0x8f => Instr::F32Trunc,
            0x90 => Instr::F32Nearest,
            0x91 => Instr::F32Sqrt,
            0x92 => Instr::F32Add,
            0x93 => Instr::F32Sub,
            0x94 => Instr::F32Mul,
            0x95 => Instr::F32Div,
            0x96 => Instr::F32Min,
            0x97 => Instr::F32Max,
            0x98 => Instr::F32Copysign,
            0x99 => Instr::F64Abs,
            0x9a => Instr::F64Neg,
            0x9b => Instr::F64Ceil,
            0x9c => Instr::F64Floor,
            0x9d => Instr::F64Trunc,
            0x9e => Instr::F64Nearest,
            0x9f => Instr::F64Sqrt,
            0xa0 => Instr::F64Add,
            0xa1 => Instr::F64Sub,
            0xa2 => Instr::F64Mul,
            0xa3 => Instr::F64Div,
            0xa4 => Instr::F64Min,
            0xa5 => Instr::F64Max,
            0xa6 => Instr::F64Copysign,
            0xa7 => Instr::I32WrapI64,
            0xa8 => Instr::I32TruncF32S,
            0xa9 => Instr::I32TruncF32U,
            0xaa => Instr::I32TruncF64S,
            0xab => Instr::I32TruncF64U,
            0xac => Instr::I64ExtendI32S,
            0xad => Instr::I64ExtendI32U,
            0xae => Instr::I64TruncF32S,
            0xaf => Instr::I64TruncF32U,
            0xb0 => Instr::I64TruncF64S,
            0xb1 => Instr::I64TruncF64U,
            0xb2 => Instr::F32ConvertI32S,
            0xb3 => Instr::F32ConvertI32U,
            0xb4 => Instr::F32ConvertI64S,
            0xb5 => Instr::F32ConvertI64U,
            0xb6 => Instr::F32DemoteF64,
            0xb7 => Instr::F64ConvertI32S,
            0xb8 => Instr::F64ConvertI32U,
            0xb9 => Instr::F64ConvertI64S,
            0xba => Instr::F64ConvertI64U,
            0xbb => Instr::F64PromoteF32,
            0xbc => Instr::I32ReinterpretF32,
            0xbd => Instr::I64ReinterpretF64,
            0xbe => Instr::F32ReinterpretI32,
            0xbf => Instr::F64ReinterpretI64,
            _ => {
                return Err(DeterministicWasiError::UnsupportedOpcode {
                    opcode,
                    offset: opcode_offset,
                });
            }
        };
        instrs.push(instr);
    }

    Err(DeterministicWasiError::MalformedControlFlow {
        detail: "function body missing terminating 0x0b end",
    })
}

/// Parses and validates a WebAssembly 1.0 binary module fail-closed.
pub fn parse_wasm_module(wasm_bytes: &[u8], max_memory_pages: u32) -> Result<ParsedWasmModule, DeterministicWasiError> {
    if wasm_bytes.len() > MAX_WASM_MODULE_BYTES {
        return Err(DeterministicWasiError::ModuleTooLarge {
            size_bytes: wasm_bytes.len(),
            max_bytes: MAX_WASM_MODULE_BYTES,
        });
    }
    if max_memory_pages == 0 || max_memory_pages > MAX_MEMORY_PAGES {
        return Err(DeterministicWasiError::InvalidConfig {
            detail: "max_memory_pages must be in 1..=MAX_MEMORY_PAGES",
        });
    }

    let mut reader = BinaryReader::from_bytes(wasm_bytes);
    let magic = reader.read_bytes(4)?;
    if magic != WASM_MAGIC {
        return Err(DeterministicWasiError::InvalidMagic);
    }
    let version_bytes = reader.read_bytes(4)?;
    if version_bytes != WASM_VERSION_1 {
        let ver_arr: [u8; 4] = version_bytes.try_into().map_err(|_| DeterministicWasiError::InvalidMagic)?;
        return Err(DeterministicWasiError::UnsupportedVersion(u32::from_le_bytes(ver_arr)));
    }

    let mut types: Vec<FuncType> = Vec::new();
    let mut imports: Vec<ImportedFunc> = Vec::new();
    let mut func_type_indices: Vec<u32> = Vec::new();
    let mut memory: Option<MemoryDecl> = None;
    let mut globals: Vec<GlobalDecl> = Vec::new();
    let mut func_exports: BTreeMap<String, u32> = BTreeMap::new();
    let mut seen_export_names: BTreeSet<String> = BTreeSet::new();
    let mut start_func: Option<u32> = None;
    let mut functions: Vec<DefinedFunc> = Vec::new();
    let mut data_segments: Vec<DataSegment> = Vec::new();
    let mut last_section_id: u8 = 0;

    while !reader.is_eof() {
        let id_offset = reader.pos;
        let section_id = reader.read_u8()?;
        let section_len = reader.read_u32_leb128()? as usize;
        let section_start = reader.pos;
        let section_end = section_start
            .checked_add(section_len)
            .ok_or(DeterministicWasiError::UnexpectedEof { offset: section_start })?;
        if section_end > wasm_bytes.len() {
            return Err(DeterministicWasiError::UnexpectedEof { offset: section_start });
        }

        if section_id != 0 {
            if section_id > 12 {
                return Err(DeterministicWasiError::InvalidSectionId {
                    id: section_id,
                    offset: id_offset,
                });
            }
            if section_id <= last_section_id {
                return Err(DeterministicWasiError::InvalidSectionOrder { section_id });
            }
            last_section_id = section_id;
        }

        match section_id {
            0 => {
                // Custom section: safely skip after length validation.
                reader.pos = section_end;
            }
            1 => {
                // Type section.
                let count = reader.read_vec_len()?;
                types.reserve(count);
                for _ in 0..count {
                    let form_offset = reader.pos;
                    let form = reader.read_u8()?;
                    if form != 0x60 {
                        return Err(DeterministicWasiError::InvalidTypeEncoding {
                            byte: form,
                            offset: form_offset,
                        });
                    }
                    let param_count = reader.read_vec_len()?;
                    let mut params = Vec::with_capacity(param_count);
                    for _ in 0..param_count {
                        params.push(reader.read_val_type()?);
                    }
                    let result_count = reader.read_vec_len()?;
                    let mut results = Vec::with_capacity(result_count);
                    for _ in 0..result_count {
                        results.push(reader.read_val_type()?);
                    }
                    types.push(FuncType { params, results });
                }
            }
            2 => {
                // Import section.
                let count = reader.read_vec_len()?;
                imports.reserve(count);
                for _ in 0..count {
                    let module = reader.read_name()?;
                    let name = reader.read_name()?;
                    let kind = reader.read_u8()?;
                    if kind != 0x00 {
                        return Err(DeterministicWasiError::UnsupportedImportKind { kind });
                    }
                    let type_idx = reader.read_u32_leb128()?;
                    let ft = types
                        .get(type_idx as usize)
                        .ok_or(DeterministicWasiError::InvalidTypeIndex { index: type_idx })?;
                    let host_kind = HostImportKind::resolve(&module, &name).ok_or_else(|| {
                        DeterministicWasiError::UnknownHostImport {
                            module: module.clone(),
                            name: name.clone(),
                        }
                    })?;
                    let (exp_params, exp_results) = host_kind.expected_signature();
                    if ft.params.as_slice() != exp_params || ft.results.as_slice() != exp_results {
                        return Err(DeterministicWasiError::HostImportSignatureMismatch { module, name });
                    }
                    imports.push(ImportedFunc {
                        type_idx,
                        kind: host_kind,
                    });
                }
            }
            3 => {
                // Function section.
                let count = reader.read_vec_len()?;
                func_type_indices.reserve(count);
                for _ in 0..count {
                    let type_idx = reader.read_u32_leb128()?;
                    if (type_idx as usize) >= types.len() {
                        return Err(DeterministicWasiError::InvalidTypeIndex { index: type_idx });
                    }
                    func_type_indices.push(type_idx);
                }
            }
            4 => {
                // Table section: validate bounds and ignore unused tables.
                let count = reader.read_vec_len()?;
                for _ in 0..count {
                    let elem_offset = reader.pos;
                    let elem_type = reader.read_u8()?;
                    if elem_type != 0x70 {
                        return Err(DeterministicWasiError::InvalidTypeEncoding {
                            byte: elem_type,
                            offset: elem_offset,
                        });
                    }
                    let _ = reader.read_limits()?;
                }
            }
            5 => {
                // Memory section (WebAssembly 1.0 allows at most 1 memory).
                let count = reader.read_vec_len()?;
                if count > 1 {
                    return Err(DeterministicWasiError::MemoryLimitExceeded {
                        requested_pages: count as u32,
                        max_pages: 1,
                    });
                }
                if count == 1 {
                    let (min_pages, max_pages) = reader.read_limits()?;
                    if min_pages > max_memory_pages {
                        return Err(DeterministicWasiError::MemoryLimitExceeded {
                            requested_pages: min_pages,
                            max_pages: max_memory_pages,
                        });
                    }
                    memory = Some(MemoryDecl { min_pages, max_pages });
                }
            }
            6 => {
                // Global section.
                let count = reader.read_vec_len()?;
                globals.reserve(count);
                for _ in 0..count {
                    let val_type = reader.read_val_type()?;
                    let mut_offset = reader.pos;
                    let mut_flag = reader.read_u8()?;
                    let mutable = match mut_flag {
                        0x00 => false,
                        0x01 => true,
                        _ => {
                            return Err(DeterministicWasiError::InvalidTypeEncoding {
                                byte: mut_flag,
                                offset: mut_offset,
                            });
                        }
                    };
                    let init = reader.read_const_expr(val_type)?;
                    globals.push(GlobalDecl { mutable, init });
                }
            }
            7 => {
                // Export section.
                let count = reader.read_vec_len()?;
                for _ in 0..count {
                    let name = reader.read_name()?;
                    if !seen_export_names.insert(name.clone()) {
                        return Err(DeterministicWasiError::InvalidExport { name });
                    }
                    let kind = reader.read_u8()?;
                    let idx = reader.read_u32_leb128()?;
                    if kind == 0x00 {
                        let total_funcs = imports.len().saturating_add(func_type_indices.len());
                        if (idx as usize) >= total_funcs {
                            return Err(DeterministicWasiError::InvalidFunctionIndex { index: idx });
                        }
                        func_exports.insert(name, idx);
                    }
                }
            }
            8 => {
                // Start section.
                let idx = reader.read_u32_leb128()?;
                let total_funcs = imports.len().saturating_add(func_type_indices.len());
                if (idx as usize) >= total_funcs {
                    return Err(DeterministicWasiError::InvalidFunctionIndex { index: idx });
                }
                start_func = Some(idx);
            }
            9 | 12 => {
                // Element or DataCount sections: validate payload bounds and skip.
                reader.pos = section_end;
            }
            10 => {
                // Code section.
                let body_count = reader.read_vec_len()?;
                if body_count != func_type_indices.len() {
                    return Err(DeterministicWasiError::FunctionCountMismatch {
                        declared: func_type_indices.len(),
                        bodies: body_count,
                    });
                }
                functions.reserve(body_count);
                for &type_idx in &func_type_indices {
                    let body_size = reader.read_u32_leb128()? as usize;
                    let body_start = reader.pos;
                    let body_end = body_start
                        .checked_add(body_size)
                        .ok_or(DeterministicWasiError::UnexpectedEof { offset: body_start })?;
                    if body_end > section_end {
                        return Err(DeterministicWasiError::UnexpectedEof { offset: body_start });
                    }

                    let local_decl_groups = reader.read_vec_len()?;
                    let mut locals = Vec::new();
                    for _ in 0..local_decl_groups {
                        let rep = reader.read_u32_leb128()? as usize;
                        let vt = reader.read_val_type()?;
                        let new_len = locals.len().checked_add(rep).ok_or(DeterministicWasiError::TooManyLocals {
                            count: usize::MAX,
                            max: MAX_LOCALS_PER_FUNC,
                        })?;
                        if new_len > MAX_LOCALS_PER_FUNC {
                            return Err(DeterministicWasiError::TooManyLocals {
                                count: new_len,
                                max: MAX_LOCALS_PER_FUNC,
                            });
                        }
                        for _ in 0..rep {
                            locals.push(vt);
                        }
                    }

                    let body = decode_function_body(&mut reader, body_end)?;
                    functions.push(DefinedFunc { type_idx, locals, body });
                }
            }
            11 => {
                // Data section.
                let count = reader.read_vec_len()?;
                data_segments.reserve(count);
                for _ in 0..count {
                    let flag_offset = reader.pos;
                    let flag = reader.read_u32_leb128()?;
                    if flag != 0 {
                        return Err(DeterministicWasiError::InvalidTypeEncoding {
                            byte: flag as u8,
                            offset: flag_offset,
                        });
                    }
                    let offset_val = reader.read_const_expr(WasmValType::I32)?;
                    let offset_i32 = offset_val.as_i32().ok_or(DeterministicWasiError::TypeMismatch {
                        expected: "i32",
                        actual: offset_val.val_type().name(),
                    })?;
                    let byte_len = reader.read_u32_leb128()? as usize;
                    let data = reader.read_bytes(byte_len)?.to_vec();
                    data_segments.push(DataSegment {
                        offset: offset_i32 as u32,
                        bytes: data,
                    });
                }
            }
            _ => {
                return Err(DeterministicWasiError::InvalidSectionId {
                    id: section_id,
                    offset: id_offset,
                });
            }
        }

        if reader.pos != section_end {
            return Err(DeterministicWasiError::SectionLengthMismatch {
                section_id,
                expected: section_len,
                actual: reader.pos.saturating_sub(section_start),
            });
        }
    }

    if func_type_indices.len() != functions.len() {
        return Err(DeterministicWasiError::FunctionCountMismatch {
            declared: func_type_indices.len(),
            bodies: functions.len(),
        });
    }

    let module_blake3 = domain_blake3(MODULE_DIGEST_DOMAIN, wasm_bytes);

    Ok(ParsedWasmModule {
        types,
        imports,
        functions,
        memory,
        globals,
        func_exports,
        start_func,
        data_segments,
        module_blake3,
    })
}

// ---------------------------------------------------------------------------
// Stack-Machine Runtime & Deterministic WASI Host
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LabelKind {
    Function,
    Block,
    Loop,
    If,
}

#[derive(Debug, Clone, Copy)]
struct LabelFrame {
    kind: LabelKind,
    continuation_pc: usize,
    end_pc: usize,
    stack_height: usize,
    branch_arity: usize,
    expected_result: Option<WasmValType>,
}

struct CallFrame {
    def_idx: usize,
    pc: usize,
    locals: Vec<WasmVal>,
    labels: Vec<LabelFrame>,
}

struct RuntimeState<'a> {
    module: &'a ParsedWasmModule,
    config: &'a DeterministicWasiConfig,
    vfs_digest: [u8; 32],
    memory: Vec<u8>,
    memory_max_pages: u32,
    globals: Vec<WasmVal>,
    value_stack: Vec<WasmVal>,
    call_stack: Vec<CallFrame>,
    fuel_consumed: u64,
    nan_normalizations: u64,
    clock_calls: u64,
    random_counter: u64,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    codegen_output: Vec<u8>,
    host_calls: Vec<WasiHostTranscriptEntry>,
    exited: Option<u32>,
}

impl<'a> RuntimeState<'a> {
    fn init(
        module: &'a ParsedWasmModule,
        config: &'a DeterministicWasiConfig,
        vfs_digest: [u8; 32],
    ) -> Result<Self, DeterministicWasiError> {
        let (initial_pages, memory_max_pages) = match module.memory {
            Some(decl) => {
                if decl.min_pages > config.max_memory_pages {
                    return Err(DeterministicWasiError::MemoryLimitExceeded {
                        requested_pages: decl.min_pages,
                        max_pages: config.max_memory_pages,
                    });
                }
                let effective_max = decl.max_pages.map_or(config.max_memory_pages, |m| m.min(config.max_memory_pages));
                (decl.min_pages, effective_max)
            }
            None => (0, 0),
        };

        let initial_bytes = (initial_pages as usize).checked_mul(WASM_PAGE_BYTES).ok_or(
            DeterministicWasiError::MemoryLimitExceeded {
                requested_pages: initial_pages,
                max_pages: config.max_memory_pages,
            },
        )?;
        let mut memory = vec![0u8; initial_bytes];

        for seg in &module.data_segments {
            if module.memory.is_none() {
                return Err(DeterministicWasiError::MemoryNotDefined);
            }
            let memory_len = memory.len();
            let start = seg.offset as usize;
            let end = start.checked_add(seg.bytes.len()).ok_or(DeterministicWasiError::DataSegmentOutOfBounds {
                offset: u64::from(seg.offset),
                len: seg.bytes.len(),
                memory_len,
            })?;
            let dst = memory.get_mut(start..end).ok_or(DeterministicWasiError::DataSegmentOutOfBounds {
                offset: u64::from(seg.offset),
                len: seg.bytes.len(),
                memory_len,
            })?;
            dst.copy_from_slice(&seg.bytes);
        }

        let globals = module.globals.iter().map(|g| g.init).collect();

        Ok(Self {
            module,
            config,
            vfs_digest,
            memory,
            memory_max_pages,
            globals,
            value_stack: Vec::with_capacity(256),
            call_stack: Vec::with_capacity(16),
            fuel_consumed: 0,
            nan_normalizations: 0,
            clock_calls: 0,
            random_counter: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
            codegen_output: Vec::new(),
            host_calls: Vec::new(),
            exited: None,
        })
    }

    fn consume_fuel(&mut self, amount: u64) -> Result<(), DeterministicWasiError> {
        let next = self.fuel_consumed.saturating_add(amount);
        if next > self.config.fuel_limit {
            self.fuel_consumed = self.config.fuel_limit;
            return Err(DeterministicWasiError::FuelExhausted {
                limit: self.config.fuel_limit,
            });
        }
        self.fuel_consumed = next;
        Ok(())
    }

    fn push_val(&mut self, v: WasmVal) -> Result<(), DeterministicWasiError> {
        if self.value_stack.len() >= MAX_VALUE_STACK_DEPTH {
            return Err(DeterministicWasiError::ValueStackOverflow {
                max_depth: MAX_VALUE_STACK_DEPTH,
            });
        }
        self.value_stack.push(v);
        Ok(())
    }

    fn pop_val(&mut self) -> Result<WasmVal, DeterministicWasiError> {
        self.value_stack.pop().ok_or(DeterministicWasiError::ValueStackUnderflow)
    }

    fn pop_i32(&mut self) -> Result<i32, DeterministicWasiError> {
        match self.pop_val()? {
            WasmVal::I32(v) => Ok(v),
            other => Err(DeterministicWasiError::TypeMismatch {
                expected: "i32",
                actual: other.val_type().name(),
            }),
        }
    }

    fn pop_i64(&mut self) -> Result<i64, DeterministicWasiError> {
        match self.pop_val()? {
            WasmVal::I64(v) => Ok(v),
            other => Err(DeterministicWasiError::TypeMismatch {
                expected: "i64",
                actual: other.val_type().name(),
            }),
        }
    }

    fn pop_f32(&mut self) -> Result<f32, DeterministicWasiError> {
        match self.pop_val()? {
            WasmVal::F32(bits) => Ok(f32::from_bits(bits)),
            other => Err(DeterministicWasiError::TypeMismatch {
                expected: "f32",
                actual: other.val_type().name(),
            }),
        }
    }

    fn pop_f64(&mut self) -> Result<f64, DeterministicWasiError> {
        match self.pop_val()? {
            WasmVal::F64(bits) => Ok(f64::from_bits(bits)),
            other => Err(DeterministicWasiError::TypeMismatch {
                expected: "f64",
                actual: other.val_type().name(),
            }),
        }
    }

    fn norm_f32(&mut self, value: f32) -> WasmVal {
        if value.is_nan() {
            self.nan_normalizations = self.nan_normalizations.saturating_add(1);
            WasmVal::F32(CANONICAL_F32_NAN_BITS)
        } else {
            WasmVal::F32(value.to_bits())
        }
    }

    fn norm_f64(&mut self, value: f64) -> WasmVal {
        if value.is_nan() {
            self.nan_normalizations = self.nan_normalizations.saturating_add(1);
            WasmVal::F64(CANONICAL_F64_NAN_BITS)
        } else {
            WasmVal::F64(value.to_bits())
        }
    }

    fn effective_addr(base: i32, offset: u32) -> u64 {
        u64::from(base as u32).saturating_add(u64::from(offset))
    }

    fn mem_read_slice(&self, addr: u64, len: usize) -> Result<&[u8], DeterministicWasiError> {
        if self.module.memory.is_none() {
            return Err(DeterministicWasiError::MemoryNotDefined);
        }
        let start = usize::try_from(addr).map_err(|_| DeterministicWasiError::MemoryOutOfBounds {
            addr,
            len,
            memory_len: self.memory.len(),
        })?;
        let end = start.checked_add(len).ok_or(DeterministicWasiError::MemoryOutOfBounds {
            addr,
            len,
            memory_len: self.memory.len(),
        })?;
        self.memory.get(start..end).ok_or(DeterministicWasiError::MemoryOutOfBounds {
            addr,
            len,
            memory_len: self.memory.len(),
        })
    }

    fn mem_write_slice(&mut self, addr: u64, data: &[u8]) -> Result<(), DeterministicWasiError> {
        if self.module.memory.is_none() {
            return Err(DeterministicWasiError::MemoryNotDefined);
        }
        let memory_len = self.memory.len();
        let len = data.len();
        let start =
            usize::try_from(addr).map_err(|_| DeterministicWasiError::MemoryOutOfBounds { addr, len, memory_len })?;
        let end = start.checked_add(len).ok_or(DeterministicWasiError::MemoryOutOfBounds { addr, len, memory_len })?;
        let dst = self.memory.get_mut(start..end).ok_or(DeterministicWasiError::MemoryOutOfBounds {
            addr,
            len,
            memory_len,
        })?;
        dst.copy_from_slice(data);
        Ok(())
    }

    fn mem_read_u32_le(&self, addr: u64) -> Result<u32, DeterministicWasiError> {
        let slice = self.mem_read_slice(addr, 4)?;
        let arr: [u8; 4] = slice.try_into().map_err(|_| DeterministicWasiError::MemoryOutOfBounds {
            addr,
            len: 4,
            memory_len: self.memory.len(),
        })?;
        Ok(u32::from_le_bytes(arr))
    }

    fn mem_read_u64_le(&self, addr: u64) -> Result<u64, DeterministicWasiError> {
        let slice = self.mem_read_slice(addr, 8)?;
        let arr: [u8; 8] = slice.try_into().map_err(|_| DeterministicWasiError::MemoryOutOfBounds {
            addr,
            len: 8,
            memory_len: self.memory.len(),
        })?;
        Ok(u64::from_le_bytes(arr))
    }

    fn mem_write_u32_le(&mut self, addr: u64, value: u32) -> Result<(), DeterministicWasiError> {
        self.mem_write_slice(addr, &value.to_le_bytes())
    }

    fn mem_write_u64_le(&mut self, addr: u64, value: u64) -> Result<(), DeterministicWasiError> {
        self.mem_write_slice(addr, &value.to_le_bytes())
    }

    fn invoke_function(&mut self, func_idx: u32, args: &[WasmVal]) -> Result<Vec<WasmVal>, DeterministicWasiError> {
        let sig = self.module.func_signature(func_idx)?;
        if args.len() != sig.params.len() {
            return Err(DeterministicWasiError::InvalidArgumentCount {
                expected: sig.params.len(),
                actual: args.len(),
            });
        }
        for (i, (&arg, &exp_ty)) in args.iter().zip(sig.params.iter()).enumerate() {
            if arg.val_type() != exp_ty {
                return Err(DeterministicWasiError::InvalidArgumentType {
                    index: i,
                    expected: exp_ty,
                    actual: arg.val_type(),
                });
            }
        }
        for &arg in args {
            self.push_val(arg)?;
        }
        let result_arity = sig.results.len();
        self.enter_call(func_idx)?;
        self.run_loop()?;

        if self.exited.is_some() {
            return Ok(Vec::new());
        }

        let mut results = Vec::with_capacity(result_arity);
        for _ in 0..result_arity {
            results.push(self.pop_val()?);
        }
        results.reverse();
        Ok(results)
    }

    fn enter_call(&mut self, func_idx: u32) -> Result<(), DeterministicWasiError> {
        let idx = func_idx as usize;
        if let Some(imported) = self.module.imports.get(idx) {
            return self.invoke_host_import(imported.kind);
        }

        if self.call_stack.len() >= self.config.max_call_depth {
            return Err(DeterministicWasiError::CallStackOverflow {
                max_depth: self.config.max_call_depth,
            });
        }

        let def_idx = idx
            .checked_sub(self.module.imports.len())
            .ok_or(DeterministicWasiError::InvalidFunctionIndex { index: func_idx })?;
        let def = self
            .module
            .functions
            .get(def_idx)
            .ok_or(DeterministicWasiError::InvalidFunctionIndex { index: func_idx })?;
        let sig = self.module.func_type(def.type_idx)?;

        let param_count = sig.params.len();
        let mut locals = vec![WasmVal::I32(0); param_count + def.locals.len()];
        for i in (0..param_count).rev() {
            let val = self.pop_val()?;
            let exp_ty = sig.params.get(i).copied().ok_or(DeterministicWasiError::ValueStackUnderflow)?;
            if val.val_type() != exp_ty {
                return Err(DeterministicWasiError::TypeMismatch {
                    expected: exp_ty.name(),
                    actual: val.val_type().name(),
                });
            }
            if let Some(slot) = locals.get_mut(i) {
                *slot = val;
            }
        }
        for (offset, &local_ty) in def.locals.iter().enumerate() {
            if let Some(slot) = locals.get_mut(param_count + offset) {
                *slot = local_ty.zero_value();
            }
        }

        let fn_label = LabelFrame {
            kind: LabelKind::Function,
            continuation_pc: def.body.len(),
            end_pc: def.body.len().saturating_sub(1),
            stack_height: self.value_stack.len(),
            branch_arity: sig.results.len(),
            expected_result: if sig.results.len() == 1 {
                sig.results.first().copied()
            } else {
                None
            },
        };

        self.call_stack.push(CallFrame {
            def_idx,
            pc: 0,
            locals,
            labels: vec![fn_label],
        });
        Ok(())
    }

    fn return_from_frame(&mut self) -> Result<(), DeterministicWasiError> {
        let frame = self.call_stack.pop().ok_or(DeterministicWasiError::MalformedControlFlow {
            detail: "return with empty call stack",
        })?;
        let fn_label = frame.labels.first().copied().ok_or(DeterministicWasiError::MalformedControlFlow {
            detail: "missing function label",
        })?;
        self.unwind_value_stack(fn_label.stack_height, fn_label.branch_arity, fn_label.expected_result)?;
        Ok(())
    }

    fn unwind_value_stack(
        &mut self,
        target_height: usize,
        arity: usize,
        expected_result: Option<WasmValType>,
    ) -> Result<(), DeterministicWasiError> {
        if self.value_stack.len() < target_height.saturating_add(arity) {
            return Err(DeterministicWasiError::ValueStackUnderflow);
        }
        let mut carried = Vec::with_capacity(arity);
        for _ in 0..arity {
            carried.push(self.pop_val()?);
        }
        carried.reverse();
        if let (Some(exp_ty), Some(actual)) = (expected_result, carried.first())
            && carried.len() == 1
            && actual.val_type() != exp_ty
        {
            return Err(DeterministicWasiError::TypeMismatch {
                expected: exp_ty.name(),
                actual: actual.val_type().name(),
            });
        }
        self.value_stack.truncate(target_height);
        for val in carried {
            self.push_val(val)?;
        }
        Ok(())
    }

    fn perform_branch(&mut self, depth: u32) -> Result<(), DeterministicWasiError> {
        let depth_usize = depth as usize;
        let (target_idx, target_label) = {
            let frame = self.call_stack.last().ok_or(DeterministicWasiError::MalformedControlFlow {
                detail: "branch with empty call stack",
            })?;
            let label_idx = frame
                .labels
                .len()
                .checked_sub(1 + depth_usize)
                .ok_or(DeterministicWasiError::InvalidBranchDepth { depth })?;
            let label = *frame.labels.get(label_idx).ok_or(DeterministicWasiError::InvalidBranchDepth { depth })?;
            (label_idx, label)
        };

        if target_label.kind == LabelKind::Function {
            return self.return_from_frame();
        }

        self.unwind_value_stack(target_label.stack_height, target_label.branch_arity, target_label.expected_result)?;

        let frame = self.call_stack.last_mut().ok_or(DeterministicWasiError::MalformedControlFlow {
            detail: "missing active frame after branch",
        })?;
        match target_label.kind {
            LabelKind::Loop => {
                frame.labels.truncate(target_idx + 1);
                frame.pc = target_label.continuation_pc;
            }
            LabelKind::Block | LabelKind::If => {
                frame.labels.truncate(target_idx);
                frame.pc = target_label.end_pc + 1;
            }
            LabelKind::Function => unreachable!(),
        }
        Ok(())
    }

    fn invoke_host_import(&mut self, kind: HostImportKind) -> Result<(), DeterministicWasiError> {
        self.consume_fuel(1)?;
        match kind {
            HostImportKind::WasiFdWrite => self.host_wasi_fd_write(),
            HostImportKind::WasiClockTimeGet => self.host_wasi_clock_time_get(),
            HostImportKind::WasiRandomGet => self.host_wasi_random_get(),
            HostImportKind::WasiEnvironSizesGet => self.host_wasi_environ_sizes_get(),
            HostImportKind::WasiEnvironGet => self.host_wasi_environ_get(),
            HostImportKind::WasiProcExit => self.host_wasi_proc_exit(),
            HostImportKind::MantleVfsRead => self.host_mantle_vfs_read(),
        }
    }

    fn host_wasi_fd_write(&mut self) -> Result<(), DeterministicWasiError> {
        let nwritten_ptr = self.pop_i32()? as u32;
        let iovs_len = self.pop_i32()? as u32;
        let iovs_ptr = self.pop_i32()? as u32;
        let fd = self.pop_i32()? as u32;

        if fd != 1 && fd != 2 && fd != 3 {
            self.push_val(WasmVal::I32(WASI_ERRNO_BADF))?;
            return Ok(());
        }

        let mut chunk = Vec::new();
        for i in 0..iovs_len {
            let entry_addr = u64::from(iovs_ptr).saturating_add(u64::from(i).saturating_mul(8));
            let buf_ptr = self.mem_read_u32_le(entry_addr)?;
            let buf_len = self.mem_read_u32_le(entry_addr.saturating_add(4))? as usize;
            let data = self.mem_read_slice(u64::from(buf_ptr), buf_len)?;
            chunk.extend_from_slice(data);
        }

        let max_bytes = self.config.max_output_bytes;
        let target_buf = match fd {
            1 => &mut self.stdout,
            2 => &mut self.stderr,
            3 => &mut self.codegen_output,
            _ => unreachable!(),
        };
        if target_buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(DeterministicWasiError::OutputLimitExceeded { fd, max_bytes });
        }
        target_buf.extend_from_slice(&chunk);

        let bytes_written =
            u32::try_from(chunk.len()).map_err(|_| DeterministicWasiError::OutputLimitExceeded { fd, max_bytes })?;
        self.mem_write_u32_le(u64::from(nwritten_ptr), bytes_written)?;
        self.host_calls.push(WasiHostTranscriptEntry::FdWrite {
            fd,
            bytes_written,
            data_blake3_hex: blake3::hash(&chunk).to_hex().to_string(),
        });
        self.push_val(WasmVal::I32(WASI_ERRNO_SUCCESS))?;
        Ok(())
    }

    fn host_wasi_clock_time_get(&mut self) -> Result<(), DeterministicWasiError> {
        let time_ptr = self.pop_i32()? as u32;
        let _precision = self.pop_i64()?;
        let clock_id = self.pop_i32()? as u32;

        if clock_id > 3 {
            self.push_val(WasmVal::I32(WASI_ERRNO_INVAL))?;
            return Ok(());
        }

        let timestamp_ns = VIRTUAL_EPOCH_NS.saturating_add(self.clock_calls.saturating_mul(self.config.clock_step_ns));
        self.clock_calls = self.clock_calls.saturating_add(1);
        self.mem_write_u64_le(u64::from(time_ptr), timestamp_ns)?;
        self.host_calls.push(WasiHostTranscriptEntry::ClockTimeGet { clock_id, timestamp_ns });
        self.push_val(WasmVal::I32(WASI_ERRNO_SUCCESS))?;
        Ok(())
    }

    fn host_wasi_random_get(&mut self) -> Result<(), DeterministicWasiError> {
        let buf_len = self.pop_i32()? as u32;
        let buf_ptr = self.pop_i32()? as u32;

        match self.config.entropy_policy {
            WasiEntropyPolicy::StrictPure => Err(DeterministicWasiError::EntropyDenied),
            WasiEntropyPolicy::SeededDeterministic => {
                let len = buf_len as usize;
                // Validate bounds before generating output.
                let _ = self.mem_read_slice(u64::from(buf_ptr), len)?;
                let counter = self.random_counter;
                self.random_counter = self.random_counter.saturating_add(1);

                let mut hasher = blake3::Hasher::new();
                hasher.update(RANDOM_XOF_DOMAIN);
                hasher.update(&self.module.module_blake3);
                hasher.update(&self.vfs_digest);
                hasher.update(&counter.to_le_bytes());
                hasher.update(&buf_len.to_le_bytes());
                let mut out = vec![0u8; len];
                hasher.finalize_xof().fill(&mut out);

                self.mem_write_slice(u64::from(buf_ptr), &out)?;
                self.host_calls.push(WasiHostTranscriptEntry::RandomGet {
                    len: buf_len,
                    counter,
                    bytes_blake3_hex: blake3::hash(&out).to_hex().to_string(),
                });
                self.push_val(WasmVal::I32(WASI_ERRNO_SUCCESS))?;
                Ok(())
            }
        }
    }

    fn host_wasi_environ_sizes_get(&mut self) -> Result<(), DeterministicWasiError> {
        let buf_size_ptr = self.pop_i32()? as u32;
        let count_ptr = self.pop_i32()? as u32;

        let count = self.config.env.len() as u32;
        let mut buf_size: usize = 0;
        for (k, v) in &self.config.env {
            buf_size = buf_size.saturating_add(k.len()).saturating_add(1).saturating_add(v.len()).saturating_add(1);
        }
        let buf_size_u32 = u32::try_from(buf_size).unwrap_or(u32::MAX);
        self.mem_write_u32_le(u64::from(count_ptr), count)?;
        self.mem_write_u32_le(u64::from(buf_size_ptr), buf_size_u32)?;
        self.host_calls.push(WasiHostTranscriptEntry::EnvironSizesGet {
            count,
            buf_size: buf_size_u32,
        });
        self.push_val(WasmVal::I32(WASI_ERRNO_SUCCESS))?;
        Ok(())
    }

    fn host_wasi_environ_get(&mut self) -> Result<(), DeterministicWasiError> {
        let environ_buf_ptr = self.pop_i32()? as u32;
        let environ_ptrs_ptr = self.pop_i32()? as u32;

        let mut cur_ptr_slot = u64::from(environ_ptrs_ptr);
        let mut cur_buf = u64::from(environ_buf_ptr);
        let mut total_bytes: u32 = 0;

        for (k, v) in &self.config.env {
            let entry_ptr = u32::try_from(cur_buf).map_err(|_| DeterministicWasiError::MemoryOutOfBounds {
                addr: cur_buf,
                len: 1,
                memory_len: self.memory.len(),
            })?;
            self.mem_write_u32_le(cur_ptr_slot, entry_ptr)?;
            cur_ptr_slot = cur_ptr_slot.saturating_add(4);

            let mut entry = Vec::with_capacity(k.len() + v.len() + 2);
            entry.extend_from_slice(k.as_bytes());
            entry.push(b'=');
            entry.extend_from_slice(v.as_bytes());
            entry.push(0);
            self.mem_write_slice(cur_buf, &entry)?;
            cur_buf = cur_buf.saturating_add(entry.len() as u64);
            total_bytes = total_bytes.saturating_add(entry.len() as u32);
        }

        self.host_calls.push(WasiHostTranscriptEntry::EnvironGet {
            count: self.config.env.len() as u32,
            buf_size: total_bytes,
        });
        self.push_val(WasmVal::I32(WASI_ERRNO_SUCCESS))?;
        Ok(())
    }

    fn host_wasi_proc_exit(&mut self) -> Result<(), DeterministicWasiError> {
        let code = self.pop_i32()? as u32;
        self.host_calls.push(WasiHostTranscriptEntry::ProcExit { exit_code: code });
        self.exited = Some(code);
        self.call_stack.clear();
        Ok(())
    }

    fn host_mantle_vfs_read(&mut self) -> Result<(), DeterministicWasiError> {
        let out_cap = self.pop_i32()? as u32;
        let out_ptr = self.pop_i32()? as u32;
        let path_len = self.pop_i32()? as u32;
        let path_ptr = self.pop_i32()? as u32;

        let path_bytes = self.mem_read_slice(u64::from(path_ptr), path_len as usize)?.to_vec();
        let path = String::from_utf8(path_bytes).map_err(|_| DeterministicWasiError::InvalidVfsPath {
            path: "<non-utf8>".to_string(),
        })?;
        validate_vfs_path(&path)?;

        match self.config.vfs.get(&path) {
            Some(content) => {
                let to_copy = content.len().min(out_cap as usize);
                if let Some(slice) = content.get(..to_copy) {
                    self.mem_write_slice(u64::from(out_ptr), slice)?;
                }
                self.host_calls.push(WasiHostTranscriptEntry::MantleVfsRead {
                    path,
                    found: true,
                    bytes_read: to_copy as u32,
                });
                self.push_val(WasmVal::I32(to_copy as i32))?;
                Ok(())
            }
            None => {
                self.host_calls.push(WasiHostTranscriptEntry::MantleVfsRead {
                    path,
                    found: false,
                    bytes_read: 0,
                });
                self.push_val(WasmVal::I32(-1))?;
                Ok(())
            }
        }
    }

    fn run_loop(&mut self) -> Result<(), DeterministicWasiError> {
        while !self.call_stack.is_empty() && self.exited.is_none() {
            self.consume_fuel(1)?;

            let (def_idx, pc) = {
                let frame = self.call_stack.last().ok_or(DeterministicWasiError::MalformedControlFlow {
                    detail: "empty call stack",
                })?;
                (frame.def_idx, frame.pc)
            };

            let instr = self.module.functions.get(def_idx).and_then(|f| f.body.get(pc)).ok_or(
                DeterministicWasiError::MalformedControlFlow {
                    detail: "instruction pointer out of bounds",
                },
            )?;

            // Default next pc advances by 1; control-flow ops override as needed.
            if let Some(frame) = self.call_stack.last_mut() {
                frame.pc = pc + 1;
            }

            match instr {
                Instr::Unreachable => return Err(DeterministicWasiError::UnreachableTrap),
                Instr::Nop => {}
                Instr::Block { block_type, end_pc } => {
                    let (param_arity, result_arity, expected_result) = self.module.block_arities(*block_type)?;
                    let stack_height = self
                        .value_stack
                        .len()
                        .checked_sub(param_arity)
                        .ok_or(DeterministicWasiError::ValueStackUnderflow)?;
                    if let Some(frame) = self.call_stack.last_mut() {
                        frame.labels.push(LabelFrame {
                            kind: LabelKind::Block,
                            continuation_pc: *end_pc + 1,
                            end_pc: *end_pc,
                            stack_height,
                            branch_arity: result_arity,
                            expected_result,
                        });
                    }
                }
                Instr::Loop { block_type, end_pc } => {
                    let (param_arity, _result_arity, _expected_result) = self.module.block_arities(*block_type)?;
                    let stack_height = self
                        .value_stack
                        .len()
                        .checked_sub(param_arity)
                        .ok_or(DeterministicWasiError::ValueStackUnderflow)?;
                    if let Some(frame) = self.call_stack.last_mut() {
                        frame.labels.push(LabelFrame {
                            kind: LabelKind::Loop,
                            continuation_pc: pc + 1,
                            end_pc: *end_pc,
                            stack_height,
                            branch_arity: param_arity,
                            expected_result: None,
                        });
                    }
                }
                Instr::If {
                    block_type,
                    else_pc,
                    end_pc,
                } => {
                    let cond = self.pop_i32()?;
                    let (param_arity, result_arity, expected_result) = self.module.block_arities(*block_type)?;
                    let stack_height = self
                        .value_stack
                        .len()
                        .checked_sub(param_arity)
                        .ok_or(DeterministicWasiError::ValueStackUnderflow)?;
                    if cond != 0 {
                        if let Some(frame) = self.call_stack.last_mut() {
                            frame.labels.push(LabelFrame {
                                kind: LabelKind::If,
                                continuation_pc: *end_pc + 1,
                                end_pc: *end_pc,
                                stack_height,
                                branch_arity: result_arity,
                                expected_result,
                            });
                        }
                    } else if let Some(epc) = *else_pc {
                        if let Some(frame) = self.call_stack.last_mut() {
                            frame.labels.push(LabelFrame {
                                kind: LabelKind::If,
                                continuation_pc: *end_pc + 1,
                                end_pc: *end_pc,
                                stack_height,
                                branch_arity: result_arity,
                                expected_result,
                            });
                            frame.pc = epc + 1;
                        }
                    } else if let Some(frame) = self.call_stack.last_mut() {
                        frame.pc = *end_pc + 1;
                    }
                }
                Instr::Else { end_pc } => {
                    if let Some(frame) = self.call_stack.last_mut() {
                        let popped = frame.labels.pop().ok_or(DeterministicWasiError::MalformedControlFlow {
                            detail: "else with empty label stack",
                        })?;
                        if popped.kind != LabelKind::If {
                            return Err(DeterministicWasiError::MalformedControlFlow {
                                detail: "else did not close an if label",
                            });
                        }
                        frame.pc = *end_pc + 1;
                    }
                }
                Instr::End => {
                    let is_fn_end = {
                        let frame = self.call_stack.last_mut().ok_or(DeterministicWasiError::MalformedControlFlow {
                            detail: "end with empty call stack",
                        })?;
                        let top = frame.labels.last().copied().ok_or(DeterministicWasiError::MalformedControlFlow {
                            detail: "end with empty label stack",
                        })?;
                        if top.kind == LabelKind::Function {
                            true
                        } else {
                            frame.labels.pop();
                            false
                        }
                    };
                    if is_fn_end {
                        self.return_from_frame()?;
                    }
                }
                Instr::Br(depth) => self.perform_branch(*depth)?,
                Instr::BrIf(depth) => {
                    let cond = self.pop_i32()?;
                    if cond != 0 {
                        self.perform_branch(*depth)?;
                    }
                }
                Instr::BrTable { targets, default } => {
                    let idx = self.pop_i32()? as u32 as usize;
                    let depth = targets.get(idx).copied().unwrap_or(*default);
                    self.perform_branch(depth)?;
                }
                Instr::Return => self.return_from_frame()?,
                Instr::Call(target_idx) => self.enter_call(*target_idx)?,
                Instr::Drop => {
                    let _ = self.pop_val()?;
                }
                Instr::Select => {
                    let cond = self.pop_i32()?;
                    let v2 = self.pop_val()?;
                    let v1 = self.pop_val()?;
                    if v1.val_type() != v2.val_type() {
                        return Err(DeterministicWasiError::TypeMismatch {
                            expected: v1.val_type().name(),
                            actual: v2.val_type().name(),
                        });
                    }
                    self.push_val(if cond != 0 { v1 } else { v2 })?;
                }
                Instr::LocalGet(idx) => {
                    let val = self
                        .call_stack
                        .last()
                        .and_then(|f| f.locals.get(*idx as usize))
                        .copied()
                        .ok_or(DeterministicWasiError::InvalidLocalIndex { index: *idx })?;
                    self.push_val(val)?;
                }
                Instr::LocalSet(idx) => {
                    let val = self.pop_val()?;
                    let slot = self
                        .call_stack
                        .last_mut()
                        .and_then(|f| f.locals.get_mut(*idx as usize))
                        .ok_or(DeterministicWasiError::InvalidLocalIndex { index: *idx })?;
                    if slot.val_type() != val.val_type() {
                        return Err(DeterministicWasiError::TypeMismatch {
                            expected: slot.val_type().name(),
                            actual: val.val_type().name(),
                        });
                    }
                    *slot = val;
                }
                Instr::LocalTee(idx) => {
                    let val = *self.value_stack.last().ok_or(DeterministicWasiError::ValueStackUnderflow)?;
                    let slot = self
                        .call_stack
                        .last_mut()
                        .and_then(|f| f.locals.get_mut(*idx as usize))
                        .ok_or(DeterministicWasiError::InvalidLocalIndex { index: *idx })?;
                    if slot.val_type() != val.val_type() {
                        return Err(DeterministicWasiError::TypeMismatch {
                            expected: slot.val_type().name(),
                            actual: val.val_type().name(),
                        });
                    }
                    *slot = val;
                }
                Instr::GlobalGet(idx) => {
                    let val = self
                        .globals
                        .get(*idx as usize)
                        .copied()
                        .ok_or(DeterministicWasiError::InvalidGlobalIndex { index: *idx })?;
                    self.push_val(val)?;
                }
                Instr::GlobalSet(idx) => {
                    let decl = self
                        .module
                        .globals
                        .get(*idx as usize)
                        .ok_or(DeterministicWasiError::InvalidGlobalIndex { index: *idx })?;
                    if !decl.mutable {
                        return Err(DeterministicWasiError::ImmutableGlobalWrite { index: *idx });
                    }
                    let val = self.pop_val()?;
                    let slot = self
                        .globals
                        .get_mut(*idx as usize)
                        .ok_or(DeterministicWasiError::InvalidGlobalIndex { index: *idx })?;
                    if slot.val_type() != val.val_type() {
                        return Err(DeterministicWasiError::TypeMismatch {
                            expected: slot.val_type().name(),
                            actual: val.val_type().name(),
                        });
                    }
                    *slot = val;
                }
                Instr::I32Load(m) => {
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    let v = self.mem_read_u32_le(addr)? as i32;
                    self.push_val(WasmVal::I32(v))?;
                }
                Instr::I64Load(m) => {
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    let v = self.mem_read_u64_le(addr)? as i64;
                    self.push_val(WasmVal::I64(v))?;
                }
                Instr::F32Load(m) => {
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    let bits = self.mem_read_u32_le(addr)?;
                    self.push_val(WasmVal::F32(bits))?;
                }
                Instr::F64Load(m) => {
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    let bits = self.mem_read_u64_le(addr)?;
                    self.push_val(WasmVal::F64(bits))?;
                }
                Instr::I32Load8S(m) => {
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    let b =
                        *self.mem_read_slice(addr, 1)?.first().ok_or(DeterministicWasiError::MemoryOutOfBounds {
                            addr,
                            len: 1,
                            memory_len: self.memory.len(),
                        })?;
                    self.push_val(WasmVal::I32(i32::from(b as i8)))?;
                }
                Instr::I32Load8U(m) => {
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    let b =
                        *self.mem_read_slice(addr, 1)?.first().ok_or(DeterministicWasiError::MemoryOutOfBounds {
                            addr,
                            len: 1,
                            memory_len: self.memory.len(),
                        })?;
                    self.push_val(WasmVal::I32(i32::from(b)))?;
                }
                Instr::I32Load16S(m) => {
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    let s = self.mem_read_slice(addr, 2)?;
                    let arr: [u8; 2] = s.try_into().map_err(|_| DeterministicWasiError::MemoryOutOfBounds {
                        addr,
                        len: 2,
                        memory_len: self.memory.len(),
                    })?;
                    self.push_val(WasmVal::I32(i32::from(i16::from_le_bytes(arr))))?;
                }
                Instr::I32Load16U(m) => {
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    let s = self.mem_read_slice(addr, 2)?;
                    let arr: [u8; 2] = s.try_into().map_err(|_| DeterministicWasiError::MemoryOutOfBounds {
                        addr,
                        len: 2,
                        memory_len: self.memory.len(),
                    })?;
                    self.push_val(WasmVal::I32(i32::from(u16::from_le_bytes(arr))))?;
                }
                Instr::I64Load8S(m) => {
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    let b =
                        *self.mem_read_slice(addr, 1)?.first().ok_or(DeterministicWasiError::MemoryOutOfBounds {
                            addr,
                            len: 1,
                            memory_len: self.memory.len(),
                        })?;
                    self.push_val(WasmVal::I64(i64::from(b as i8)))?;
                }
                Instr::I64Load8U(m) => {
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    let b =
                        *self.mem_read_slice(addr, 1)?.first().ok_or(DeterministicWasiError::MemoryOutOfBounds {
                            addr,
                            len: 1,
                            memory_len: self.memory.len(),
                        })?;
                    self.push_val(WasmVal::I64(i64::from(b)))?;
                }
                Instr::I64Load16S(m) => {
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    let s = self.mem_read_slice(addr, 2)?;
                    let arr: [u8; 2] = s.try_into().map_err(|_| DeterministicWasiError::MemoryOutOfBounds {
                        addr,
                        len: 2,
                        memory_len: self.memory.len(),
                    })?;
                    self.push_val(WasmVal::I64(i64::from(i16::from_le_bytes(arr))))?;
                }
                Instr::I64Load16U(m) => {
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    let s = self.mem_read_slice(addr, 2)?;
                    let arr: [u8; 2] = s.try_into().map_err(|_| DeterministicWasiError::MemoryOutOfBounds {
                        addr,
                        len: 2,
                        memory_len: self.memory.len(),
                    })?;
                    self.push_val(WasmVal::I64(i64::from(u16::from_le_bytes(arr))))?;
                }
                Instr::I64Load32S(m) => {
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    let v = self.mem_read_u32_le(addr)? as i32;
                    self.push_val(WasmVal::I64(i64::from(v)))?;
                }
                Instr::I64Load32U(m) => {
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    let v = self.mem_read_u32_le(addr)?;
                    self.push_val(WasmVal::I64(i64::from(v)))?;
                }
                Instr::I32Store(m) => {
                    let val = self.pop_i32()? as u32;
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    self.mem_write_u32_le(addr, val)?;
                }
                Instr::I64Store(m) => {
                    let val = self.pop_i64()? as u64;
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    self.mem_write_u64_le(addr, val)?;
                }
                Instr::F32Store(m) => {
                    let bits = match self.pop_val()? {
                        WasmVal::F32(b) => b,
                        other => {
                            return Err(DeterministicWasiError::TypeMismatch {
                                expected: "f32",
                                actual: other.val_type().name(),
                            });
                        }
                    };
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    self.mem_write_u32_le(addr, bits)?;
                }
                Instr::F64Store(m) => {
                    let bits = match self.pop_val()? {
                        WasmVal::F64(b) => b,
                        other => {
                            return Err(DeterministicWasiError::TypeMismatch {
                                expected: "f64",
                                actual: other.val_type().name(),
                            });
                        }
                    };
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    self.mem_write_u64_le(addr, bits)?;
                }
                Instr::I32Store8(m) => {
                    let val = self.pop_i32()? as u8;
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    self.mem_write_slice(addr, &[val])?;
                }
                Instr::I32Store16(m) => {
                    let val = self.pop_i32()? as u16;
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    self.mem_write_slice(addr, &val.to_le_bytes())?;
                }
                Instr::I64Store8(m) => {
                    let val = self.pop_i64()? as u8;
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    self.mem_write_slice(addr, &[val])?;
                }
                Instr::I64Store16(m) => {
                    let val = self.pop_i64()? as u16;
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    self.mem_write_slice(addr, &val.to_le_bytes())?;
                }
                Instr::I64Store32(m) => {
                    let val = self.pop_i64()? as u32;
                    let addr = Self::effective_addr(self.pop_i32()?, m.offset);
                    self.mem_write_u32_le(addr, val)?;
                }
                Instr::MemorySize => {
                    if self.module.memory.is_none() {
                        return Err(DeterministicWasiError::MemoryNotDefined);
                    }
                    let pages = (self.memory.len() / WASM_PAGE_BYTES) as i32;
                    self.push_val(WasmVal::I32(pages))?;
                }
                Instr::MemoryGrow => {
                    if self.module.memory.is_none() {
                        return Err(DeterministicWasiError::MemoryNotDefined);
                    }
                    let delta = self.pop_i32()? as u32;
                    let old_pages = (self.memory.len() / WASM_PAGE_BYTES) as u32;
                    match old_pages.checked_add(delta) {
                        Some(new_pages) if new_pages <= self.memory_max_pages => {
                            let grow_fuel = u64::from(delta).saturating_mul(FUEL_PER_MEMORY_GROW_PAGE);
                            self.consume_fuel(grow_fuel)?;
                            let new_len = (new_pages as usize).saturating_mul(WASM_PAGE_BYTES);
                            self.memory.resize(new_len, 0);
                            self.push_val(WasmVal::I32(old_pages as i32))?;
                        }
                        _ => {
                            self.push_val(WasmVal::I32(-1))?;
                        }
                    }
                }
                Instr::I32Const(v) => self.push_val(WasmVal::I32(*v))?,
                Instr::I64Const(v) => self.push_val(WasmVal::I64(*v))?,
                Instr::F32Const(bits) => self.push_val(WasmVal::F32(*bits))?,
                Instr::F64Const(bits) => self.push_val(WasmVal::F64(*bits))?,
                Instr::I32Eqz => {
                    let a = self.pop_i32()?;
                    self.push_val(WasmVal::I32(i32::from(a == 0)))?;
                }
                Instr::I32Eq => {
                    let b = self.pop_i32()?;
                    let a = self.pop_i32()?;
                    self.push_val(WasmVal::I32(i32::from(a == b)))?;
                }
                Instr::I32Ne => {
                    let b = self.pop_i32()?;
                    let a = self.pop_i32()?;
                    self.push_val(WasmVal::I32(i32::from(a != b)))?;
                }
                Instr::I32LtS => {
                    let b = self.pop_i32()?;
                    let a = self.pop_i32()?;
                    self.push_val(WasmVal::I32(i32::from(a < b)))?;
                }
                Instr::I32LtU => {
                    let b = self.pop_i32()? as u32;
                    let a = self.pop_i32()? as u32;
                    self.push_val(WasmVal::I32(i32::from(a < b)))?;
                }
                Instr::I32GtS => {
                    let b = self.pop_i32()?;
                    let a = self.pop_i32()?;
                    self.push_val(WasmVal::I32(i32::from(a > b)))?;
                }
                Instr::I32GtU => {
                    let b = self.pop_i32()? as u32;
                    let a = self.pop_i32()? as u32;
                    self.push_val(WasmVal::I32(i32::from(a > b)))?;
                }
                Instr::I32LeS => {
                    let b = self.pop_i32()?;
                    let a = self.pop_i32()?;
                    self.push_val(WasmVal::I32(i32::from(a <= b)))?;
                }
                Instr::I32LeU => {
                    let b = self.pop_i32()? as u32;
                    let a = self.pop_i32()? as u32;
                    self.push_val(WasmVal::I32(i32::from(a <= b)))?;
                }
                Instr::I32GeS => {
                    let b = self.pop_i32()?;
                    let a = self.pop_i32()?;
                    self.push_val(WasmVal::I32(i32::from(a >= b)))?;
                }
                Instr::I32GeU => {
                    let b = self.pop_i32()? as u32;
                    let a = self.pop_i32()? as u32;
                    self.push_val(WasmVal::I32(i32::from(a >= b)))?;
                }
                Instr::I64Eqz => {
                    let a = self.pop_i64()?;
                    self.push_val(WasmVal::I32(i32::from(a == 0)))?;
                }
                Instr::I64Eq => {
                    let b = self.pop_i64()?;
                    let a = self.pop_i64()?;
                    self.push_val(WasmVal::I32(i32::from(a == b)))?;
                }
                Instr::I64Ne => {
                    let b = self.pop_i64()?;
                    let a = self.pop_i64()?;
                    self.push_val(WasmVal::I32(i32::from(a != b)))?;
                }
                Instr::I64LtS => {
                    let b = self.pop_i64()?;
                    let a = self.pop_i64()?;
                    self.push_val(WasmVal::I32(i32::from(a < b)))?;
                }
                Instr::I64LtU => {
                    let b = self.pop_i64()? as u64;
                    let a = self.pop_i64()? as u64;
                    self.push_val(WasmVal::I32(i32::from(a < b)))?;
                }
                Instr::I64GtS => {
                    let b = self.pop_i64()?;
                    let a = self.pop_i64()?;
                    self.push_val(WasmVal::I32(i32::from(a > b)))?;
                }
                Instr::I64GtU => {
                    let b = self.pop_i64()? as u64;
                    let a = self.pop_i64()? as u64;
                    self.push_val(WasmVal::I32(i32::from(a > b)))?;
                }
                Instr::I64LeS => {
                    let b = self.pop_i64()?;
                    let a = self.pop_i64()?;
                    self.push_val(WasmVal::I32(i32::from(a <= b)))?;
                }
                Instr::I64LeU => {
                    let b = self.pop_i64()? as u64;
                    let a = self.pop_i64()? as u64;
                    self.push_val(WasmVal::I32(i32::from(a <= b)))?;
                }
                Instr::I64GeS => {
                    let b = self.pop_i64()?;
                    let a = self.pop_i64()?;
                    self.push_val(WasmVal::I32(i32::from(a >= b)))?;
                }
                Instr::I64GeU => {
                    let b = self.pop_i64()? as u64;
                    let a = self.pop_i64()? as u64;
                    self.push_val(WasmVal::I32(i32::from(a >= b)))?;
                }
                Instr::F32Eq => {
                    let b = self.pop_f32()?;
                    let a = self.pop_f32()?;
                    self.push_val(WasmVal::I32(i32::from(a == b)))?;
                }
                Instr::F32Ne => {
                    let b = self.pop_f32()?;
                    let a = self.pop_f32()?;
                    self.push_val(WasmVal::I32(i32::from(a != b)))?;
                }
                Instr::F32Lt => {
                    let b = self.pop_f32()?;
                    let a = self.pop_f32()?;
                    self.push_val(WasmVal::I32(i32::from(a < b)))?;
                }
                Instr::F32Gt => {
                    let b = self.pop_f32()?;
                    let a = self.pop_f32()?;
                    self.push_val(WasmVal::I32(i32::from(a > b)))?;
                }
                Instr::F32Le => {
                    let b = self.pop_f32()?;
                    let a = self.pop_f32()?;
                    self.push_val(WasmVal::I32(i32::from(a <= b)))?;
                }
                Instr::F32Ge => {
                    let b = self.pop_f32()?;
                    let a = self.pop_f32()?;
                    self.push_val(WasmVal::I32(i32::from(a >= b)))?;
                }
                Instr::F64Eq => {
                    let b = self.pop_f64()?;
                    let a = self.pop_f64()?;
                    self.push_val(WasmVal::I32(i32::from(a == b)))?;
                }
                Instr::F64Ne => {
                    let b = self.pop_f64()?;
                    let a = self.pop_f64()?;
                    self.push_val(WasmVal::I32(i32::from(a != b)))?;
                }
                Instr::F64Lt => {
                    let b = self.pop_f64()?;
                    let a = self.pop_f64()?;
                    self.push_val(WasmVal::I32(i32::from(a < b)))?;
                }
                Instr::F64Gt => {
                    let b = self.pop_f64()?;
                    let a = self.pop_f64()?;
                    self.push_val(WasmVal::I32(i32::from(a > b)))?;
                }
                Instr::F64Le => {
                    let b = self.pop_f64()?;
                    let a = self.pop_f64()?;
                    self.push_val(WasmVal::I32(i32::from(a <= b)))?;
                }
                Instr::F64Ge => {
                    let b = self.pop_f64()?;
                    let a = self.pop_f64()?;
                    self.push_val(WasmVal::I32(i32::from(a >= b)))?;
                }
                Instr::I32Clz => {
                    let a = self.pop_i32()?;
                    self.push_val(WasmVal::I32(a.leading_zeros() as i32))?;
                }
                Instr::I32Ctz => {
                    let a = self.pop_i32()?;
                    self.push_val(WasmVal::I32(a.trailing_zeros() as i32))?;
                }
                Instr::I32Popcnt => {
                    let a = self.pop_i32()?;
                    self.push_val(WasmVal::I32(a.count_ones() as i32))?;
                }
                Instr::I32Add => {
                    let b = self.pop_i32()?;
                    let a = self.pop_i32()?;
                    self.push_val(WasmVal::I32(a.wrapping_add(b)))?;
                }
                Instr::I32Sub => {
                    let b = self.pop_i32()?;
                    let a = self.pop_i32()?;
                    self.push_val(WasmVal::I32(a.wrapping_sub(b)))?;
                }
                Instr::I32Mul => {
                    let b = self.pop_i32()?;
                    let a = self.pop_i32()?;
                    self.push_val(WasmVal::I32(a.wrapping_mul(b)))?;
                }
                Instr::I32DivS => {
                    let b = self.pop_i32()?;
                    let a = self.pop_i32()?;
                    if b == 0 {
                        return Err(DeterministicWasiError::IntegerDivideByZero);
                    }
                    if a == i32::MIN && b == -1 {
                        return Err(DeterministicWasiError::IntegerOverflow);
                    }
                    self.push_val(WasmVal::I32(a.wrapping_div(b)))?;
                }
                Instr::I32DivU => {
                    let b = self.pop_i32()? as u32;
                    let a = self.pop_i32()? as u32;
                    if b == 0 {
                        return Err(DeterministicWasiError::IntegerDivideByZero);
                    }
                    self.push_val(WasmVal::I32((a / b) as i32))?;
                }
                Instr::I32RemS => {
                    let b = self.pop_i32()?;
                    let a = self.pop_i32()?;
                    if b == 0 {
                        return Err(DeterministicWasiError::IntegerDivideByZero);
                    }
                    let res = if a == i32::MIN && b == -1 { 0 } else { a.wrapping_rem(b) };
                    self.push_val(WasmVal::I32(res))?;
                }
                Instr::I32RemU => {
                    let b = self.pop_i32()? as u32;
                    let a = self.pop_i32()? as u32;
                    if b == 0 {
                        return Err(DeterministicWasiError::IntegerDivideByZero);
                    }
                    self.push_val(WasmVal::I32((a % b) as i32))?;
                }
                Instr::I32And => {
                    let b = self.pop_i32()?;
                    let a = self.pop_i32()?;
                    self.push_val(WasmVal::I32(a & b))?;
                }
                Instr::I32Or => {
                    let b = self.pop_i32()?;
                    let a = self.pop_i32()?;
                    self.push_val(WasmVal::I32(a | b))?;
                }
                Instr::I32Xor => {
                    let b = self.pop_i32()?;
                    let a = self.pop_i32()?;
                    self.push_val(WasmVal::I32(a ^ b))?;
                }
                Instr::I32Shl => {
                    let b = self.pop_i32()? as u32;
                    let a = self.pop_i32()?;
                    self.push_val(WasmVal::I32(a.wrapping_shl(b & 31)))?;
                }
                Instr::I32ShrS => {
                    let b = self.pop_i32()? as u32;
                    let a = self.pop_i32()?;
                    self.push_val(WasmVal::I32(a.wrapping_shr(b & 31)))?;
                }
                Instr::I32ShrU => {
                    let b = self.pop_i32()? as u32;
                    let a = self.pop_i32()? as u32;
                    self.push_val(WasmVal::I32(a.wrapping_shr(b & 31) as i32))?;
                }
                Instr::I32Rotl => {
                    let b = self.pop_i32()? as u32;
                    let a = self.pop_i32()? as u32;
                    self.push_val(WasmVal::I32(a.rotate_left(b & 31) as i32))?;
                }
                Instr::I32Rotr => {
                    let b = self.pop_i32()? as u32;
                    let a = self.pop_i32()? as u32;
                    self.push_val(WasmVal::I32(a.rotate_right(b & 31) as i32))?;
                }
                Instr::I64Clz => {
                    let a = self.pop_i64()?;
                    self.push_val(WasmVal::I64(i64::from(a.leading_zeros())))?;
                }
                Instr::I64Ctz => {
                    let a = self.pop_i64()?;
                    self.push_val(WasmVal::I64(i64::from(a.trailing_zeros())))?;
                }
                Instr::I64Popcnt => {
                    let a = self.pop_i64()?;
                    self.push_val(WasmVal::I64(i64::from(a.count_ones())))?;
                }
                Instr::I64Add => {
                    let b = self.pop_i64()?;
                    let a = self.pop_i64()?;
                    self.push_val(WasmVal::I64(a.wrapping_add(b)))?;
                }
                Instr::I64Sub => {
                    let b = self.pop_i64()?;
                    let a = self.pop_i64()?;
                    self.push_val(WasmVal::I64(a.wrapping_sub(b)))?;
                }
                Instr::I64Mul => {
                    let b = self.pop_i64()?;
                    let a = self.pop_i64()?;
                    self.push_val(WasmVal::I64(a.wrapping_mul(b)))?;
                }
                Instr::I64DivS => {
                    let b = self.pop_i64()?;
                    let a = self.pop_i64()?;
                    if b == 0 {
                        return Err(DeterministicWasiError::IntegerDivideByZero);
                    }
                    if a == i64::MIN && b == -1 {
                        return Err(DeterministicWasiError::IntegerOverflow);
                    }
                    self.push_val(WasmVal::I64(a.wrapping_div(b)))?;
                }
                Instr::I64DivU => {
                    let b = self.pop_i64()? as u64;
                    let a = self.pop_i64()? as u64;
                    if b == 0 {
                        return Err(DeterministicWasiError::IntegerDivideByZero);
                    }
                    self.push_val(WasmVal::I64((a / b) as i64))?;
                }
                Instr::I64RemS => {
                    let b = self.pop_i64()?;
                    let a = self.pop_i64()?;
                    if b == 0 {
                        return Err(DeterministicWasiError::IntegerDivideByZero);
                    }
                    let res = if a == i64::MIN && b == -1 { 0 } else { a.wrapping_rem(b) };
                    self.push_val(WasmVal::I64(res))?;
                }
                Instr::I64RemU => {
                    let b = self.pop_i64()? as u64;
                    let a = self.pop_i64()? as u64;
                    if b == 0 {
                        return Err(DeterministicWasiError::IntegerDivideByZero);
                    }
                    self.push_val(WasmVal::I64((a % b) as i64))?;
                }
                Instr::I64And => {
                    let b = self.pop_i64()?;
                    let a = self.pop_i64()?;
                    self.push_val(WasmVal::I64(a & b))?;
                }
                Instr::I64Or => {
                    let b = self.pop_i64()?;
                    let a = self.pop_i64()?;
                    self.push_val(WasmVal::I64(a | b))?;
                }
                Instr::I64Xor => {
                    let b = self.pop_i64()?;
                    let a = self.pop_i64()?;
                    self.push_val(WasmVal::I64(a ^ b))?;
                }
                Instr::I64Shl => {
                    let b = self.pop_i64()? as u32;
                    let a = self.pop_i64()?;
                    self.push_val(WasmVal::I64(a.wrapping_shl(b & 63)))?;
                }
                Instr::I64ShrS => {
                    let b = self.pop_i64()? as u32;
                    let a = self.pop_i64()?;
                    self.push_val(WasmVal::I64(a.wrapping_shr(b & 63)))?;
                }
                Instr::I64ShrU => {
                    let b = self.pop_i64()? as u32;
                    let a = self.pop_i64()? as u64;
                    self.push_val(WasmVal::I64(a.wrapping_shr(b & 63) as i64))?;
                }
                Instr::I64Rotl => {
                    let b = self.pop_i64()? as u32;
                    let a = self.pop_i64()? as u64;
                    self.push_val(WasmVal::I64(a.rotate_left(b & 63) as i64))?;
                }
                Instr::I64Rotr => {
                    let b = self.pop_i64()? as u32;
                    let a = self.pop_i64()? as u64;
                    self.push_val(WasmVal::I64(a.rotate_right(b & 63) as i64))?;
                }
                // Floating-point operations: EVERY result passes through canonical NaN normalization.
                Instr::F32Abs => {
                    let a = self.pop_f32()?;
                    let v = self.norm_f32(a.abs());
                    self.push_val(v)?;
                }
                Instr::F32Neg => {
                    let a = self.pop_f32()?;
                    let v = self.norm_f32(-a);
                    self.push_val(v)?;
                }
                Instr::F32Ceil => {
                    let a = self.pop_f32()?;
                    let v = self.norm_f32(a.ceil());
                    self.push_val(v)?;
                }
                Instr::F32Floor => {
                    let a = self.pop_f32()?;
                    let v = self.norm_f32(a.floor());
                    self.push_val(v)?;
                }
                Instr::F32Trunc => {
                    let a = self.pop_f32()?;
                    let v = self.norm_f32(a.trunc());
                    self.push_val(v)?;
                }
                Instr::F32Nearest => {
                    let a = self.pop_f32()?;
                    let v = self.norm_f32(a.round_ties_even());
                    self.push_val(v)?;
                }
                Instr::F32Sqrt => {
                    let a = self.pop_f32()?;
                    let v = self.norm_f32(a.sqrt());
                    self.push_val(v)?;
                }
                Instr::F32Add => {
                    let b = self.pop_f32()?;
                    let a = self.pop_f32()?;
                    let v = self.norm_f32(a + b);
                    self.push_val(v)?;
                }
                Instr::F32Sub => {
                    let b = self.pop_f32()?;
                    let a = self.pop_f32()?;
                    let v = self.norm_f32(a - b);
                    self.push_val(v)?;
                }
                Instr::F32Mul => {
                    let b = self.pop_f32()?;
                    let a = self.pop_f32()?;
                    let v = self.norm_f32(a * b);
                    self.push_val(v)?;
                }
                Instr::F32Div => {
                    let b = self.pop_f32()?;
                    let a = self.pop_f32()?;
                    let v = self.norm_f32(a / b);
                    self.push_val(v)?;
                }
                Instr::F32Min => {
                    let b = self.pop_f32()?;
                    let a = self.pop_f32()?;
                    let v = self.norm_f32(wasm_f32_min(a, b));
                    self.push_val(v)?;
                }
                Instr::F32Max => {
                    let b = self.pop_f32()?;
                    let a = self.pop_f32()?;
                    let v = self.norm_f32(wasm_f32_max(a, b));
                    self.push_val(v)?;
                }
                Instr::F32Copysign => {
                    let b = self.pop_f32()?;
                    let a = self.pop_f32()?;
                    let v = self.norm_f32(a.copysign(b));
                    self.push_val(v)?;
                }
                Instr::F64Abs => {
                    let a = self.pop_f64()?;
                    let v = self.norm_f64(a.abs());
                    self.push_val(v)?;
                }
                Instr::F64Neg => {
                    let a = self.pop_f64()?;
                    let v = self.norm_f64(-a);
                    self.push_val(v)?;
                }
                Instr::F64Ceil => {
                    let a = self.pop_f64()?;
                    let v = self.norm_f64(a.ceil());
                    self.push_val(v)?;
                }
                Instr::F64Floor => {
                    let a = self.pop_f64()?;
                    let v = self.norm_f64(a.floor());
                    self.push_val(v)?;
                }
                Instr::F64Trunc => {
                    let a = self.pop_f64()?;
                    let v = self.norm_f64(a.trunc());
                    self.push_val(v)?;
                }
                Instr::F64Nearest => {
                    let a = self.pop_f64()?;
                    let v = self.norm_f64(a.round_ties_even());
                    self.push_val(v)?;
                }
                Instr::F64Sqrt => {
                    let a = self.pop_f64()?;
                    let v = self.norm_f64(a.sqrt());
                    self.push_val(v)?;
                }
                Instr::F64Add => {
                    let b = self.pop_f64()?;
                    let a = self.pop_f64()?;
                    let v = self.norm_f64(a + b);
                    self.push_val(v)?;
                }
                Instr::F64Sub => {
                    let b = self.pop_f64()?;
                    let a = self.pop_f64()?;
                    let v = self.norm_f64(a - b);
                    self.push_val(v)?;
                }
                Instr::F64Mul => {
                    let b = self.pop_f64()?;
                    let a = self.pop_f64()?;
                    let v = self.norm_f64(a * b);
                    self.push_val(v)?;
                }
                Instr::F64Div => {
                    let b = self.pop_f64()?;
                    let a = self.pop_f64()?;
                    let v = self.norm_f64(a / b);
                    self.push_val(v)?;
                }
                Instr::F64Min => {
                    let b = self.pop_f64()?;
                    let a = self.pop_f64()?;
                    let v = self.norm_f64(wasm_f64_min(a, b));
                    self.push_val(v)?;
                }
                Instr::F64Max => {
                    let b = self.pop_f64()?;
                    let a = self.pop_f64()?;
                    let v = self.norm_f64(wasm_f64_max(a, b));
                    self.push_val(v)?;
                }
                Instr::F64Copysign => {
                    let b = self.pop_f64()?;
                    let a = self.pop_f64()?;
                    let v = self.norm_f64(a.copysign(b));
                    self.push_val(v)?;
                }
                Instr::I32WrapI64 => {
                    let a = self.pop_i64()?;
                    self.push_val(WasmVal::I32(a as i32))?;
                }
                Instr::I32TruncF32S => {
                    let a = self.pop_f32()?;
                    if a.is_nan() || a.is_infinite() || !(-2_147_483_648.0_f32..2_147_483_648.0_f32).contains(&a) {
                        return Err(DeterministicWasiError::InvalidConversionToInteger);
                    }
                    self.push_val(WasmVal::I32(a.trunc() as i32))?;
                }
                Instr::I32TruncF32U => {
                    let a = self.pop_f32()?;
                    if a.is_nan() || a.is_infinite() || a <= -1.0_f32 || a >= 4_294_967_296.0_f32 {
                        return Err(DeterministicWasiError::InvalidConversionToInteger);
                    }
                    self.push_val(WasmVal::I32((a.trunc() as u32) as i32))?;
                }
                Instr::I32TruncF64S => {
                    let a = self.pop_f64()?;
                    if a.is_nan() || a.is_infinite() || a <= -2_147_483_649.0_f64 || a >= 2_147_483_648.0_f64 {
                        return Err(DeterministicWasiError::InvalidConversionToInteger);
                    }
                    self.push_val(WasmVal::I32(a.trunc() as i32))?;
                }
                Instr::I32TruncF64U => {
                    let a = self.pop_f64()?;
                    if a.is_nan() || a.is_infinite() || a <= -1.0_f64 || a >= 4_294_967_296.0_f64 {
                        return Err(DeterministicWasiError::InvalidConversionToInteger);
                    }
                    self.push_val(WasmVal::I32((a.trunc() as u32) as i32))?;
                }
                Instr::I64ExtendI32S => {
                    let a = self.pop_i32()?;
                    self.push_val(WasmVal::I64(i64::from(a)))?;
                }
                Instr::I64ExtendI32U => {
                    let a = self.pop_i32()? as u32;
                    self.push_val(WasmVal::I64(i64::from(a)))?;
                }
                Instr::I64TruncF32S => {
                    let a = self.pop_f32()?;
                    if a.is_nan()
                        || a.is_infinite()
                        || !(-9_223_372_036_854_775_808.0_f32..9_223_372_036_854_775_808.0_f32).contains(&a)
                    {
                        return Err(DeterministicWasiError::InvalidConversionToInteger);
                    }
                    self.push_val(WasmVal::I64(a.trunc() as i64))?;
                }
                Instr::I64TruncF32U => {
                    let a = self.pop_f32()?;
                    if a.is_nan() || a.is_infinite() || a <= -1.0_f32 || a >= 18_446_744_073_709_551_616.0_f32 {
                        return Err(DeterministicWasiError::InvalidConversionToInteger);
                    }
                    self.push_val(WasmVal::I64((a.trunc() as u64) as i64))?;
                }
                Instr::I64TruncF64S => {
                    let a = self.pop_f64()?;
                    if a.is_nan()
                        || a.is_infinite()
                        || !(-9_223_372_036_854_775_808.0_f64..9_223_372_036_854_775_808.0_f64).contains(&a)
                    {
                        return Err(DeterministicWasiError::InvalidConversionToInteger);
                    }
                    self.push_val(WasmVal::I64(a.trunc() as i64))?;
                }
                Instr::I64TruncF64U => {
                    let a = self.pop_f64()?;
                    if a.is_nan() || a.is_infinite() || a <= -1.0_f64 || a >= 18_446_744_073_709_551_616.0_f64 {
                        return Err(DeterministicWasiError::InvalidConversionToInteger);
                    }
                    self.push_val(WasmVal::I64((a.trunc() as u64) as i64))?;
                }
                Instr::F32ConvertI32S => {
                    let a = self.pop_i32()?;
                    let v = self.norm_f32(a as f32);
                    self.push_val(v)?;
                }
                Instr::F32ConvertI32U => {
                    let a = self.pop_i32()? as u32;
                    let v = self.norm_f32(a as f32);
                    self.push_val(v)?;
                }
                Instr::F32ConvertI64S => {
                    let a = self.pop_i64()?;
                    let v = self.norm_f32(a as f32);
                    self.push_val(v)?;
                }
                Instr::F32ConvertI64U => {
                    let a = self.pop_i64()? as u64;
                    let v = self.norm_f32(a as f32);
                    self.push_val(v)?;
                }
                Instr::F32DemoteF64 => {
                    let a = self.pop_f64()?;
                    let v = self.norm_f32(a as f32);
                    self.push_val(v)?;
                }
                Instr::F64ConvertI32S => {
                    let a = self.pop_i32()?;
                    let v = self.norm_f64(f64::from(a));
                    self.push_val(v)?;
                }
                Instr::F64ConvertI32U => {
                    let a = self.pop_i32()? as u32;
                    let v = self.norm_f64(f64::from(a));
                    self.push_val(v)?;
                }
                Instr::F64ConvertI64S => {
                    let a = self.pop_i64()?;
                    let v = self.norm_f64(a as f64);
                    self.push_val(v)?;
                }
                Instr::F64ConvertI64U => {
                    let a = self.pop_i64()? as u64;
                    let v = self.norm_f64(a as f64);
                    self.push_val(v)?;
                }
                Instr::F64PromoteF32 => {
                    let a = self.pop_f32()?;
                    let v = self.norm_f64(f64::from(a));
                    self.push_val(v)?;
                }
                Instr::I32ReinterpretF32 => match self.pop_val()? {
                    WasmVal::F32(bits) => self.push_val(WasmVal::I32(bits as i32))?,
                    other => {
                        return Err(DeterministicWasiError::TypeMismatch {
                            expected: "f32",
                            actual: other.val_type().name(),
                        });
                    }
                },
                Instr::I64ReinterpretF64 => match self.pop_val()? {
                    WasmVal::F64(bits) => self.push_val(WasmVal::I64(bits as i64))?,
                    other => {
                        return Err(DeterministicWasiError::TypeMismatch {
                            expected: "f64",
                            actual: other.val_type().name(),
                        });
                    }
                },
                Instr::F32ReinterpretI32 => {
                    let a = self.pop_i32()? as u32;
                    self.push_val(WasmVal::F32(a))?;
                }
                Instr::F64ReinterpretI64 => {
                    let a = self.pop_i64()? as u64;
                    self.push_val(WasmVal::F64(a))?;
                }
            }
        }
        Ok(())
    }
}

fn wasm_f32_min(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::from_bits(CANONICAL_F32_NAN_BITS)
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_negative() || b.is_sign_negative() {
            -0.0
        } else {
            0.0
        }
    } else if a < b {
        a
    } else {
        b
    }
}

fn wasm_f32_max(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::from_bits(CANONICAL_F32_NAN_BITS)
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_positive() || b.is_sign_positive() {
            0.0
        } else {
            -0.0
        }
    } else if a > b {
        a
    } else {
        b
    }
}

fn wasm_f64_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::from_bits(CANONICAL_F64_NAN_BITS)
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_negative() || b.is_sign_negative() {
            -0.0
        } else {
            0.0
        }
    } else if a < b {
        a
    } else {
        b
    }
}

fn wasm_f64_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::from_bits(CANONICAL_F64_NAN_BITS)
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_positive() || b.is_sign_positive() {
            0.0
        } else {
            -0.0
        }
    } else if a > b {
        a
    } else {
        b
    }
}

// ---------------------------------------------------------------------------
// Public Execution Entry Points & Cryptographic Sealing
// ---------------------------------------------------------------------------

/// Parses and executes a WebAssembly 1.0 + WASI-preview1 module inside the
/// deterministic runtime, minting a non-forgeable [`VerifiedWasiExecution`]
/// witness on success.
pub fn execute_deterministic_wasi(
    wasm_bytes: &[u8],
    entry_export: &str,
    args: &[WasmVal],
    config: &DeterministicWasiConfig,
) -> Result<VerifiedWasiExecution, DeterministicWasiError> {
    config.validate()?;
    let module = parse_wasm_module(wasm_bytes, config.max_memory_pages)?;
    execute_parsed_deterministic_wasi(&module, entry_export, args, config)
}

/// Convenience wrapper executing the canonical WASI `"_start"` export with no
/// arguments.
pub fn execute_deterministic_wasi_start(
    wasm_bytes: &[u8],
    config: &DeterministicWasiConfig,
) -> Result<VerifiedWasiExecution, DeterministicWasiError> {
    execute_deterministic_wasi(wasm_bytes, "_start", &[], config)
}

/// Executes a pre-parsed [`ParsedWasmModule`] inside the deterministic runtime
/// and mints a non-forgeable [`VerifiedWasiExecution`] witness.
pub fn execute_parsed_deterministic_wasi(
    module: &ParsedWasmModule,
    entry_export: &str,
    args: &[WasmVal],
    config: &DeterministicWasiConfig,
) -> Result<VerifiedWasiExecution, DeterministicWasiError> {
    config.validate()?;
    let entry_func_idx =
        *module.func_exports.get(entry_export).ok_or_else(|| DeterministicWasiError::ExportNotFound {
            name: entry_export.to_string(),
        })?;

    let vfs_digest = compute_vfs_digest(&config.vfs);
    let env_digest = compute_env_digest(&config.env);

    let mut state = RuntimeState::init(module, config, vfs_digest)?;

    if let Some(start_idx) = module.start_func {
        let _ = state.invoke_function(start_idx, &[])?;
    }

    let return_values = if state.exited.is_none() {
        state.invoke_function(entry_func_idx, args)?
    } else {
        Vec::new()
    };

    let exit_code = state.exited.unwrap_or(0);
    let module_blake3_hex = hex_encode(&module.module_blake3);
    let vfs_blake3_hex = hex_encode(&vfs_digest);
    let env_blake3_hex = hex_encode(&env_digest);
    let stdout_blake3_hex = blake3::hash(&state.stdout).to_hex().to_string();
    let stderr_blake3_hex = blake3::hash(&state.stderr).to_hex().to_string();
    let codegen_blake3_hex = blake3::hash(&state.codegen_output).to_hex().to_string();
    let memory_pages = (state.memory.len() / WASM_PAGE_BYTES) as u32;

    let transcript_blake3_hex = hash_transcript(&TranscriptHashInput {
        module_blake3_hex: &module_blake3_hex,
        vfs_blake3_hex: &vfs_blake3_hex,
        env_blake3_hex: &env_blake3_hex,
        entry_export,
        entropy_policy: config.entropy_policy,
        exit_code,
        return_values: &return_values,
        stdout_blake3_hex: &stdout_blake3_hex,
        stderr_blake3_hex: &stderr_blake3_hex,
        codegen_blake3_hex: &codegen_blake3_hex,
        fuel_consumed: state.fuel_consumed,
        nan_normalizations: state.nan_normalizations,
        host_calls: &state.host_calls,
    });

    let witness_digest_hex = compute_witness_digest(&WitnessDigestInput {
        schema: DETERMINISTIC_WASI_SCHEMA_V1,
        entry_export,
        module_blake3_hex: &module_blake3_hex,
        vfs_blake3_hex: &vfs_blake3_hex,
        env_blake3_hex: &env_blake3_hex,
        stdout_blake3_hex: &stdout_blake3_hex,
        stderr_blake3_hex: &stderr_blake3_hex,
        codegen_blake3_hex: &codegen_blake3_hex,
        transcript_blake3_hex: &transcript_blake3_hex,
    });

    Ok(VerifiedWasiExecution {
        schema: DETERMINISTIC_WASI_SCHEMA_V1,
        entry_export: entry_export.to_string(),
        module_blake3_hex,
        vfs_blake3_hex,
        env_blake3_hex,
        stdout: state.stdout,
        stderr: state.stderr,
        codegen_output: state.codegen_output,
        stdout_blake3_hex,
        stderr_blake3_hex,
        codegen_blake3_hex,
        transcript_blake3_hex,
        witness_digest_hex,
        return_values,
        exit_code,
        fuel_consumed: state.fuel_consumed,
        fuel_limit: config.fuel_limit,
        nan_normalizations: state.nan_normalizations,
        host_calls: state.host_calls,
        entropy_policy: config.entropy_policy,
        memory_pages,
    })
}

fn domain_blake3(domain: &[u8], payload: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(domain);
    h.update(&(payload.len() as u64).to_le_bytes());
    h.update(payload);
    *h.finalize().as_bytes()
}

fn compute_vfs_digest(vfs: &BTreeMap<String, Vec<u8>>) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(VFS_DIGEST_DOMAIN);
    h.update(&(vfs.len() as u64).to_le_bytes());
    for (path, bytes) in vfs {
        h.update(&(path.len() as u64).to_le_bytes());
        h.update(path.as_bytes());
        h.update(&(bytes.len() as u64).to_le_bytes());
        h.update(bytes);
    }
    *h.finalize().as_bytes()
}

fn compute_env_digest(env: &BTreeMap<String, String>) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(ENV_DIGEST_DOMAIN);
    h.update(&(env.len() as u64).to_le_bytes());
    for (k, v) in env {
        h.update(&(k.len() as u64).to_le_bytes());
        h.update(k.as_bytes());
        h.update(&(v.len() as u64).to_le_bytes());
        h.update(v.as_bytes());
    }
    *h.finalize().as_bytes()
}

struct TranscriptHashInput<'a> {
    module_blake3_hex: &'a str,
    vfs_blake3_hex: &'a str,
    env_blake3_hex: &'a str,
    entry_export: &'a str,
    entropy_policy: WasiEntropyPolicy,
    exit_code: u32,
    return_values: &'a [WasmVal],
    stdout_blake3_hex: &'a str,
    stderr_blake3_hex: &'a str,
    codegen_blake3_hex: &'a str,
    fuel_consumed: u64,
    nan_normalizations: u64,
    host_calls: &'a [WasiHostTranscriptEntry],
}

fn hash_transcript(input: &TranscriptHashInput<'_>) -> String {
    let mut h = blake3::Hasher::new();
    h.update(TRANSCRIPT_DOMAIN);
    hash_len_str(&mut h, input.module_blake3_hex);
    hash_len_str(&mut h, input.vfs_blake3_hex);
    hash_len_str(&mut h, input.env_blake3_hex);
    hash_len_str(&mut h, input.entry_export);
    hash_len_str(&mut h, input.entropy_policy.tag());
    h.update(&input.exit_code.to_le_bytes());
    h.update(&(input.return_values.len() as u64).to_le_bytes());
    for val in input.return_values {
        match *val {
            WasmVal::I32(v) => {
                h.update(&[0x7f]);
                h.update(&v.to_le_bytes());
            }
            WasmVal::I64(v) => {
                h.update(&[0x7e]);
                h.update(&v.to_le_bytes());
            }
            WasmVal::F32(b) => {
                h.update(&[0x7d]);
                h.update(&b.to_le_bytes());
            }
            WasmVal::F64(b) => {
                h.update(&[0x7c]);
                h.update(&b.to_le_bytes());
            }
        }
    }
    hash_len_str(&mut h, input.stdout_blake3_hex);
    hash_len_str(&mut h, input.stderr_blake3_hex);
    hash_len_str(&mut h, input.codegen_blake3_hex);
    h.update(&input.fuel_consumed.to_le_bytes());
    h.update(&input.nan_normalizations.to_le_bytes());
    h.update(&(input.host_calls.len() as u64).to_le_bytes());
    for entry in input.host_calls {
        match entry {
            WasiHostTranscriptEntry::FdWrite {
                fd,
                bytes_written,
                data_blake3_hex,
            } => {
                h.update(&[1]);
                h.update(&fd.to_le_bytes());
                h.update(&bytes_written.to_le_bytes());
                hash_len_str(&mut h, data_blake3_hex);
            }
            WasiHostTranscriptEntry::ClockTimeGet { clock_id, timestamp_ns } => {
                h.update(&[2]);
                h.update(&clock_id.to_le_bytes());
                h.update(&timestamp_ns.to_le_bytes());
            }
            WasiHostTranscriptEntry::RandomGet {
                len,
                counter,
                bytes_blake3_hex,
            } => {
                h.update(&[3]);
                h.update(&len.to_le_bytes());
                h.update(&counter.to_le_bytes());
                hash_len_str(&mut h, bytes_blake3_hex);
            }
            WasiHostTranscriptEntry::EnvironSizesGet { count, buf_size } => {
                h.update(&[4]);
                h.update(&count.to_le_bytes());
                h.update(&buf_size.to_le_bytes());
            }
            WasiHostTranscriptEntry::EnvironGet { count, buf_size } => {
                h.update(&[5]);
                h.update(&count.to_le_bytes());
                h.update(&buf_size.to_le_bytes());
            }
            WasiHostTranscriptEntry::MantleVfsRead {
                path,
                found,
                bytes_read,
            } => {
                h.update(&[6]);
                hash_len_str(&mut h, path);
                h.update(&[u8::from(*found)]);
                h.update(&bytes_read.to_le_bytes());
            }
            WasiHostTranscriptEntry::ProcExit { exit_code } => {
                h.update(&[7]);
                h.update(&exit_code.to_le_bytes());
            }
        }
    }
    h.finalize().to_hex().to_string()
}

struct WitnessDigestInput<'a> {
    schema: &'a str,
    entry_export: &'a str,
    module_blake3_hex: &'a str,
    vfs_blake3_hex: &'a str,
    env_blake3_hex: &'a str,
    stdout_blake3_hex: &'a str,
    stderr_blake3_hex: &'a str,
    codegen_blake3_hex: &'a str,
    transcript_blake3_hex: &'a str,
}

fn compute_witness_digest(input: &WitnessDigestInput<'_>) -> String {
    let mut h = blake3::Hasher::new();
    h.update(WITNESS_DOMAIN);
    hash_len_str(&mut h, input.schema);
    hash_len_str(&mut h, input.entry_export);
    hash_len_str(&mut h, input.module_blake3_hex);
    hash_len_str(&mut h, input.vfs_blake3_hex);
    hash_len_str(&mut h, input.env_blake3_hex);
    hash_len_str(&mut h, input.stdout_blake3_hex);
    hash_len_str(&mut h, input.stderr_blake3_hex);
    hash_len_str(&mut h, input.codegen_blake3_hex);
    hash_len_str(&mut h, input.transcript_blake3_hex);
    h.finalize().to_hex().to_string()
}

fn hash_len_str(h: &mut blake3::Hasher, s: &str) {
    h.update(&(s.len() as u64).to_le_bytes());
    h.update(s.as_bytes());
}

fn hex_encode(bytes: &[u8]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(LUT[(b >> 4) as usize]));
        out.push(char::from(LUT[(b & 0x0f) as usize]));
    }
    out
}
