//! Pure `core`-only content-addressed ABI early-cutoff evaluation.
//!
//! Decides whether downstream compile and link consumers must rebuild after a
//! build unit produces a new `(output_digest_blake3, abi_digest_blake3)` pair.
//! All ambiguous or incomplete observations fail closed to
//! [`EarlyCutoffDecision::AbiChangedRebuildRequired`].

use serde::Deserialize;
use serde::Serialize;

/// Domain separation prefix for [`AbiInterfaceDigest::from_interface_bytes`].
pub const ABI_INTERFACE_DIGEST_DOMAIN: &[u8] = b"mantle.action-result.abi-interface-digest.v1";

const FIELD_SEPARATOR: u8 = 0;

/// Public ABI surface classification for an [`AbiInterfaceDigest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AbiInterfaceKind {
    /// Rust crate metadata (`.rmeta`) public interface surface.
    RustRmeta,
    /// C/C++ public header interface surface (`.h` / `.hpp`).
    NativeHeader,
    /// Shared library dynamic symbol table / ELF `.dynsym` / TBD interface.
    DynamicSymbols,
    /// WebAssembly Component Model WIT / interface type digest.
    WasmComponentInterface,
}

impl AbiInterfaceKind {
    const fn domain_tag(self) -> &'static [u8] {
        match self {
            Self::RustRmeta => b"rust-rmeta",
            Self::NativeHeader => b"native-header",
            Self::DynamicSymbols => b"dynamic-symbols",
            Self::WasmComponentInterface => b"wasm-component-interface",
        }
    }
}

/// Content-addressed BLAKE3 digest of a build unit's public ABI surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbiInterfaceDigest {
    pub kind: AbiInterfaceKind,
    pub digest_blake3: [u8; 32],
}

impl AbiInterfaceDigest {
    /// Hash raw public interface bytes (e.g. `.rmeta` or canonicalized C header)
    /// into a domain-separated [`AbiInterfaceDigest`].
    #[must_use]
    pub fn from_interface_bytes(kind: AbiInterfaceKind, interface_bytes: &[u8]) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(ABI_INTERFACE_DIGEST_DOMAIN);
        hasher.update(&[FIELD_SEPARATOR]);
        hasher.update(kind.domain_tag());
        hasher.update(&[FIELD_SEPARATOR]);
        hasher.update(interface_bytes);
        Self {
            kind,
            digest_blake3: *hasher.finalize().as_bytes(),
        }
    }

    /// Construct an [`AbiInterfaceDigest`] from a precomputed 32-byte BLAKE3 digest.
    #[must_use]
    pub const fn from_raw_digest(kind: AbiInterfaceKind, digest_blake3: [u8; 32]) -> Self {
        Self { kind, digest_blake3 }
    }

    /// Return the ABI surface classification.
    #[must_use]
    pub const fn kind(self) -> AbiInterfaceKind {
        self.kind
    }

    /// Return the raw 32-byte BLAKE3 digest.
    #[must_use]
    pub const fn digest_blake3(self) -> [u8; 32] {
        self.digest_blake3
    }
}

/// Output and optional public ABI digest pair produced by a single build unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnitBuildDigests {
    pub output_digest_blake3: [u8; 32],
    pub abi_digest_blake3: Option<AbiInterfaceDigest>,
}

impl UnitBuildDigests {
    /// Construct a build-unit digest pair with an optional public ABI digest.
    #[must_use]
    pub const fn new(output_digest_blake3: [u8; 32], abi_digest_blake3: Option<AbiInterfaceDigest>) -> Self {
        Self {
            output_digest_blake3,
            abi_digest_blake3,
        }
    }

    /// Construct a build-unit digest pair without an ABI digest (forces
    /// fail-closed downstream rebuild whenever `output_digest_blake3` changes).
    #[must_use]
    pub const fn without_abi(output_digest_blake3: [u8; 32]) -> Self {
        Self {
            output_digest_blake3,
            abi_digest_blake3: None,
        }
    }
}

/// Classification of a downstream consumer edge in the build graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DownstreamConsumerKind {
    /// Compile unit that depends only on the upstream unit's public ABI
    /// (for example, Rust `.rmeta` or C public headers).
    AbiCompileOnly,
    /// Final linker, archive bundler, or runtime consumer that incorporates the
    /// full upstream output bytes.
    FinalLinkConsumer,
}

