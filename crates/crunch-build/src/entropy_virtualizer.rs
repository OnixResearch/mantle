#![forbid(unsafe_code)]
//! Pure-Rust Kernel Syscall Entropy Virtualization, Classic Seccomp-BPF Policy
//! Compiler, Static BPF VM Verifier, and Linear Sandbox Witness
//! (`mantle.entropy-virtualizer.v1`).
//!
//! Ambient host builds leak nondeterminism through wall clocks, hostnames,
//! locales, CPU topology (`/proc/cpuinfo`), kernel CSPRNG (`getrandom`), and
//! ambient networking. This module compiles architecture-checked Linux
//! Classic BPF (`sock_filter`) seccomp policies for `x86_64` and `aarch64`,
//! symbolically executes every syscall number through a pure-Rust BPF VM
//! evaluator to prove zero bypass paths, synthesizes deterministic virtual
//! `/proc/cpuinfo` and BLAKE3 seeded entropy streams, and seals the validated
//! sandbox configuration in the linear, non-forgeable [`VerifiedEntropySandbox`]
//! witness.
//!
//! # Unforgeability Invariants (`VerifiedEntropySandbox`)
//!
//! 1. Direct struct-literal forgery is rejected (all fields are private):
//! ```compile_fail
//! use std::collections::BTreeMap;
//! use crunch_build::entropy_virtualizer::{
//!     EntropySandboxConfig, EntropyVirtualizationMode, SeccompTargetArch,
//!     VerifiedEntropySandbox, compile_seccomp_entropy_bpf, verify_seccomp_bpf_program,
//! };
//!
//! let config = EntropySandboxConfig::canonical_for_derivation(
//!     EntropyVirtualizationMode::StrictPure,
//!     SeccompTargetArch::X86_64,
//!     "aa".repeat(32),
//!     4,
//! )
//! .unwrap();
//! let bpf = compile_seccomp_entropy_bpf(SeccompTargetArch::X86_64, EntropyVirtualizationMode::StrictPure);
//! let report = verify_seccomp_bpf_program(
//!     &bpf.instructions,
//!     SeccompTargetArch::X86_64,
//!     EntropyVirtualizationMode::StrictPure,
//! )
//! .unwrap();
//! let _forged = VerifiedEntropySandbox {
//!     schema: "mantle.entropy-virtualizer.v1".to_string(),
//!     config,
//!     deterministic_env: BTreeMap::new(),
//!     synthetic_proc_cpuinfo: String::new(),
//!     bpf_policy: bpf,
//!     bpf_verification: report,
//!     witness_digest_hex: "00".repeat(32),
//! };
//! ```
//!
//! 2. `Default` construction is rejected:
//! ```compile_fail
//! use crunch_build::entropy_virtualizer::VerifiedEntropySandbox;
//! let _forged = VerifiedEntropySandbox::default();
//! ```
//!
//! 3. Linear ownership: `Clone` is not implemented:
//! ```compile_fail
//! use crunch_build::entropy_virtualizer::VerifiedEntropySandbox;
//! fn require_clone<T: Clone>() {}
//! require_clone::<VerifiedEntropySandbox>();
//! ```
//!
//! 4. Linear ownership: `Copy` is not implemented:
//! ```compile_fail
//! use crunch_build::entropy_virtualizer::VerifiedEntropySandbox;
//! fn require_copy<T: Copy>() {}
//! require_copy::<VerifiedEntropySandbox>();
//! ```
//!
//! 5. Deserialization forgery is rejected (`serde::Deserialize` is not implemented):
//! ```compile_fail
//! use crunch_build::entropy_virtualizer::VerifiedEntropySandbox;
//! let _forged: VerifiedEntropySandbox = serde_json::from_str("{}").unwrap();
//! ```
//!
//! 6. No raw `pub fn new` constructor exists:
//! ```compile_fail
//! use crunch_build::entropy_virtualizer::VerifiedEntropySandbox;
//! let _forged = VerifiedEntropySandbox::new();
//! ```

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;

use serde::Deserialize;
use serde::Serialize;

/// Canonical schema identifier for Mantle's syscall & entropy virtualization engine.
pub const ENTROPY_VIRTUALIZER_SCHEMA_V1: &str = "mantle.entropy-virtualizer.v1";

/// Domain-separation prefix for deterministic BLAKE3 PRNG byte streams.
pub const ENTROPY_PRNG_DOMAIN: &[u8] = b"mantle.entropy-virtualizer.prng.v1";

/// Domain-separation prefix for compiled Classic BPF program digests.
pub const ENTROPY_POLICY_BPF_DOMAIN: &[u8] = b"mantle.entropy-virtualizer.seccomp-bpf.v1";

/// Domain-separation prefix for sealed [`VerifiedEntropySandbox`] witness digests.
pub const ENTROPY_WITNESS_DOMAIN: &[u8] = b"mantle.entropy-virtualizer.witness.v1";

/// Canonical pinned `SOURCE_DATE_EPOCH` value (1970-01-01T00:00:00Z).
pub const DEFAULT_SOURCE_DATE_EPOCH: u64 = 0;

/// Canonical pinned timezone identifier.
pub const DEFAULT_TZ: &str = "UTC";

/// Canonical pinned POSIX locale identifier.
pub const DEFAULT_LC_ALL: &str = "C";

/// Canonical virtual UTS hostname inside the hermetic sandbox.
pub const DEFAULT_VIRTUAL_HOSTNAME: &str = "mantle-build";

/// Canonical virtual `uname` identity string inside the hermetic sandbox.
pub const DEFAULT_VIRTUAL_UNAME: &str = "Linux 6.0.0 mantle-hermetic";

/// Canonical virtual user inside the hermetic sandbox.
pub const DEFAULT_VIRTUAL_USER: &str = "mantle";

/// Canonical virtual home directory inside the hermetic sandbox.
pub const DEFAULT_VIRTUAL_HOME: &str = "/build";

/// Default deterministic virtual CPU count exposed to sandboxed builds.
pub const DEFAULT_VIRTUAL_CPU_COUNT: u16 = 4;

/// Maximum virtual CPU count supported by deterministic topology synthesis.
pub const MAX_VIRTUAL_CPU_COUNT: u16 = 256;

/// Linux kernel Classic BPF instruction ceiling (`BPF_MAXINSNS`).
pub const MAX_SECCOMP_BPF_INSTRUCTIONS: usize = 4_096;

/// Maximum PRNG byte stream length per deterministic derivation request (1 MiB).
pub const MAX_PRNG_STREAM_BYTES: usize = 1024 * 1024;

/// Maximum byte length of configuration labels (hostname, uname, domain, etc.).
pub const MAX_LABEL_BYTES: usize = 128;

/// Upper bound of exhaustive syscall sweep in the static BPF VM verifier.
pub const MAX_AUDIT_SYSCALL_NR: u32 = 512;

/// Linux `AUDIT_ARCH_X86_64` (`EM_X86_64 | __AUDIT_ARCH_64BIT | __AUDIT_ARCH_LE`).
pub const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;

/// Linux `AUDIT_ARCH_AARCH64` (`EM_AARCH64 | __AUDIT_ARCH_64BIT | __AUDIT_ARCH_LE`).
pub const AUDIT_ARCH_AARCH64: u32 = 0xC000_00B7;

/// Linux `AUDIT_ARCH_I386` (used for cross-architecture rejection proofs).
pub const AUDIT_ARCH_I386: u32 = 0x4000_0003;

/// Linux x86_64 x32 ABI syscall bit (`__X32_SYSCALL_BIT`).
pub const LINUX_X32_SYSCALL_BIT: u32 = 0x4000_0000;

/// Linux `BPF_LD | BPF_W | BPF_ABS` opcode (`0x20`).
pub const BPF_LD_W_ABS: u16 = 0x20;

/// Linux `BPF_JMP | BPF_JEQ | BPF_K` opcode (`0x15`).
pub const BPF_JMP_JEQ_K: u16 = 0x15;

/// Linux `BPF_JMP | BPF_JGE | BPF_K` opcode (`0x35`).
pub const BPF_JMP_JGE_K: u16 = 0x35;

/// Linux `BPF_JMP | BPF_JA` unconditional jump opcode (`0x05`).
pub const BPF_JMP_JA: u16 = 0x05;

/// Linux `BPF_RET | BPF_K` return-immediate opcode (`0x06`).
pub const BPF_RET_K: u16 = 0x06;

/// Byte offset of `nr` in Linux `struct seccomp_data`.
pub const SECCOMP_DATA_NR_OFFSET: u32 = 0;

/// Byte offset of `arch` in Linux `struct seccomp_data`.
pub const SECCOMP_DATA_ARCH_OFFSET: u32 = 4;

/// Byte offset of `instruction_pointer` in Linux `struct seccomp_data`.
pub const SECCOMP_DATA_IP_OFFSET: u32 = 8;

/// Byte offset of `args[0]` in Linux `struct seccomp_data`.
pub const SECCOMP_DATA_ARGS_OFFSET: u32 = 16;

/// Total size in bytes of Linux `struct seccomp_data`.
pub const SECCOMP_DATA_SIZE: u32 = 64;