/// Downstream invalidation decision for content-addressed ABI early cutoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EarlyCutoffDecision {
    /// Full output digest is identical: skip ALL downstream compile and link
    /// rebuilds (0 rebuilds).
    ExactOutputMatch,
    /// Full output digest changed (e.g. private implementation body or
    /// debuginfo), while the public ABI digest is byte-for-byte identical:
    /// skip downstream compile units that depend only on the public ABI, while
    /// marking final link consumers for relinking.
    AbiEquivalentCutoff,
    /// Public ABI changed, ABI kinds mismatched, ABI metadata was absent when
    /// the output changed, or digest metadata was contradictory: trigger full
    /// downstream rebuild (fail-closed).
    AbiChangedRebuildRequired,
}

impl EarlyCutoffDecision {
    /// Returns `true` if downstream compile-only units can skip rebuilding.
    #[must_use]
    pub const fn skip_downstream_compile_units(self) -> bool {
        matches!(self, Self::ExactOutputMatch | Self::AbiEquivalentCutoff)
    }

    /// Returns `true` if final link consumers must be marked dirty / relinked.
    #[must_use]
    pub const fn mark_final_link_consumers_dirty(self) -> bool {
        matches!(self, Self::AbiEquivalentCutoff | Self::AbiChangedRebuildRequired)
    }

    /// Returns `true` if all downstream consumers must rebuild.
    #[must_use]
    pub const fn requires_full_downstream_rebuild(self) -> bool {
        matches!(self, Self::AbiChangedRebuildRequired)
    }

    /// Returns `true` if a consumer of the given [`DownstreamConsumerKind`]
    /// must be rebuilt under this decision.
    #[must_use]
    pub const fn must_rebuild_consumer(self, consumer: DownstreamConsumerKind) -> bool {
        match (self, consumer) {
            (Self::ExactOutputMatch, _) => false,
            (Self::AbiEquivalentCutoff, DownstreamConsumerKind::AbiCompileOnly) => false,
            (Self::AbiEquivalentCutoff, DownstreamConsumerKind::FinalLinkConsumer) => true,
            (Self::AbiChangedRebuildRequired, _) => true,
        }
    }
}

/// Evaluate early-cutoff eligibility between a previous and newly produced
/// [`UnitBuildDigests`] pair.
///
/// Fail-closed invariants:
/// - If `output_digest_blake3` changed and either side lacks `abi_digest_blake3`, returns
///   [`EarlyCutoffDecision::AbiChangedRebuildRequired`].
/// - If `output_digest_blake3` changed and `AbiInterfaceKind` or digest bytes differ, returns
///   [`EarlyCutoffDecision::AbiChangedRebuildRequired`].
/// - If `output_digest_blake3` is identical but both sides carry conflicting
///   `Some(abi_digest_blake3)` values, fails closed to
///   [`EarlyCutoffDecision::AbiChangedRebuildRequired`].
#[must_use]
pub fn evaluate_early_cutoff(previous: &UnitBuildDigests, current: &UnitBuildDigests) -> EarlyCutoffDecision {
    if previous.output_digest_blake3 == current.output_digest_blake3 {
        if let (Some(prev_abi), Some(curr_abi)) = (previous.abi_digest_blake3, current.abi_digest_blake3)
            && prev_abi != curr_abi
        {
            return EarlyCutoffDecision::AbiChangedRebuildRequired;
        }
        return EarlyCutoffDecision::ExactOutputMatch;
    }

    match (previous.abi_digest_blake3, current.abi_digest_blake3) {
        (Some(prev_abi), Some(curr_abi)) if prev_abi == curr_abi => EarlyCutoffDecision::AbiEquivalentCutoff,
        _ => EarlyCutoffDecision::AbiChangedRebuildRequired,
    }
}