/// Linux `SECCOMP_RET_KILL_PROCESS` action.
pub const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;

/// Linux `SECCOMP_RET_KILL_THREAD` action.
pub const SECCOMP_RET_KILL_THREAD: u32 = 0x0000_0000;

/// Linux `SECCOMP_RET_ERRNO` action mask.
pub const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;

/// Linux `SECCOMP_RET_USER_NOTIF` supervisor-virtualization trap action.
pub const SECCOMP_RET_USER_NOTIF: u32 = 0x7fc0_0000;

/// Linux `SECCOMP_RET_ALLOW` allow action.
pub const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;

/// Linux `EPERM` errno value (`1`).
pub const LINUX_EPERM: u16 = 1;

const FIELD_SEPARATOR: u8 = 0;
const BLAKE3_HEX_LEN: usize = 64;

/// Construct a Linux `SECCOMP_RET_ERRNO | errno` return action.
pub const fn seccomp_ret_errno(errno: u16) -> u32 {
    SECCOMP_RET_ERRNO | (errno as u32)
}

/// Canonical Linux `x86_64` syscall numbers (`arch/x86/entry/syscalls/syscall_64.tbl`).
pub mod x86_64_syscalls {
    pub const READ: u32 = 0;
    pub const WRITE: u32 = 1;
    pub const CLOSE: u32 = 3;
    pub const FSTAT: u32 = 5;
    pub const MMAP: u32 = 9;
    pub const MPROTECT: u32 = 10;
    pub const MUNMAP: u32 = 11;
    pub const BRK: u32 = 12;
    pub const SOCKET: u32 = 41;
    pub const CONNECT: u32 = 42;
    pub const ACCEPT: u32 = 43;
    pub const SENDTO: u32 = 44;
    pub const BIND: u32 = 49;
    pub const LISTEN: u32 = 50;
    pub const SETTIMEOFDAY: u32 = 164;
    pub const SETHOSTNAME: u32 = 170;
    pub const SETDOMAINNAME: u32 = 171;
    pub const CLOCK_SETTIME: u32 = 227;
    pub const EXIT_GROUP: u32 = 231;
    pub const OPENAT: u32 = 257;
    pub const ACCEPT4: u32 = 288;
    pub const GETRANDOM: u32 = 318;
}

/// Canonical Linux `aarch64` syscall numbers (`include/uapi/asm-generic/unistd.h`).
pub mod aarch64_syscalls {
    pub const OPENAT: u32 = 56;
    pub const CLOSE: u32 = 57;
    pub const READ: u32 = 63;
    pub const WRITE: u32 = 64;
    pub const FSTAT: u32 = 80;
    pub const EXIT_GROUP: u32 = 94;
    pub const CLOCK_SETTIME: u32 = 112;
    pub const SETHOSTNAME: u32 = 161;
    pub const SETDOMAINNAME: u32 = 162;
    pub const SETTIMEOFDAY: u32 = 170;
    pub const SOCKET: u32 = 198;
    pub const BIND: u32 = 200;
    pub const LISTEN: u32 = 201;
    pub const ACCEPT: u32 = 202;
    pub const CONNECT: u32 = 203;
    pub const SENDTO: u32 = 206;
    pub const BRK: u32 = 214;
    pub const MUNMAP: u32 = 215;
    pub const MMAP: u32 = 222;
    pub const MPROTECT: u32 = 226;
    pub const ACCEPT4: u32 = 242;
    pub const GETRANDOM: u32 = 278;
}

/// Entropy and syscall virtualization policy mode.
#[derive(Debug)]
#[derive(Clone)]
#[derive(Copy)]
#[derive(PartialEq)]
#[derive(Eq)]
#[derive(PartialOrd)]
#[derive(Ord)]
#[derive(Hash)]
#[derive(Serialize)]
#[derive(Deserialize)]
pub enum EntropyVirtualizationMode {
    /// Strict pure build mode: blocks `getrandom`, clock mutations, host identity
    /// mutations, and network syscalls with `SECCOMP_RET_ERRNO(EPERM)` and forbids
    /// synthetic PRNG derivation.
    StrictPure,
    /// Seeded deterministic mode: traps `getrandom` and clock mutation syscalls to
    /// `SECCOMP_RET_USER_NOTIF` for deterministic supervisor virtualization backed by
    /// `BLAKE3(derivation_digest || domain || counter)`, while still blocking network
    /// and host-identity mutation syscalls with `SECCOMP_RET_ERRNO(EPERM)`.
    SeededDeterministic,
}

impl EntropyVirtualizationMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StrictPure => "strict-pure",
            Self::SeededDeterministic => "seeded-deterministic",
        }
    }
}

impl fmt::Display for EntropyVirtualizationMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Supported Linux seccomp-BPF target architectures.
#[derive(Debug)]
#[derive(Clone)]
#[derive(Copy)]
#[derive(PartialEq)]
#[derive(Eq)]
#[derive(PartialOrd)]
#[derive(Ord)]
#[derive(Hash)]
#[derive(Serialize)]
#[derive(Deserialize)]
pub enum SeccompTargetArch {
    X86_64,
    Aarch64,
}

impl SeccompTargetArch {
    pub const fn audit_arch(self) -> u32 {
        match self {
            Self::X86_64 => AUDIT_ARCH_X86_64,
            Self::Aarch64 => AUDIT_ARCH_AARCH64,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }

    pub const fn alternate_arch(self) -> Self {
        match self {
            Self::X86_64 => Self::Aarch64,
            Self::Aarch64 => Self::X86_64,
        }
    }

    pub const fn current_host() -> Option<Self> {
        #[cfg(target_arch = "x86_64")]
        {
            Some(Self::X86_64)
        }
        #[cfg(target_arch = "aarch64")]
        {
            Some(Self::Aarch64)
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            None
        }
    }
}

impl fmt::Display for SeccompTargetArch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Security classification for an intercepted Linux syscall.
#[derive(Debug)]
#[derive(Clone)]
#[derive(Copy)]
#[derive(PartialEq)]
#[derive(Eq)]
#[derive(PartialOrd)]
#[derive(Ord)]
#[derive(Hash)]
#[derive(Serialize)]
#[derive(Deserialize)]
pub enum SyscallPolicyClass {
    EntropySource,
    ClockMutation,
    NetworkAccess,
    HostIdentityMutation,
}

/// Policy rule mapping one target syscall number to its required seccomp-BPF action.
#[derive(Debug)]
#[derive(Clone)]
#[derive(PartialEq)]
#[derive(Eq)]
#[derive(Serialize)]
#[derive(Deserialize)]
pub struct SyscallPolicyRule {
    pub nr: u32,
    pub name: String,
    pub class: SyscallPolicyClass,
    pub action: u32,
}

/// Linux ABI-compatible Classic BPF instruction (`struct sock_filter`).
#[repr(C)]
#[derive(Debug)]
#[derive(Clone)]
#[derive(Copy)]
#[derive(PartialEq)]
#[derive(Eq)]
#[derive(Serialize)]
#[derive(Deserialize)]
pub struct SockFilter {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

impl SockFilter {
    pub const fn stmt(code: u16, k: u32) -> Self {
        Self { code, jt: 0, jf: 0, k }
    }

    pub const fn jump(code: u16, k: u32, jt: u8, jf: u8) -> Self {
        Self { code, jt, jf, k }
    }
}

/// Input frame evaluated by the Classic seccomp-BPF VM (`struct seccomp_data`).
#[derive(Debug)]
#[derive(Clone)]
#[derive(Copy)]
#[derive(PartialEq)]
#[derive(Eq)]
pub struct SeccompData {
    pub nr: u32,
    pub arch: u32,
    pub instruction_pointer: u64,
    pub args: [u64; 6],
}

impl SeccompData {
    pub const fn for_syscall(arch: u32, nr: u32) -> Self {
        Self {
            nr,
            arch,
            instruction_pointer: 0x0000_5555_5555_4000,
            args: [0; 6],
        }
    }

    fn load_u32_at_offset(&self, offset: u32) -> Result<u32, EntropyVirtualizerError> {
        if offset >= SECCOMP_DATA_SIZE || !offset.is_multiple_of(4) {
            return Err(EntropyVirtualizerError::InvalidBpfLoadOffset { offset });
        }
        let val = match offset {
            SECCOMP_DATA_NR_OFFSET => self.nr,
            SECCOMP_DATA_ARCH_OFFSET => self.arch,
            SECCOMP_DATA_IP_OFFSET => (self.instruction_pointer & 0xffff_ffff) as u32,
            12 => (self.instruction_pointer >> 32) as u32,
            16..=60 => {
                let rel = (offset - SECCOMP_DATA_ARGS_OFFSET) as usize;
                let arg_idx = rel / 8;
                let hi = (rel % 8) == 4;
                if hi {
                    (self.args[arg_idx] >> 32) as u32
                } else {
                    (self.args[arg_idx] & 0xffff_ffff) as u32
                }
            }
            _ => return Err(EntropyVirtualizerError::InvalidBpfLoadOffset { offset }),
        };
        Ok(val)
    }
}

/// Execution trace produced by [`eval_seccomp_bpf_vm`].
#[derive(Debug)]
#[derive(Clone)]
#[derive(Copy)]
#[derive(PartialEq)]
#[derive(Eq)]
pub struct SeccompVmTrace {
    pub action: u32,
    pub instructions_executed: usize,
    pub terminal_pc: usize,
}

/// Compiled Classic seccomp-BPF program paired with its policy rules and digest.
#[derive(Debug)]
#[derive(Clone)]
#[derive(PartialEq)]
#[derive(Eq)]
#[derive(Serialize)]
#[derive(Deserialize)]
pub struct CompiledSeccompBpfPolicy {
    pub schema: String,
    pub arch: SeccompTargetArch,
    pub mode: EntropyVirtualizationMode,
    pub instructions: Vec<SockFilter>,
    pub rules: Vec<SyscallPolicyRule>,
    pub program_digest_hex: String,
}

/// Static verification report produced by symbolically executing a Classic BPF
/// program across every syscall number and wrong-architecture probe.
#[derive(Debug)]
#[derive(Clone)]
#[derive(PartialEq)]
#[derive(Eq)]
#[derive(Serialize)]
#[derive(Deserialize)]
pub struct SeccompBpfVerificationReport {
    pub arch: SeccompTargetArch,
    pub mode: EntropyVirtualizationMode,
    pub instruction_count: usize,
    pub max_audit_syscall_nr: u32,
    pub total_syscalls_verified: usize,
    pub blocked_syscalls_verified: usize,
    pub virtualized_syscalls_verified: usize,
    pub allowed_syscalls_verified: usize,
    pub wrong_arch_probes_killed: usize,
    pub x32_abi_probes_killed: usize,
    pub bypass_count: usize,
    pub program_digest_hex: String,
}

/// Configuration for deterministic syscall & entropy virtualization.
#[derive(Debug)]
#[derive(Clone)]
#[derive(PartialEq)]
#[derive(Eq)]
#[derive(Serialize)]
#[derive(Deserialize)]
pub struct EntropySandboxConfig {
    pub mode: EntropyVirtualizationMode,
    pub target_arch: SeccompTargetArch,
    pub derivation_digest_hex: String,
    pub source_date_epoch: u64,
    pub tz: String,
    pub lc_all: String,
    pub virtual_hostname: String,
    pub virtual_uname: String,
    pub virtual_user: String,
    pub virtual_home: String,
    pub virtual_cpu_count: u16,
    pub cpu_topology_mask_hex: String,
}

impl EntropySandboxConfig {
    /// Construct a canonical pinned sandbox configuration bound to a 64-hex
    /// BLAKE3 derivation digest.
    pub fn canonical_for_derivation(
        mode: EntropyVirtualizationMode,
        target_arch: SeccompTargetArch,
        derivation_digest_hex: impl Into<String>,
        virtual_cpu_count: u16,
    ) -> Result<Self, EntropyVirtualizerError> {
        let derivation_digest_hex = derivation_digest_hex.into();
        validate_blake3_hex(&derivation_digest_hex)?;
        let cpu_topology_mask_hex = format_cpu_topology_mask(virtual_cpu_count)?;
        Ok(Self {
            mode,
            target_arch,
            derivation_digest_hex,
            source_date_epoch: DEFAULT_SOURCE_DATE_EPOCH,
            tz: DEFAULT_TZ.to_string(),
            lc_all: DEFAULT_LC_ALL.to_string(),
            virtual_hostname: DEFAULT_VIRTUAL_HOSTNAME.to_string(),
            virtual_uname: DEFAULT_VIRTUAL_UNAME.to_string(),
            virtual_user: DEFAULT_VIRTUAL_USER.to_string(),
            virtual_home: DEFAULT_VIRTUAL_HOME.to_string(),
            virtual_cpu_count,
            cpu_topology_mask_hex,
        })
    }
}

/// Fail-closed error type for entropy virtualization, BPF compilation/verification,
/// and sandbox witness minting.
#[derive(Debug)]
#[derive(Clone)]
#[derive(PartialEq)]
#[derive(Eq)]
pub enum EntropyVirtualizerError {
    InvalidDerivationDigest {
        value: String,
    },
    InvalidVirtualCpuCount {
        count: u16,
        max: u16,
    },
    CpuTopologyMaskMismatch {
        expected: String,
        actual: String,
    },
    InvalidConfigField {
        field: &'static str,
        reason: &'static str,
    },
    EntropyDisabledInStrictPureMode,
    PrngStreamTooLarge {
        requested: usize,
        max: usize,
    },
    InvalidBpfProgramLength {
        len: usize,
        max: usize,
    },
    InvalidBpfOpcode {
        pc: usize,
        opcode: u16,
    },
    InvalidBpfLoadOffset {
        offset: u32,
    },
    InvalidBpfJumpTarget {
        pc: usize,
        target: usize,
        program_len: usize,
    },
    UninitializedAccumulator {
        pc: usize,
    },
    MissingTerminalReturn {
        last_opcode: u16,
    },
    BpfStepLimitExceeded {
        limit: usize,
    },
    WrongArchBypass {
        probe_arch: u32,
        syscall_nr: u32,
        returned_action: u32,
    },
    X32AbiBypass {
        syscall_nr: u32,
        returned_action: u32,
    },
    SyscallPolicyBypass {
        syscall_nr: u32,
        expected_action: u32,
        actual_action: u32,
    },
}

impl fmt::Display for EntropyVirtualizerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDerivationDigest { value } => {
                write!(f, "derivation digest must be 64 lowercase hex chars, got `{value}`")
            }
            Self::InvalidVirtualCpuCount { count, max } => {
                write!(f, "virtual_cpu_count must be in 1..={max}, got {count}")
            }
            Self::CpuTopologyMaskMismatch { expected, actual } => {
                write!(f, "cpu_topology_mask_hex mismatch: expected `{expected}`, got `{actual}`")
            }
            Self::InvalidConfigField { field, reason } => {
                write!(f, "invalid sandbox config field `{field}`: {reason}")
            }
            Self::EntropyDisabledInStrictPureMode => {
                write!(f, "synthetic entropy derivation is forbidden in StrictPure mode")
            }
            Self::PrngStreamTooLarge { requested, max } => {
                write!(f, "PRNG stream request {requested} exceeds max {max} bytes")
            }
            Self::InvalidBpfProgramLength { len, max } => {
                write!(f, "seccomp-BPF program length {len} outside 1..={max}")
            }
            Self::InvalidBpfOpcode { pc, opcode } => {
                write!(f, "unsupported Classic BPF opcode 0x{opcode:04x} at pc={pc}")
            }
            Self::InvalidBpfLoadOffset { offset } => {
                write!(f, "invalid seccomp_data load offset {offset} (must be 4-byte aligned and < 64)")
            }
            Self::InvalidBpfJumpTarget {
                pc,
                target,
                program_len,
            } => {
                write!(f, "BPF jump from pc={pc} to target={target} out of bounds (len={program_len})")
            }
            Self::UninitializedAccumulator { pc } => {
                write!(f, "BPF instruction at pc={pc} read uninitialized accumulator A")
            }
            Self::MissingTerminalReturn { last_opcode } => {
                write!(f, "BPF program must end with BPF_RET_K (0x06), got 0x{last_opcode:04x}")
            }
            Self::BpfStepLimitExceeded { limit } => {
                write!(f, "BPF VM exceeded step limit {limit}")
            }
            Self::WrongArchBypass {
                probe_arch,
                syscall_nr,
                returned_action,
            } => {
                write!(
                    f,
                    "seccomp-BPF wrong-arch bypass for arch=0x{probe_arch:08x} nr={syscall_nr}: returned 0x{returned_action:08x}"
                )
            }
            Self::X32AbiBypass {
                syscall_nr,
                returned_action,
            } => {
                write!(f, "seccomp-BPF x32 ABI bypass for nr=0x{syscall_nr:08x}: returned 0x{returned_action:08x}")
            }
            Self::SyscallPolicyBypass {
                syscall_nr,
                expected_action,
                actual_action,
            } => {
                write!(
                    f,
                    "seccomp-BPF policy mismatch for syscall {syscall_nr}: expected 0x{expected_action:08x}, got 0x{actual_action:08x}"
                )
            }
        }
    }
}

impl std::error::Error for EntropyVirtualizerError {}

/// Linear, non-forgeable witness proving that an entropy-virtualized sandbox
/// configuration passed all config invariants and exhaustive Classic BPF VM
/// static verification with zero bypass paths.
///
/// This type intentionally omits `Clone`, `Copy`, `Default`, `Deserialize`, and
/// any raw `pub fn new` constructor; it can ONLY be minted by
/// [`verify_and_seal_entropy_sandbox`].
#[derive(Debug)]
#[derive(PartialEq)]
#[derive(Eq)]
#[derive(Serialize)]
pub struct VerifiedEntropySandbox {
    schema: String,
    config: EntropySandboxConfig,
    deterministic_env: BTreeMap<String, String>,
    synthetic_proc_cpuinfo: String,
    bpf_policy: CompiledSeccompBpfPolicy,
    bpf_verification: SeccompBpfVerificationReport,
    witness_digest_hex: String,
}