/// Evaluate early-cutoff eligibility directly from raw BLAKE3 output and
/// optional ABI digest byte arrays (for example, digests carried in a
/// multi-builder quorum promotion decision).
///
/// Fail-closed whenever `output_digest_blake3` changed and either ABI digest
/// is `None`.
#[must_use]
pub fn evaluate_early_cutoff_raw(
    previous_output_blake3: [u8; 32],
    previous_abi_blake3: Option<[u8; 32]>,
    current_output_blake3: [u8; 32],
    current_abi_blake3: Option<[u8; 32]>,
) -> EarlyCutoffDecision {
    if previous_output_blake3 == current_output_blake3 {
        if let (Some(prev_abi), Some(curr_abi)) = (previous_abi_blake3, current_abi_blake3)
            && prev_abi != curr_abi
        {
            return EarlyCutoffDecision::AbiChangedRebuildRequired;
        }
        return EarlyCutoffDecision::ExactOutputMatch;
    }

    match (previous_abi_blake3, current_abi_blake3) {
        (Some(prev_abi), Some(curr_abi)) if prev_abi == curr_abi => EarlyCutoffDecision::AbiEquivalentCutoff,
        _ => EarlyCutoffDecision::AbiChangedRebuildRequired,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_output_yields_exact_output_match_zero_rebuilds() {
        let output = *blake3::hash(b"libfoo.rlib-v1").as_bytes();
        let abi = AbiInterfaceDigest::from_interface_bytes(AbiInterfaceKind::RustRmeta, b"rmeta-v1");
        let prev = UnitBuildDigests::new(output, Some(abi));
        let curr = UnitBuildDigests::new(output, Some(abi));

        let decision = evaluate_early_cutoff(&prev, &curr);
        assert_eq!(decision, EarlyCutoffDecision::ExactOutputMatch);
        assert!(decision.skip_downstream_compile_units());
        assert!(!decision.mark_final_link_consumers_dirty());
        assert!(!decision.requires_full_downstream_rebuild());
        assert!(!decision.must_rebuild_consumer(DownstreamConsumerKind::AbiCompileOnly));
        assert!(!decision.must_rebuild_consumer(DownstreamConsumerKind::FinalLinkConsumer));
    }

    #[test]
    fn identical_output_without_abi_still_yields_exact_output_match() {
        let output = [0x55; 32];
        let prev = UnitBuildDigests::without_abi(output);
        let curr = UnitBuildDigests::without_abi(output);

        assert_eq!(evaluate_early_cutoff(&prev, &curr), EarlyCutoffDecision::ExactOutputMatch);
    }

    #[test]
    fn changed_output_with_identical_rmeta_abi_yields_abi_equivalent_cutoff() {
        // Private implementation body or debuginfo changed, altering the full .rlib,
        // while the public .rmeta interface remained byte-for-byte identical.
        let output_v1 = *blake3::hash(b"libfoo.rlib-body-v1").as_bytes();
        let output_v2 = *blake3::hash(b"libfoo.rlib-body-v2-with-debuginfo").as_bytes();
        assert_ne!(output_v1, output_v2);

        let rmeta_abi =
            AbiInterfaceDigest::from_interface_bytes(AbiInterfaceKind::RustRmeta, b"pub fn compute(x: u64) -> u64;");
        let prev = UnitBuildDigests::new(output_v1, Some(rmeta_abi));
        let curr = UnitBuildDigests::new(output_v2, Some(rmeta_abi));

        let decision = evaluate_early_cutoff(&prev, &curr);
        assert_eq!(decision, EarlyCutoffDecision::AbiEquivalentCutoff);
        assert!(decision.skip_downstream_compile_units());
        assert!(decision.mark_final_link_consumers_dirty());
        assert!(!decision.requires_full_downstream_rebuild());
        assert!(!decision.must_rebuild_consumer(DownstreamConsumerKind::AbiCompileOnly));
        assert!(decision.must_rebuild_consumer(DownstreamConsumerKind::FinalLinkConsumer));
    }

    #[test]
    fn changed_output_with_identical_c_header_abi_yields_abi_equivalent_cutoff() {
        let output_v1 = *blake3::hash(b"libbar.a-v1").as_bytes();
        let output_v2 = *blake3::hash(b"libbar.a-v2").as_bytes();
        let header_abi =
            AbiInterfaceDigest::from_interface_bytes(AbiInterfaceKind::NativeHeader, b"int bar_init(void);\n");

        let decision = evaluate_early_cutoff(
            &UnitBuildDigests::new(output_v1, Some(header_abi)),
            &UnitBuildDigests::new(output_v2, Some(header_abi)),
        );
        assert_eq!(decision, EarlyCutoffDecision::AbiEquivalentCutoff);
    }

    #[test]
    fn changed_output_with_changed_abi_requires_full_downstream_rebuild() {
        let output_v1 = *blake3::hash(b"libfoo.rlib-v1").as_bytes();
        let output_v2 = *blake3::hash(b"libfoo.rlib-v2").as_bytes();
        let abi_v1 =
            AbiInterfaceDigest::from_interface_bytes(AbiInterfaceKind::RustRmeta, b"pub fn compute(x: u64) -> u64;");
        let abi_v2 = AbiInterfaceDigest::from_interface_bytes(
            AbiInterfaceKind::RustRmeta,
            b"pub fn compute(x: u64, y: u64) -> u64;",
        );

        let decision = evaluate_early_cutoff(
            &UnitBuildDigests::new(output_v1, Some(abi_v1)),
            &UnitBuildDigests::new(output_v2, Some(abi_v2)),
        );
        assert_eq!(decision, EarlyCutoffDecision::AbiChangedRebuildRequired);
        assert!(!decision.skip_downstream_compile_units());
        assert!(decision.mark_final_link_consumers_dirty());
        assert!(decision.requires_full_downstream_rebuild());
        assert!(decision.must_rebuild_consumer(DownstreamConsumerKind::AbiCompileOnly));
        assert!(decision.must_rebuild_consumer(DownstreamConsumerKind::FinalLinkConsumer));
    }

    #[test]
    fn changed_output_with_missing_abi_fails_closed() {
        let output_v1 = [0x01; 32];
        let output_v2 = [0x02; 32];
        let abi = AbiInterfaceDigest::from_raw_digest(AbiInterfaceKind::RustRmeta, [0xAA; 32]);

        // Both missing -> fail closed
        assert_eq!(
            evaluate_early_cutoff(&UnitBuildDigests::without_abi(output_v1), &UnitBuildDigests::without_abi(output_v2),),
            EarlyCutoffDecision::AbiChangedRebuildRequired
        );

        // Previous missing -> fail closed
        assert_eq!(
            evaluate_early_cutoff(
                &UnitBuildDigests::without_abi(output_v1),
                &UnitBuildDigests::new(output_v2, Some(abi)),
            ),
            EarlyCutoffDecision::AbiChangedRebuildRequired
        );

        // Current missing -> fail closed
        assert_eq!(
            evaluate_early_cutoff(
                &UnitBuildDigests::new(output_v1, Some(abi)),
                &UnitBuildDigests::without_abi(output_v2),
            ),
            EarlyCutoffDecision::AbiChangedRebuildRequired
        );
    }

    #[test]
    fn changed_output_with_mismatched_abi_kind_fails_closed() {
        let raw = [0x77; 32];
        let rmeta = AbiInterfaceDigest::from_raw_digest(AbiInterfaceKind::RustRmeta, raw);
        let header = AbiInterfaceDigest::from_raw_digest(AbiInterfaceKind::NativeHeader, raw);

        assert_eq!(
            evaluate_early_cutoff(
                &UnitBuildDigests::new([0x01; 32], Some(rmeta)),
                &UnitBuildDigests::new([0x02; 32], Some(header)),
            ),
            EarlyCutoffDecision::AbiChangedRebuildRequired
        );
    }

    #[test]
    fn interface_digest_domain_separates_abi_kinds() {
        let same_bytes = b"shared-interface-bytes";
        let rmeta = AbiInterfaceDigest::from_interface_bytes(AbiInterfaceKind::RustRmeta, same_bytes);
        let header = AbiInterfaceDigest::from_interface_bytes(AbiInterfaceKind::NativeHeader, same_bytes);
        assert_ne!(rmeta.digest_blake3(), header.digest_blake3());
    }

    #[test]
    fn identical_output_with_contradictory_abi_fails_closed() {
        let output = [0x33; 32];
        let abi_a = AbiInterfaceDigest::from_raw_digest(AbiInterfaceKind::RustRmeta, [0xA1; 32]);
        let abi_b = AbiInterfaceDigest::from_raw_digest(AbiInterfaceKind::RustRmeta, [0xB2; 32]);

        assert_eq!(
            evaluate_early_cutoff(
                &UnitBuildDigests::new(output, Some(abi_a)),
                &UnitBuildDigests::new(output, Some(abi_b)),
            ),
            EarlyCutoffDecision::AbiChangedRebuildRequired
        );
    }

    #[test]
    fn raw_early_cutoff_helper_matches_fail_closed_semantics() {
        assert_eq!(
            evaluate_early_cutoff_raw([1; 32], Some([9; 32]), [1; 32], Some([9; 32])),
            EarlyCutoffDecision::ExactOutputMatch
        );
        assert_eq!(
            evaluate_early_cutoff_raw([1; 32], Some([9; 32]), [2; 32], Some([9; 32])),
            EarlyCutoffDecision::AbiEquivalentCutoff
        );
        assert_eq!(
            evaluate_early_cutoff_raw([1; 32], Some([9; 32]), [2; 32], Some([8; 32])),
            EarlyCutoffDecision::AbiChangedRebuildRequired
        );
        assert_eq!(
            evaluate_early_cutoff_raw([1; 32], Some([9; 32]), [2; 32], None),
            EarlyCutoffDecision::AbiChangedRebuildRequired
        );
        assert_eq!(
            evaluate_early_cutoff_raw([1; 32], None, [2; 32], Some([9; 32])),
            EarlyCutoffDecision::AbiChangedRebuildRequired
        );
    }
}