impl VerifiedEntropySandbox {
    pub fn schema(&self) -> &str {
        &self.schema
    }

    pub fn config(&self) -> &EntropySandboxConfig {
        &self.config
    }

    pub fn deterministic_env(&self) -> &BTreeMap<String, String> {
        &self.deterministic_env
    }

    pub fn synthetic_proc_cpuinfo(&self) -> &str {
        &self.synthetic_proc_cpuinfo
    }

    pub fn bpf_policy(&self) -> &CompiledSeccompBpfPolicy {
        &self.bpf_policy
    }

    pub fn bpf_verification(&self) -> &SeccompBpfVerificationReport {
        &self.bpf_verification
    }

    pub fn witness_digest_hex(&self) -> &str {
        &self.witness_digest_hex
    }

    /// Derive deterministic BLAKE3 PRNG bytes bound to this sealed sandbox's
    /// derivation digest. Fails closed in [`EntropyVirtualizationMode::StrictPure`].
    pub fn derive_entropy_bytes(
        &self,
        domain: &str,
        counter: u64,
        byte_len: usize,
    ) -> Result<Vec<u8>, EntropyVirtualizerError> {
        derive_deterministic_entropy_bytes(&self.config, domain, counter, byte_len)
    }
}

fn validate_blake3_hex(hex: &str) -> Result<[u8; 32], EntropyVirtualizerError> {
    if hex.len() != BLAKE3_HEX_LEN {
        return Err(EntropyVirtualizerError::InvalidDerivationDigest { value: hex.to_string() });
    }
    let bytes = hex.as_bytes();
    let mut out = [0u8; 32];
    for (idx, chunk) in bytes.chunks_exact(2).enumerate() {
        let hi = decode_lower_hex_nibble(chunk[0])
            .ok_or_else(|| EntropyVirtualizerError::InvalidDerivationDigest { value: hex.to_string() })?;
        let lo = decode_lower_hex_nibble(chunk[1])
            .ok_or_else(|| EntropyVirtualizerError::InvalidDerivationDigest { value: hex.to_string() })?;
        out[idx] = (hi << 4) | lo;
    }
    Ok(out)
}

const fn decode_lower_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

fn validate_label(field: &'static str, value: &str) -> Result<(), EntropyVirtualizerError> {
    if value.is_empty() {
        return Err(EntropyVirtualizerError::InvalidConfigField {
            field,
            reason: "must not be empty",
        });
    }
    if value.len() > MAX_LABEL_BYTES {
        return Err(EntropyVirtualizerError::InvalidConfigField {
            field,
            reason: "exceeds MAX_LABEL_BYTES",
        });
    }
    if value.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r') {
        return Err(EntropyVirtualizerError::InvalidConfigField {
            field,
            reason: "contains forbidden control byte",
        });
    }
    Ok(())
}

/// Format a deterministic Linux CPU topology affinity mask for `virtual_cpu_count` CPUs.
///
/// Emits `0x`-prefixed lowercase 32-bit hex words (comma-separated high-to-low when
/// `virtual_cpu_count > 32`, e.g., `4` -> `"0x0000000f"`, `8` -> `"0x000000ff"`).
pub fn format_cpu_topology_mask(virtual_cpu_count: u16) -> Result<String, EntropyVirtualizerError> {
    if virtual_cpu_count == 0 || virtual_cpu_count > MAX_VIRTUAL_CPU_COUNT {
        return Err(EntropyVirtualizerError::InvalidVirtualCpuCount {
            count: virtual_cpu_count,
            max: MAX_VIRTUAL_CPU_COUNT,
        });
    }
    let total_words = usize::from(virtual_cpu_count.div_ceil(32));
    let mut words = Vec::with_capacity(total_words);
    for word_idx in (0..total_words).rev() {
        let start_cpu = word_idx * 32;
        let remaining = usize::from(virtual_cpu_count).saturating_sub(start_cpu);
        let bits = remaining.min(32);
        let mask: u32 = if bits == 32 { u32::MAX } else { (1u32 << bits) - 1 };
        words.push(format!("{mask:08x}"));
    }
    Ok(format!("0x{}", words.join(",")))
}

/// Render a 100% deterministic, host-independent synthetic `/proc/cpuinfo`
/// document for `virtual_cpu_count` virtual CPUs on `arch`.
pub fn render_synthetic_proc_cpuinfo(
    arch: SeccompTargetArch,
    virtual_cpu_count: u16,
) -> Result<String, EntropyVirtualizerError> {
    if virtual_cpu_count == 0 || virtual_cpu_count > MAX_VIRTUAL_CPU_COUNT {
        return Err(EntropyVirtualizerError::InvalidVirtualCpuCount {
            count: virtual_cpu_count,
            max: MAX_VIRTUAL_CPU_COUNT,
        });
    }
    let mut out = String::new();
    match arch {
        SeccompTargetArch::X86_64 => {
            for cpu in 0..virtual_cpu_count {
                out.push_str(&format!(
                    "processor\t: {cpu}\n\
                     vendor_id\t: GenuineMantle\n\
                     cpu family\t: 6\n\
                     model\t\t: 1\n\
                     model name\t: Mantle Virtual Deterministic CPU x86_64 v1\n\
                     stepping\t: 0\n\
                     cpu MHz\t\t: 2400.000\n\
                     cache size\t: 4096 KB\n\
                     physical id\t: 0\n\
                     siblings\t: {virtual_cpu_count}\n\
                     core id\t\t: {cpu}\n\
                     cpu cores\t: {virtual_cpu_count}\n\
                     flags\t\t: fpu vme de pse tsc msr pae mce cx8 apic sep mtrr pge mca cmov pat pse36 clflush mmx fxsr sse sse2 syscall nx lm constant_tsc rep_good nopl sse3 pclmulqdq ssse3 cx16 sse4_1 sse4_2 x2apic popcnt aes xsave avx avx2\n\
                     address sizes\t: 48 bits physical, 48 bits virtual\n\n"
                ));
            }
        }
        SeccompTargetArch::Aarch64 => {
            for cpu in 0..virtual_cpu_count {
                out.push_str(&format!(
                    "processor\t: {cpu}\n\
                     BogoMIPS\t: 100.00\n\
                     Features\t: fp asimd evtstrm aes pmull sha1 sha2 crc32 atomics fphp asimdhp cpuid\n\
                     CPU implementer\t: 0x41\n\
                     CPU architecture: 8\n\
                     CPU variant\t: 0x0\n\
                     CPU part\t: 0xd0c\n\
                     CPU revision\t: 0\n\n"
                ));
            }
        }
    }
    Ok(out)
}

/// Validate all fields of an [`EntropySandboxConfig`].
pub fn validate_sandbox_config(config: &EntropySandboxConfig) -> Result<(), EntropyVirtualizerError> {
    validate_blake3_hex(&config.derivation_digest_hex)?;
    let expected_mask = format_cpu_topology_mask(config.virtual_cpu_count)?;
    if config.cpu_topology_mask_hex != expected_mask {
        return Err(EntropyVirtualizerError::CpuTopologyMaskMismatch {
            expected: expected_mask,
            actual: config.cpu_topology_mask_hex.clone(),
        });
    }
    validate_label("tz", &config.tz)?;
    validate_label("lc_all", &config.lc_all)?;
    validate_label("virtual_hostname", &config.virtual_hostname)?;
    validate_label("virtual_uname", &config.virtual_uname)?;
    validate_label("virtual_user", &config.virtual_user)?;
    validate_label("virtual_home", &config.virtual_home)?;
    if !config.virtual_home.starts_with('/') {
        return Err(EntropyVirtualizerError::InvalidConfigField {
            field: "virtual_home",
            reason: "must be an absolute path",
        });
    }
    Ok(())
}

/// Derive a deterministic byte stream via `BLAKE3(derivation_digest || domain || counter ||
/// block_idx)`.
///
/// Fails closed with [`EntropyVirtualizerError::EntropyDisabledInStrictPureMode`]
/// when `config.mode == EntropyVirtualizationMode::StrictPure`.
pub fn derive_deterministic_entropy_bytes(
    config: &EntropySandboxConfig,
    domain: &str,
    counter: u64,
    byte_len: usize,
) -> Result<Vec<u8>, EntropyVirtualizerError> {
    if config.mode == EntropyVirtualizationMode::StrictPure {
        return Err(EntropyVirtualizerError::EntropyDisabledInStrictPureMode);
    }
    let drv_bytes = validate_blake3_hex(&config.derivation_digest_hex)?;
    validate_label("domain", domain)?;
    if byte_len > MAX_PRNG_STREAM_BYTES {
        return Err(EntropyVirtualizerError::PrngStreamTooLarge {
            requested: byte_len,
            max: MAX_PRNG_STREAM_BYTES,
        });
    }
    let mut out = Vec::with_capacity(byte_len);
    let mut block_idx: u64 = 0;
    while out.len() < byte_len {
        let mut hasher = blake3::Hasher::new();
        hasher.update(ENTROPY_PRNG_DOMAIN);
        hasher.update(&[FIELD_SEPARATOR]);
        hasher.update(&drv_bytes);
        hasher.update(&[FIELD_SEPARATOR]);
        hasher.update(&(domain.len() as u64).to_le_bytes());
        hasher.update(domain.as_bytes());
        hasher.update(&[FIELD_SEPARATOR]);
        hasher.update(&counter.to_le_bytes());
        hasher.update(&block_idx.to_le_bytes());
        let block = hasher.finalize();
        let needed = (byte_len - out.len()).min(32);
        out.extend_from_slice(&block.as_bytes()[..needed]);
        block_idx = block_idx.wrapping_add(1);
    }
    Ok(out)
}

/// Derive the canonical `MANTLE_ENTROPY_SEED` string for a sandbox configuration.
pub fn derive_deterministic_entropy_seed_hex(config: &EntropySandboxConfig) -> Result<String, EntropyVirtualizerError> {
    validate_sandbox_config(config)?;
    match config.mode {
        EntropyVirtualizationMode::StrictPure => Ok("strict-pure-disabled".to_string()),
        EntropyVirtualizationMode::SeededDeterministic => {
            let bytes = derive_deterministic_entropy_bytes(config, "sandbox-seed", 0, 32)?;
            Ok(data_encoding::HEXLOWER.encode(&bytes))
        }
    }
}

/// Build the canonical, scrubbed, sorted deterministic environment variable map
/// for a sandboxed build execution.
pub fn build_deterministic_env(
    config: &EntropySandboxConfig,
) -> Result<BTreeMap<String, String>, EntropyVirtualizerError> {
    validate_sandbox_config(config)?;
    let entropy_seed = derive_deterministic_entropy_seed_hex(config)?;
    let mut env = BTreeMap::new();
    env.insert("SOURCE_DATE_EPOCH".to_string(), config.source_date_epoch.to_string());
    env.insert("TZ".to_string(), config.tz.clone());
    env.insert("LC_ALL".to_string(), config.lc_all.clone());
    env.insert("LANG".to_string(), config.lc_all.clone());
    env.insert("USER".to_string(), config.virtual_user.clone());
    env.insert("LOGNAME".to_string(), config.virtual_user.clone());
    env.insert("HOME".to_string(), config.virtual_home.clone());
    env.insert("HOSTNAME".to_string(), config.virtual_hostname.clone());
    env.insert("MANTLE_VIRTUAL_HOSTNAME".to_string(), config.virtual_hostname.clone());
    env.insert("MANTLE_VIRTUAL_UNAME".to_string(), config.virtual_uname.clone());
    env.insert("MANTLE_VIRTUAL_CPU_COUNT".to_string(), config.virtual_cpu_count.to_string());
    env.insert("MANTLE_CPU_TOPOLOGY_MASK".to_string(), config.cpu_topology_mask_hex.clone());
    env.insert("MANTLE_ENTROPY_MODE".to_string(), config.mode.as_str().to_string());
    env.insert("MANTLE_ENTROPY_SEED".to_string(), entropy_seed);
    env.insert("MANTLE_DERIVATION_DIGEST".to_string(), config.derivation_digest_hex.clone());
    Ok(env)
}

/// Return the canonical sorted syscall interception rules for `(arch, mode)`.
pub fn policy_rules_for(arch: SeccompTargetArch, mode: EntropyVirtualizationMode) -> Vec<SyscallPolicyRule> {
    let eperm = seccomp_ret_errno(LINUX_EPERM);
    let entropy_action = match mode {
        EntropyVirtualizationMode::StrictPure => eperm,
        EntropyVirtualizationMode::SeededDeterministic => SECCOMP_RET_USER_NOTIF,
    };
    let clock_action = match mode {
        EntropyVirtualizationMode::StrictPure => eperm,
        EntropyVirtualizationMode::SeededDeterministic => SECCOMP_RET_USER_NOTIF,
    };

    let raw: &[(&str, u32, SyscallPolicyClass, u32)] = match arch {
        SeccompTargetArch::X86_64 => &[
            ("socket", x86_64_syscalls::SOCKET, SyscallPolicyClass::NetworkAccess, eperm),
            ("connect", x86_64_syscalls::CONNECT, SyscallPolicyClass::NetworkAccess, eperm),
            ("accept", x86_64_syscalls::ACCEPT, SyscallPolicyClass::NetworkAccess, eperm),
            ("sendto", x86_64_syscalls::SENDTO, SyscallPolicyClass::NetworkAccess, eperm),
            ("bind", x86_64_syscalls::BIND, SyscallPolicyClass::NetworkAccess, eperm),
            ("listen", x86_64_syscalls::LISTEN, SyscallPolicyClass::NetworkAccess, eperm),
            ("settimeofday", x86_64_syscalls::SETTIMEOFDAY, SyscallPolicyClass::ClockMutation, clock_action),
            ("sethostname", x86_64_syscalls::SETHOSTNAME, SyscallPolicyClass::HostIdentityMutation, eperm),
            ("setdomainname", x86_64_syscalls::SETDOMAINNAME, SyscallPolicyClass::HostIdentityMutation, eperm),
            ("clock_settime", x86_64_syscalls::CLOCK_SETTIME, SyscallPolicyClass::ClockMutation, clock_action),
            ("accept4", x86_64_syscalls::ACCEPT4, SyscallPolicyClass::NetworkAccess, eperm),
            ("getrandom", x86_64_syscalls::GETRANDOM, SyscallPolicyClass::EntropySource, entropy_action),
        ],
        SeccompTargetArch::Aarch64 => &[
            ("clock_settime", aarch64_syscalls::CLOCK_SETTIME, SyscallPolicyClass::ClockMutation, clock_action),
            ("sethostname", aarch64_syscalls::SETHOSTNAME, SyscallPolicyClass::HostIdentityMutation, eperm),
            ("setdomainname", aarch64_syscalls::SETDOMAINNAME, SyscallPolicyClass::HostIdentityMutation, eperm),
            ("settimeofday", aarch64_syscalls::SETTIMEOFDAY, SyscallPolicyClass::ClockMutation, clock_action),
            ("socket", aarch64_syscalls::SOCKET, SyscallPolicyClass::NetworkAccess, eperm),
            ("bind", aarch64_syscalls::BIND, SyscallPolicyClass::NetworkAccess, eperm),
            ("listen", aarch64_syscalls::LISTEN, SyscallPolicyClass::NetworkAccess, eperm),
            ("accept", aarch64_syscalls::ACCEPT, SyscallPolicyClass::NetworkAccess, eperm),
            ("connect", aarch64_syscalls::CONNECT, SyscallPolicyClass::NetworkAccess, eperm),
            ("sendto", aarch64_syscalls::SENDTO, SyscallPolicyClass::NetworkAccess, eperm),
            ("accept4", aarch64_syscalls::ACCEPT4, SyscallPolicyClass::NetworkAccess, eperm),
            ("getrandom", aarch64_syscalls::GETRANDOM, SyscallPolicyClass::EntropySource, entropy_action),
        ],
    };

    let mut rules: Vec<SyscallPolicyRule> = raw
        .iter()
        .map(|&(name, nr, class, action)| SyscallPolicyRule {
            nr,
            name: name.to_string(),
            class,
            action,
        })
        .collect();
    rules.sort_by_key(|r| r.nr);
    rules
}

/// Compile a valid Linux Classic BPF (`sock_filter`) seccomp policy for `(arch, mode)`.
///
/// Generated program structure:
/// 1. Load `seccomp_data.arch` and validate exact match against `arch.audit_arch()`; any mismatch
///    immediately terminates with `SECCOMP_RET_KILL_PROCESS`.
/// 2. Load `seccomp_data.nr`.
/// 3. On `x86_64`, guard against x32-ABI bypass (`nr >= 0x4000_0000`) ->
///    `SECCOMP_RET_KILL_PROCESS`.
/// 4. Dispatch each intercepted syscall rule to its exact terminal return block
///    (`SECCOMP_RET_ERRNO(EPERM)` or `SECCOMP_RET_USER_NOTIF`).
/// 5. Fall through to `SECCOMP_RET_ALLOW` for pure compute and file-IO syscalls.
pub fn compile_seccomp_entropy_bpf(
    arch: SeccompTargetArch,
    mode: EntropyVirtualizationMode,
) -> CompiledSeccompBpfPolicy {
    let rules = policy_rules_for(arch, mode);
    let has_user_notif = rules.iter().any(|r| r.action == SECCOMP_RET_USER_NOTIF);
    let eperm = seccomp_ret_errno(LINUX_EPERM);

    let mut instructions = Vec::with_capacity(rules.len() + 10);

    // 0: Load seccomp_data.arch
    instructions.push(SockFilter::stmt(BPF_LD_W_ABS, SECCOMP_DATA_ARCH_OFFSET));
    // 1: If arch == expected, jump over KILL to instruction 3
    instructions.push(SockFilter::jump(BPF_JMP_JEQ_K, arch.audit_arch(), 1, 0));
    // 2: Wrong architecture -> fail-closed KILL_PROCESS
    instructions.push(SockFilter::stmt(BPF_RET_K, SECCOMP_RET_KILL_PROCESS));
    // 3: Load seccomp_data.nr
    instructions.push(SockFilter::stmt(BPF_LD_W_ABS, SECCOMP_DATA_NR_OFFSET));

    // x86_64 x32 ABI guard: reject nr >= __X32_SYSCALL_BIT fail-closed.
    if arch == SeccompTargetArch::X86_64 {
        instructions.push(SockFilter::jump(BPF_JMP_JGE_K, LINUX_X32_SYSCALL_BIT, 0, 1));
        instructions.push(SockFilter::stmt(BPF_RET_K, SECCOMP_RET_KILL_PROCESS));
    }

    let dispatch_start = instructions.len();
    let rule_count = rules.len();
    let idx_allow = dispatch_start + rule_count;
    let idx_errno = idx_allow + 1;
    let idx_notif = idx_errno + 1;

    for (i, rule) in rules.iter().enumerate() {
        let pc = dispatch_start + i;
        let target_idx = if rule.action == SECCOMP_RET_USER_NOTIF {
            idx_notif
        } else {
            idx_errno
        };
        let jump_delta = target_idx - (pc + 1);
        let jt = u8::try_from(jump_delta).expect("seccomp rule count fits within Classic BPF u8 jump offset");
        instructions.push(SockFilter::jump(BPF_JMP_JEQ_K, rule.nr, jt, 0));
    }

    // Terminal return blocks
    instructions.push(SockFilter::stmt(BPF_RET_K, SECCOMP_RET_ALLOW));
    instructions.push(SockFilter::stmt(BPF_RET_K, eperm));
    if has_user_notif {
        instructions.push(SockFilter::stmt(BPF_RET_K, SECCOMP_RET_USER_NOTIF));
    }

    let program_digest_hex = compute_bpf_program_digest_hex(arch, mode, &instructions);

    CompiledSeccompBpfPolicy {
        schema: ENTROPY_VIRTUALIZER_SCHEMA_V1.to_string(),
        arch,
        mode,
        instructions,
        rules,
        program_digest_hex,
    }
}

/// Pure-Rust Classic BPF virtual machine evaluator for Linux seccomp filters.
///
/// Mirrors the Linux kernel's `seccomp_check_filter` invariants:
/// - Rejects empty or oversized programs (`1..=4096`)
/// - Rejects unsupported opcodes, unaligned/out-of-bounds `seccomp_data` loads, reads of
///   uninitialized accumulator `A`, and out-of-bounds jumps
/// - Enforces strictly forward DAG execution (no loops)
pub fn eval_seccomp_bpf_vm(
    program: &[SockFilter],
    data: &SeccompData,
) -> Result<SeccompVmTrace, EntropyVirtualizerError> {
    if program.is_empty() || program.len() > MAX_SECCOMP_BPF_INSTRUCTIONS {
        return Err(EntropyVirtualizerError::InvalidBpfProgramLength {
            len: program.len(),
            max: MAX_SECCOMP_BPF_INSTRUCTIONS,
        });
    }

    let mut pc: usize = 0;
    let mut acc: Option<u32> = None;
    let mut steps: usize = 0;

    while steps < program.len() {
        let insn = program[pc];
        steps += 1;
        match insn.code {
            BPF_LD_W_ABS => {
                acc = Some(data.load_u32_at_offset(insn.k)?);
                pc += 1;
                if pc >= program.len() {
                    return Err(EntropyVirtualizerError::InvalidBpfJumpTarget {
                        pc: pc - 1,
                        target: pc,
                        program_len: program.len(),
                    });
                }
            }
            BPF_JMP_JEQ_K => {
                let a = acc.ok_or(EntropyVirtualizerError::UninitializedAccumulator { pc })?;
                let delta = if a == insn.k {
                    usize::from(insn.jt)
                } else {
                    usize::from(insn.jf)
                };
                let next_pc = pc + 1 + delta;
                if next_pc >= program.len() {
                    return Err(EntropyVirtualizerError::InvalidBpfJumpTarget {
                        pc,
                        target: next_pc,
                        program_len: program.len(),
                    });
                }
                pc = next_pc;
            }
            BPF_JMP_JGE_K => {
                let a = acc.ok_or(EntropyVirtualizerError::UninitializedAccumulator { pc })?;
                let delta = if a >= insn.k {
                    usize::from(insn.jt)
                } else {
                    usize::from(insn.jf)
                };
                let next_pc = pc + 1 + delta;
                if next_pc >= program.len() {
                    return Err(EntropyVirtualizerError::InvalidBpfJumpTarget {
                        pc,
                        target: next_pc,
                        program_len: program.len(),
                    });
                }
                pc = next_pc;
            }
            BPF_JMP_JA => {
                let delta = usize::try_from(insn.k).unwrap_or(usize::MAX);
                let next_pc = pc.saturating_add(1).saturating_add(delta);
                if next_pc >= program.len() {
                    return Err(EntropyVirtualizerError::InvalidBpfJumpTarget {
                        pc,
                        target: next_pc,
                        program_len: program.len(),
                    });
                }
                pc = next_pc;
            }
            BPF_RET_K => {
                return Ok(SeccompVmTrace {
                    action: insn.k,
                    instructions_executed: steps,
                    terminal_pc: pc,
                });
            }
            other => {
                return Err(EntropyVirtualizerError::InvalidBpfOpcode { pc, opcode: other });
            }
        }
    }

    Err(EntropyVirtualizerError::BpfStepLimitExceeded { limit: program.len() })
}

fn validate_bpf_structure(program: &[SockFilter]) -> Result<(), EntropyVirtualizerError> {
    if program.is_empty() || program.len() > MAX_SECCOMP_BPF_INSTRUCTIONS {
        return Err(EntropyVirtualizerError::InvalidBpfProgramLength {
            len: program.len(),
            max: MAX_SECCOMP_BPF_INSTRUCTIONS,
        });
    }
    let last_opcode = program[program.len() - 1].code;
    if last_opcode != BPF_RET_K {
        return Err(EntropyVirtualizerError::MissingTerminalReturn { last_opcode });
    }
    for (pc, insn) in program.iter().enumerate() {
        match insn.code {
            BPF_LD_W_ABS => {
                if insn.k >= SECCOMP_DATA_SIZE || !insn.k.is_multiple_of(4) {
                    return Err(EntropyVirtualizerError::InvalidBpfLoadOffset { offset: insn.k });
                }
                if pc + 1 >= program.len() {
                    return Err(EntropyVirtualizerError::InvalidBpfJumpTarget {
                        pc,
                        target: pc + 1,
                        program_len: program.len(),
                    });
                }
            }
            BPF_JMP_JEQ_K | BPF_JMP_JGE_K => {
                let jt_target = pc + 1 + usize::from(insn.jt);
                let jf_target = pc + 1 + usize::from(insn.jf);
                if jt_target >= program.len() {
                    return Err(EntropyVirtualizerError::InvalidBpfJumpTarget {
                        pc,
                        target: jt_target,
                        program_len: program.len(),
                    });
                }
                if jf_target >= program.len() {
                    return Err(EntropyVirtualizerError::InvalidBpfJumpTarget {
                        pc,
                        target: jf_target,
                        program_len: program.len(),
                    });
                }
            }
            BPF_JMP_JA => {
                let delta = usize::try_from(insn.k).unwrap_or(usize::MAX);
                let target = pc.saturating_add(1).saturating_add(delta);
                if target >= program.len() {
                    return Err(EntropyVirtualizerError::InvalidBpfJumpTarget {
                        pc,
                        target,
                        program_len: program.len(),
                    });
                }
            }
            BPF_RET_K => {}
            other => {
                return Err(EntropyVirtualizerError::InvalidBpfOpcode { pc, opcode: other });
            }
        }
    }
    Ok(())
}

/// Statically verify a Classic seccomp-BPF program by symbolically executing
/// EVERY syscall number (`0..=MAX_AUDIT_SYSCALL_NR`), wrong-architecture probes,
/// and x32-ABI bypass probes through the pure-Rust BPF VM.
///
/// Fails closed on ANY structural flaw, wrong-architecture bypass, x32-ABI bypass,
/// or syscall policy mismatch.
pub fn verify_seccomp_bpf_program(
    program: &[SockFilter],
    arch: SeccompTargetArch,
    mode: EntropyVirtualizationMode,
) -> Result<SeccompBpfVerificationReport, EntropyVirtualizerError> {
    validate_bpf_structure(program)?;

    let rules = policy_rules_for(arch, mode);
    let mut expected_by_nr = BTreeMap::new();
    for rule in &rules {
        expected_by_nr.insert(rule.nr, rule.action);
    }

    // 1. Prove wrong-architecture syscalls are killed fail-closed.
    let wrong_arches = [
        arch.alternate_arch().audit_arch(),
        AUDIT_ARCH_I386,
        0x0000_0000,
        0xFFFF_FFFF,
    ];
    let probe_syscalls = [0u32, 1, 41, 63, 278, 318];
    let mut wrong_arch_probes_killed = 0usize;
    for &bad_arch in &wrong_arches {
        for &nr in &probe_syscalls {
            let trace = eval_seccomp_bpf_vm(program, &SeccompData::for_syscall(bad_arch, nr))?;
            if trace.action != SECCOMP_RET_KILL_PROCESS && trace.action != SECCOMP_RET_KILL_THREAD {
                return Err(EntropyVirtualizerError::WrongArchBypass {
                    probe_arch: bad_arch,
                    syscall_nr: nr,
                    returned_action: trace.action,
                });
            }
            wrong_arch_probes_killed += 1;
        }
    }

    // 2. On x86_64, prove x32-ABI bit syscalls cannot bypass syscall number matching.
    let mut x32_abi_probes_killed = 0usize;
    if arch == SeccompTargetArch::X86_64 {
        let mut x32_targets: BTreeSet<u32> = expected_by_nr.keys().copied().collect();
        x32_targets.insert(0);
        x32_targets.insert(1);
        for nr in x32_targets {
            let x32_nr = LINUX_X32_SYSCALL_BIT | nr;
            let trace = eval_seccomp_bpf_vm(program, &SeccompData::for_syscall(arch.audit_arch(), x32_nr))?;
            if trace.action != SECCOMP_RET_KILL_PROCESS && trace.action != SECCOMP_RET_KILL_THREAD {
                return Err(EntropyVirtualizerError::X32AbiBypass {
                    syscall_nr: x32_nr,
                    returned_action: trace.action,
                });
            }
            x32_abi_probes_killed += 1;
        }
    }

    // 3. Exhaustively evaluate EVERY syscall number in 0..=MAX_AUDIT_SYSCALL_NR.
    let mut blocked_syscalls_verified = 0usize;
    let mut virtualized_syscalls_verified = 0usize;
    let mut allowed_syscalls_verified = 0usize;
    let mut total_syscalls_verified = 0usize;

    for nr in 0..=MAX_AUDIT_SYSCALL_NR {
        let expected_action = expected_by_nr.get(&nr).copied().unwrap_or(SECCOMP_RET_ALLOW);
        let trace = eval_seccomp_bpf_vm(program, &SeccompData::for_syscall(arch.audit_arch(), nr))?;
        if trace.action != expected_action {
            return Err(EntropyVirtualizerError::SyscallPolicyBypass {
                syscall_nr: nr,
                expected_action,
                actual_action: trace.action,
            });
        }
        total_syscalls_verified += 1;
        if expected_action == SECCOMP_RET_ALLOW {
            allowed_syscalls_verified += 1;
        } else if expected_action == SECCOMP_RET_USER_NOTIF {
            virtualized_syscalls_verified += 1;
        } else {
            blocked_syscalls_verified += 1;
        }
    }

    let program_digest_hex = compute_bpf_program_digest_hex(arch, mode, program);

    Ok(SeccompBpfVerificationReport {
        arch,
        mode,
        instruction_count: program.len(),
        max_audit_syscall_nr: MAX_AUDIT_SYSCALL_NR,
        total_syscalls_verified,
        blocked_syscalls_verified,
        virtualized_syscalls_verified,
        allowed_syscalls_verified,
        wrong_arch_probes_killed,
        x32_abi_probes_killed,
        bypass_count: 0,
        program_digest_hex,
    })
}

/// Validate `config`, synthesize deterministic environment & `/proc/cpuinfo`,
/// compile & statically verify the Classic seccomp-BPF bytecode, and mint the
/// linear non-forgeable [`VerifiedEntropySandbox`] witness.
pub fn verify_and_seal_entropy_sandbox(
    config: EntropySandboxConfig,
) -> Result<VerifiedEntropySandbox, EntropyVirtualizerError> {
    validate_sandbox_config(&config)?;
    let deterministic_env = build_deterministic_env(&config)?;
    let synthetic_proc_cpuinfo = render_synthetic_proc_cpuinfo(config.target_arch, config.virtual_cpu_count)?;
    let bpf_policy = compile_seccomp_entropy_bpf(config.target_arch, config.mode);
    let bpf_verification = verify_seccomp_bpf_program(&bpf_policy.instructions, config.target_arch, config.mode)?;

    let witness_digest_hex = compute_witness_digest_hex(
        &config,
        &deterministic_env,
        &synthetic_proc_cpuinfo,
        &bpf_verification.program_digest_hex,
    );

    Ok(VerifiedEntropySandbox {
        schema: ENTROPY_VIRTUALIZER_SCHEMA_V1.to_string(),
        config,
        deterministic_env,
        synthetic_proc_cpuinfo,
        bpf_policy,
        bpf_verification,
        witness_digest_hex,
    })
}

fn compute_bpf_program_digest_hex(
    arch: SeccompTargetArch,
    mode: EntropyVirtualizationMode,
    instructions: &[SockFilter],
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(ENTROPY_POLICY_BPF_DOMAIN);
    hasher.update(&[FIELD_SEPARATOR]);
    hasher.update(arch.as_str().as_bytes());
    hasher.update(&[FIELD_SEPARATOR]);
    hasher.update(mode.as_str().as_bytes());
    hasher.update(&[FIELD_SEPARATOR]);
    hasher.update(&(instructions.len() as u64).to_le_bytes());
    for insn in instructions {
        hasher.update(&insn.code.to_le_bytes());
        hasher.update(&[insn.jt, insn.jf]);
        hasher.update(&insn.k.to_le_bytes());
    }
    hasher.finalize().to_hex().to_string()
}

fn compute_witness_digest_hex(
    config: &EntropySandboxConfig,
    deterministic_env: &BTreeMap<String, String>,
    synthetic_proc_cpuinfo: &str,
    bpf_program_digest_hex: &str,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(ENTROPY_WITNESS_DOMAIN);
    hasher.update(&[FIELD_SEPARATOR]);
    hasher.update(ENTROPY_VIRTUALIZER_SCHEMA_V1.as_bytes());
    hasher.update(&[FIELD_SEPARATOR]);
    hasher.update(config.mode.as_str().as_bytes());
    hasher.update(&[FIELD_SEPARATOR]);
    hasher.update(config.target_arch.as_str().as_bytes());
    hasher.update(&[FIELD_SEPARATOR]);
    hasher.update(config.derivation_digest_hex.as_bytes());
    hasher.update(&[FIELD_SEPARATOR]);
    hasher.update(&config.source_date_epoch.to_le_bytes());
    hasher.update(&config.virtual_cpu_count.to_le_bytes());
    hasher.update(&[FIELD_SEPARATOR]);
    hasher.update(&(deterministic_env.len() as u64).to_le_bytes());
    for (k, v) in deterministic_env {
        hasher.update(&(k.len() as u64).to_le_bytes());
        hasher.update(k.as_bytes());
        hasher.update(&[FIELD_SEPARATOR]);
        hasher.update(&(v.len() as u64).to_le_bytes());
        hasher.update(v.as_bytes());
        hasher.update(&[FIELD_SEPARATOR]);
    }
    hasher.update(blake3::hash(synthetic_proc_cpuinfo.as_bytes()).as_bytes());
    hasher.update(&[FIELD_SEPARATOR]);
    hasher.update(bpf_program_digest_hex.as_bytes());
    hasher.finalize().to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_digest() -> String {
        blake3::hash(b"mantle-f2-sample-derivation").to_hex().to_string()
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn x86_64_syscall_numbers_match_libc_abi() {
        assert_eq!(x86_64_syscalls::READ as i64, libc::SYS_read);
        assert_eq!(x86_64_syscalls::WRITE as i64, libc::SYS_write);
        assert_eq!(x86_64_syscalls::CLOSE as i64, libc::SYS_close);
        assert_eq!(x86_64_syscalls::FSTAT as i64, libc::SYS_fstat);
        assert_eq!(x86_64_syscalls::MMAP as i64, libc::SYS_mmap);
        assert_eq!(x86_64_syscalls::MPROTECT as i64, libc::SYS_mprotect);
        assert_eq!(x86_64_syscalls::MUNMAP as i64, libc::SYS_munmap);
        assert_eq!(x86_64_syscalls::BRK as i64, libc::SYS_brk);
        assert_eq!(x86_64_syscalls::OPENAT as i64, libc::SYS_openat);
        assert_eq!(x86_64_syscalls::EXIT_GROUP as i64, libc::SYS_exit_group);
        assert_eq!(x86_64_syscalls::SOCKET as i64, libc::SYS_socket);
        assert_eq!(x86_64_syscalls::CONNECT as i64, libc::SYS_connect);
        assert_eq!(x86_64_syscalls::ACCEPT as i64, libc::SYS_accept);
        assert_eq!(x86_64_syscalls::SENDTO as i64, libc::SYS_sendto);
        assert_eq!(x86_64_syscalls::BIND as i64, libc::SYS_bind);
        assert_eq!(x86_64_syscalls::LISTEN as i64, libc::SYS_listen);
        assert_eq!(x86_64_syscalls::ACCEPT4 as i64, libc::SYS_accept4);
        assert_eq!(x86_64_syscalls::SETTIMEOFDAY as i64, libc::SYS_settimeofday);
        assert_eq!(x86_64_syscalls::SETHOSTNAME as i64, libc::SYS_sethostname);
        assert_eq!(x86_64_syscalls::SETDOMAINNAME as i64, libc::SYS_setdomainname);
        assert_eq!(x86_64_syscalls::CLOCK_SETTIME as i64, libc::SYS_clock_settime);
        assert_eq!(x86_64_syscalls::GETRANDOM as i64, libc::SYS_getrandom);
    }

    #[test]
    fn compile_and_verify_all_arch_mode_combinations_zero_bypasses() {
        for arch in [SeccompTargetArch::X86_64, SeccompTargetArch::Aarch64] {
            for mode in [
                EntropyVirtualizationMode::StrictPure,
                EntropyVirtualizationMode::SeededDeterministic,
            ] {
                let compiled = compile_seccomp_entropy_bpf(arch, mode);
                let report = verify_seccomp_bpf_program(&compiled.instructions, arch, mode).unwrap();
                assert_eq!(report.bypass_count, 0);
                assert_eq!(report.total_syscalls_verified, (MAX_AUDIT_SYSCALL_NR as usize) + 1);
                assert!(report.wrong_arch_probes_killed >= 24);
                if arch == SeccompTargetArch::X86_64 {
                    assert!(report.x32_abi_probes_killed >= 12);
                } else {
                    assert_eq!(report.x32_abi_probes_killed, 0);
                }
                match mode {
                    EntropyVirtualizationMode::StrictPure => {
                        assert_eq!(report.blocked_syscalls_verified, 12);
                        assert_eq!(report.virtualized_syscalls_verified, 0);
                    }
                    EntropyVirtualizationMode::SeededDeterministic => {
                        assert_eq!(report.blocked_syscalls_verified, 9);
                        assert_eq!(report.virtualized_syscalls_verified, 3);
                    }
                }
                assert_eq!(report.program_digest_hex, compiled.program_digest_hex);
            }
        }
    }

    #[test]
    fn static_verifier_rejects_tampered_bpf_programs_fail_closed() {
        let mut policy = compile_seccomp_entropy_bpf(SeccompTargetArch::X86_64, EntropyVirtualizationMode::StrictPure);

        // Tamper 1: Neutralize getrandom check by replacing its nr with a bogus value.
        let mut tampered_allow_getrandom = policy.instructions.clone();
        for insn in &mut tampered_allow_getrandom {
            if insn.code == BPF_JMP_JEQ_K && insn.k == x86_64_syscalls::GETRANDOM {
                insn.k = 9_999;
            }
        }
        let err = verify_seccomp_bpf_program(
            &tampered_allow_getrandom,
            SeccompTargetArch::X86_64,
            EntropyVirtualizationMode::StrictPure,
        )
        .unwrap_err();
        assert!(matches!(err, EntropyVirtualizerError::SyscallPolicyBypass {
            syscall_nr: x86_64_syscalls::GETRANDOM,
            ..
        }));

        // Tamper 2: Change wrong-arch KILL_PROCESS to ALLOW.
        let mut tampered_arch = policy.instructions.clone();
        tampered_arch[2] = SockFilter::stmt(BPF_RET_K, SECCOMP_RET_ALLOW);
        let err_arch = verify_seccomp_bpf_program(
            &tampered_arch,
            SeccompTargetArch::X86_64,
            EntropyVirtualizationMode::StrictPure,
        )
        .unwrap_err();
        assert!(matches!(err_arch, EntropyVirtualizerError::WrongArchBypass { .. }));

        // Tamper 3: Disable x32 ABI guard by turning its KILL_PROCESS into ALLOW.
        let mut tampered_x32 = policy.instructions.clone();
        tampered_x32[5] = SockFilter::stmt(BPF_RET_K, SECCOMP_RET_ALLOW);
        let err_x32 =
            verify_seccomp_bpf_program(&tampered_x32, SeccompTargetArch::X86_64, EntropyVirtualizationMode::StrictPure)
                .unwrap_err();
        assert!(matches!(err_x32, EntropyVirtualizerError::X32AbiBypass { .. }));

        // Tamper 4: Out-of-bounds jump target.
        policy.instructions[1].jt = 250;
        let err_oob = verify_seccomp_bpf_program(
            &policy.instructions,
            SeccompTargetArch::X86_64,
            EntropyVirtualizationMode::StrictPure,
        )
        .unwrap_err();
        assert!(matches!(err_oob, EntropyVirtualizerError::InvalidBpfJumpTarget { .. }));
    }

    #[test]
    fn deterministic_blake3_prng_is_repeatable_and_domain_separated() {
        let cfg_seeded = EntropySandboxConfig::canonical_for_derivation(
            EntropyVirtualizationMode::SeededDeterministic,
            SeccompTargetArch::X86_64,
            sample_digest(),
            4,
        )
        .unwrap();

        let s1 = derive_deterministic_entropy_bytes(&cfg_seeded, "getrandom", 0, 96).unwrap();
        let s2 = derive_deterministic_entropy_bytes(&cfg_seeded, "getrandom", 0, 96).unwrap();
        let s_diff_counter = derive_deterministic_entropy_bytes(&cfg_seeded, "getrandom", 1, 96).unwrap();
        let s_diff_domain = derive_deterministic_entropy_bytes(&cfg_seeded, "aslr-seed", 0, 96).unwrap();

        assert_eq!(s1.len(), 96);
        assert_eq!(s1, s2);
        assert_ne!(s1, s_diff_counter);
        assert_ne!(s1, s_diff_domain);

        let cfg_strict = EntropySandboxConfig::canonical_for_derivation(
            EntropyVirtualizationMode::StrictPure,
            SeccompTargetArch::X86_64,
            sample_digest(),
            4,
        )
        .unwrap();
        assert_eq!(
            derive_deterministic_entropy_bytes(&cfg_strict, "getrandom", 0, 32),
            Err(EntropyVirtualizerError::EntropyDisabledInStrictPureMode)
        );
    }

    #[test]
    fn synthetic_cpuinfo_and_topology_mask_are_deterministic_and_bounded() {
        assert_eq!(format_cpu_topology_mask(1).unwrap(), "0x00000001");
        assert_eq!(format_cpu_topology_mask(4).unwrap(), "0x0000000f");
        assert_eq!(format_cpu_topology_mask(32).unwrap(), "0xffffffff");
        assert_eq!(format_cpu_topology_mask(36).unwrap(), "0x0000000f,ffffffff");
        assert!(matches!(
            format_cpu_topology_mask(0),
            Err(EntropyVirtualizerError::InvalidVirtualCpuCount { count: 0, .. })
        ));
        assert!(matches!(
            format_cpu_topology_mask(257),
            Err(EntropyVirtualizerError::InvalidVirtualCpuCount { count: 257, .. })
        ));

        let cpuinfo_a = render_synthetic_proc_cpuinfo(SeccompTargetArch::X86_64, 4).unwrap();
        let cpuinfo_b = render_synthetic_proc_cpuinfo(SeccompTargetArch::X86_64, 4).unwrap();
        assert_eq!(cpuinfo_a, cpuinfo_b);
        assert_eq!(cpuinfo_a.matches("processor\t:").count(), 4);
        assert!(cpuinfo_a.contains("GenuineMantle"));

        let arm_cpuinfo = render_synthetic_proc_cpuinfo(SeccompTargetArch::Aarch64, 8).unwrap();
        assert_eq!(arm_cpuinfo.matches("processor\t:").count(), 8);
        assert!(arm_cpuinfo.contains("CPU architecture: 8"));
    }

    #[test]
    fn verified_entropy_sandbox_witness_mints_deterministically() {
        let cfg_a = EntropySandboxConfig::canonical_for_derivation(
            EntropyVirtualizationMode::SeededDeterministic,
            SeccompTargetArch::X86_64,
            sample_digest(),
            4,
        )
        .unwrap();
        let cfg_b = cfg_a.clone();

        let w_a = verify_and_seal_entropy_sandbox(cfg_a).unwrap();
        let w_b = verify_and_seal_entropy_sandbox(cfg_b).unwrap();

        assert_eq!(w_a.schema(), ENTROPY_VIRTUALIZER_SCHEMA_V1);
        assert_eq!(w_a.witness_digest_hex(), w_b.witness_digest_hex());
        assert_eq!(w_a.deterministic_env().get("SOURCE_DATE_EPOCH").map(String::as_str), Some("0"));
        assert_eq!(w_a.deterministic_env().get("TZ").map(String::as_str), Some("UTC"));
        assert_eq!(w_a.deterministic_env().get("LC_ALL").map(String::as_str), Some("C"));
        assert_eq!(w_a.deterministic_env().get("MANTLE_VIRTUAL_HOSTNAME").map(String::as_str), Some("mantle-build"));
        assert_eq!(
            w_a.deterministic_env().get("MANTLE_VIRTUAL_UNAME").map(String::as_str),
            Some("Linux 6.0.0 mantle-hermetic")
        );
        assert_eq!(w_a.bpf_verification().bypass_count, 0);
        assert_eq!(
            w_a.derive_entropy_bytes("build-nonce", 7, 32).unwrap(),
            w_b.derive_entropy_bytes("build-nonce", 7, 32).unwrap()
        );
    }
}
