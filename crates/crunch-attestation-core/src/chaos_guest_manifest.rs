#![forbid(unsafe_code)]

//! Pure `#![no_std]` Zero-Nix Mantle Guest Image Manifest (`chaoscontrol.mantle-guest-image.v1`).
//!
//! Binds pure Mantle-stored guest kernels, initrds, `molten-guest-node`, optional static musl
//! `onixos-rescue` binaries, and optional Fleet TCB CA-store directories via canonical BLAKE3
//! digests with mandatory `nix_free = true` and explicit non-empty `non_claims` (Rising Tide
//! Mandate).

use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::fmt;

use data_encoding::HEXLOWER;
use serde::Deserialize;
use serde::Serialize;

use crate::fleet_seal_gate::ct_eq_32;

/// Canonical schema tag for zero-Nix ChaosControl Mantle guest-image manifests.
pub const MANTLE_GUEST_IMAGE_MANIFEST_SCHEMA_V1: &str = "chaoscontrol.mantle-guest-image.v1";

/// Domain-separation prefix for canonical guest-image `closure_digest_blake3` computation.
pub const MANTLE_GUEST_IMAGE_CLOSURE_DIGEST_DOMAIN_V1: &[u8] = b"chaoscontrol.mantle-guest-image.closure-digest.v1";

/// Byte width of a BLAKE3-256 digest.
pub const GUEST_MANIFEST_BLAKE3_BYTES: usize = 32;

/// Exact lowercase hexadecimal character length of a BLAKE3-256 digest.
pub const GUEST_MANIFEST_BLAKE3_HEX_LEN: usize = 64;

/// Maximum permitted byte length of a store path field in a guest-image manifest.
pub const GUEST_MANIFEST_MAX_PATH_BYTES: usize = 4_096;

/// Maximum permitted number of `non_claims` entries in a guest-image manifest.
pub const GUEST_MANIFEST_MAX_NON_CLAIMS: usize = 128;

/// Maximum permitted byte length of one `non_claims` entry.
pub const GUEST_MANIFEST_MAX_NON_CLAIM_BYTES: usize = 1_024;

/// Permitted `/nix/store/` logical store prefix.
pub const GUEST_MANIFEST_NIX_STORE_PREFIX: &str = "/nix/store/";

/// Permitted `/mantle/store/` logical store prefix.
pub const GUEST_MANIFEST_MANTLE_STORE_PREFIX: &str = "/mantle/store/";

/// All allowed logical store prefixes for guest-image manifest paths.
pub const ALLOWED_GUEST_IMAGE_STORE_PREFIXES: [&str; 2] =
    [GUEST_MANIFEST_NIX_STORE_PREFIX, GUEST_MANIFEST_MANTLE_STORE_PREFIX];

/// All allowed ChaosControl guest-image profile identifiers.
pub const ALLOWED_GUEST_IMAGE_PROFILES: [&str; 4] = [
    "chaoscontrol-three-guest-raft-v1",
    "chaoscontrol-onixos-switch-v1",
    "chaoscontrol-fleet-quorum-v1",
    "chaoscontrol-npkg-tcb-v1",
];

/// All allowed guest-image target architectures.
pub const ALLOWED_GUEST_IMAGE_ARCHES: [&str; 2] = ["x86_64-linux", "aarch64-linux"];

const ASCII_MIN_PRINTABLE: u8 = 0x20;
const ASCII_DEL: u8 = 0x7F;

const _: () = assert!(GUEST_MANIFEST_BLAKE3_BYTES * 2 == GUEST_MANIFEST_BLAKE3_HEX_LEN);

/// Zero-Nix Mantle guest-image manifest (`chaoscontrol.mantle-guest-image.v1`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MantleGuestImageManifest {
    /// Must equal [`MANTLE_GUEST_IMAGE_MANIFEST_SCHEMA_V1`].
    pub schema: String,
    /// Must be one of [`ALLOWED_GUEST_IMAGE_PROFILES`].
    pub profile: String,
    /// Must be one of [`ALLOWED_GUEST_IMAGE_ARCHES`].
    pub target_arch: String,
    /// Must be `true` — fail closed if `false`.
    pub nix_free: bool,
    /// Logical store path to the guest kernel image.
    pub kernel_path: String,
    /// Canonical 64-lowercase-hex BLAKE3 digest of the guest kernel image.
    pub kernel_blake3: String,
    /// Logical store path to the guest initrd archive.
    pub initrd_path: String,
    /// Canonical 64-lowercase-hex BLAKE3 digest of the guest initrd archive.
    pub initrd_blake3: String,
    /// Logical store path to the guest node binary (`molten-guest-node`).
    pub guest_bin_path: String,
    /// Canonical 64-lowercase-hex BLAKE3 digest of the guest node binary.
    pub guest_bin_blake3: String,
    /// Optional logical store path to static musl `onixos-rescue` binary (paired with
    /// `rescue_bin_blake3`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rescue_bin_path: Option<String>,
    /// Optional canonical 64-lowercase-hex BLAKE3 digest of `onixos-rescue` (paired with
    /// `rescue_bin_path`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rescue_bin_blake3: Option<String>,
    /// Optional logical store path to a Fleet Security TCB CA-store directory verified via
    /// `fleet_seal_gate`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet_tcb_ca_dir: Option<String>,
    /// Canonical BLAKE3 digest binding all component digests, `profile`, `target_arch`, `nix_free`,
    /// and optional `fleet_tcb_ca_dir`.
    pub closure_digest_blake3: String,
    /// Explicit non-empty list of scope boundaries / non-claims (Rising Tide Mandate).
    pub non_claims: Vec<String>,
}

/// Decoded, constant-time-verified BLAKE3 digests produced by
/// [`validate_mantle_guest_image_manifest`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ValidatedGuestImageManifest {
    pub kernel_blake3: [u8; GUEST_MANIFEST_BLAKE3_BYTES],
    pub initrd_blake3: [u8; GUEST_MANIFEST_BLAKE3_BYTES],
    pub guest_bin_blake3: [u8; GUEST_MANIFEST_BLAKE3_BYTES],
    pub rescue_bin_blake3: Option<[u8; GUEST_MANIFEST_BLAKE3_BYTES]>,
    pub closure_digest_blake3: [u8; GUEST_MANIFEST_BLAKE3_BYTES],
}

/// Fail-closed validation errors for [`MantleGuestImageManifest`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GuestImageManifestError {
    /// `schema` did not match [`MANTLE_GUEST_IMAGE_MANIFEST_SCHEMA_V1`].
    SchemaMismatch { expected: String, actual: String },
    /// `profile` is not in [`ALLOWED_GUEST_IMAGE_PROFILES`].
    UnsupportedProfile { actual: String },
    /// `target_arch` is not in [`ALLOWED_GUEST_IMAGE_ARCHES`].
    UnsupportedTargetArch { actual: String },
    /// `nix_free` was `false` (zero-Nix invariant violated).
    NixFreeRequired,
    /// `rescue_bin_path` and `rescue_bin_blake3` were not both `Some` or both `None`.
    UnpairedRescueBinary,
    /// A store path field was empty or exceeded [`GUEST_MANIFEST_MAX_PATH_BYTES`].
    InvalidPathLength { field: &'static str, len: usize },
    /// A path or `non_claims` field contained NUL, an ASCII control byte `< 0x20`, or `DEL`.
    ForbiddenControlByte {
        field: &'static str,
        offset: usize,
        byte: u8,
    },
    /// A store path field contained a `..` traversal sequence.
    PathTraversal { field: &'static str, offset: usize },
    /// A store path field did not start with `/nix/store/<non-empty>` or
    /// `/mantle/store/<non-empty>`.
    InvalidStorePathPrefix { field: &'static str, value: String },
    /// A BLAKE3 digest field was not 64 canonical lowercase hex characters.
    InvalidBlake3Hex { field: &'static str, value: String },
    /// A BLAKE3 digest field was all-zero.
    ZeroBlake3Digest { field: &'static str },
    /// `closure_digest_blake3` did not match the recomputed canonical closure digest.
    ClosureDigestMismatch { expected: String, actual: String },
    /// `non_claims` was empty (Rising Tide Mandate requires explicit non-claims).
    EmptyNonClaims,
    /// `non_claims` exceeded [`GUEST_MANIFEST_MAX_NON_CLAIMS`].
    TooManyNonClaims { count: usize },
    /// A `non_claims` entry was empty/whitespace-only or exceeded
    /// [`GUEST_MANIFEST_MAX_NON_CLAIM_BYTES`].
    InvalidNonClaimEntry { index: usize },
}

impl fmt::Display for GuestImageManifestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SchemaMismatch { expected, actual } => {
                write!(formatter, "guest-image manifest schema mismatch: expected '{expected}', got '{actual}'")
            }
            Self::UnsupportedProfile { actual } => {
                write!(formatter, "unsupported guest-image manifest profile '{actual}'")
            }
            Self::UnsupportedTargetArch { actual } => {
                write!(formatter, "unsupported guest-image manifest target_arch '{actual}'")
            }
            Self::NixFreeRequired => {
                formatter.write_str("guest-image manifest requires nix_free=true (zero-Nix invariant)")
            }
            Self::UnpairedRescueBinary => {
                formatter.write_str("rescue_bin_path and rescue_bin_blake3 must either both be set or both be omitted")
            }
            Self::InvalidPathLength { field, len } => {
                write!(
                    formatter,
                    "invalid path length {len} in field '{field}' (must be 1..={GUEST_MANIFEST_MAX_PATH_BYTES})"
                )
            }
            Self::ForbiddenControlByte { field, offset, byte } => {
                write!(formatter, "forbidden control/NUL byte 0x{byte:02x} in field '{field}' at offset {offset}")
            }
            Self::PathTraversal { field, offset } => {
                write!(formatter, "forbidden path traversal '..' in field '{field}' at offset {offset}")
            }
            Self::InvalidStorePathPrefix { field, value } => {
                write!(
                    formatter,
                    "field '{field}' path '{value}' must start with '/nix/store/<entry>' or '/mantle/store/<entry>'"
                )
            }
            Self::InvalidBlake3Hex { field, value } => {
                write!(formatter, "field '{field}' must be 64 canonical lowercase BLAKE3 hex characters: '{value}'")
            }
            Self::ZeroBlake3Digest { field } => {
                write!(formatter, "field '{field}' must not be an all-zero BLAKE3 digest")
            }
            Self::ClosureDigestMismatch { expected, actual } => {
                write!(formatter, "closure_digest_blake3 mismatch: expected '{expected}', got '{actual}'")
            }
            Self::EmptyNonClaims => {
                formatter.write_str("guest-image manifest must declare at least one explicit non-claim")
            }
            Self::TooManyNonClaims { count } => {
                write!(
                    formatter,
                    "guest-image manifest non_claims count {count} exceeds maximum {GUEST_MANIFEST_MAX_NON_CLAIMS}"
                )
            }
            Self::InvalidNonClaimEntry { index } => {
                write!(
                    formatter,
                    "guest-image manifest non_claims[{index}] must be non-empty and <= {GUEST_MANIFEST_MAX_NON_CLAIM_BYTES} bytes"
                )
            }
        }
    }
}

impl core::error::Error for GuestImageManifestError {}

/// Strip an allowed logical store prefix (`/nix/store/` or `/mantle/store/`) from `path`,
/// returning `(prefix, non_empty_remainder)` iff every `/`-separated segment in the remainder is
/// non-empty and neither `.` nor `..`.
#[must_use]
pub fn strip_allowed_store_prefix(path: &str) -> Option<(&'static str, &str)> {
    for prefix in ALLOWED_GUEST_IMAGE_STORE_PREFIXES {
        if let Some(rest) = path.strip_prefix(prefix)
            && !rest.is_empty()
            && rest.split('/').all(|segment| !segment.is_empty() && segment != "." && segment != "..")
        {
            return Some((prefix, rest));
        }
    }
    None
}

/// Compute the canonical 32-byte BLAKE3 closure digest binding `schema`, `profile`, `target_arch`,
/// `nix_free`, `kernel_blake3`, `initrd_blake3`, `guest_bin_blake3`, optional `rescue_bin_blake3`,
/// and optional `fleet_tcb_ca_dir`.
#[must_use]
pub fn compute_guest_image_closure_digest_bytes(
    manifest: &MantleGuestImageManifest,
) -> [u8; GUEST_MANIFEST_BLAKE3_BYTES] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(MANTLE_GUEST_IMAGE_CLOSURE_DIGEST_DOMAIN_V1);
    hasher.update(&[0u8]);
    update_len_prefixed_str(&mut hasher, &manifest.schema);
    update_len_prefixed_str(&mut hasher, &manifest.profile);
    update_len_prefixed_str(&mut hasher, &manifest.target_arch);
    hasher.update(&[u8::from(manifest.nix_free)]);
    update_len_prefixed_str(&mut hasher, &manifest.kernel_blake3);
    update_len_prefixed_str(&mut hasher, &manifest.initrd_blake3);
    update_len_prefixed_str(&mut hasher, &manifest.guest_bin_blake3);
    match manifest.rescue_bin_blake3.as_deref() {
        Some(rescue_blake3) => {
            hasher.update(&[1u8]);
            update_len_prefixed_str(&mut hasher, rescue_blake3);
        }
        None => {
            hasher.update(&[0u8]);
        }
    }
    match manifest.fleet_tcb_ca_dir.as_deref() {
        Some(ca_dir) => {
            hasher.update(&[1u8]);
            update_len_prefixed_str(&mut hasher, ca_dir);
        }
        None => {
            hasher.update(&[0u8]);
        }
    }
    *hasher.finalize().as_bytes()
}

/// Compute the canonical 64-lowercase-hex BLAKE3 closure digest for `manifest`.
#[must_use]
pub fn compute_guest_image_closure_digest(manifest: &MantleGuestImageManifest) -> String {
    let digest = compute_guest_image_closure_digest_bytes(manifest);
    HEXLOWER.encode(&digest)
}

/// Validate a [`MantleGuestImageManifest`] fail-closed and return its decoded BLAKE3 digests.
pub fn validate_mantle_guest_image_manifest(
    manifest: &MantleGuestImageManifest,
) -> Result<ValidatedGuestImageManifest, GuestImageManifestError> {
    if manifest.schema != MANTLE_GUEST_IMAGE_MANIFEST_SCHEMA_V1 {
        return Err(GuestImageManifestError::SchemaMismatch {
            expected: MANTLE_GUEST_IMAGE_MANIFEST_SCHEMA_V1.to_string(),
            actual: manifest.schema.clone(),
        });
    }

    if !ALLOWED_GUEST_IMAGE_PROFILES.contains(&manifest.profile.as_str()) {
        return Err(GuestImageManifestError::UnsupportedProfile {
            actual: manifest.profile.clone(),
        });
    }

    if !ALLOWED_GUEST_IMAGE_ARCHES.contains(&manifest.target_arch.as_str()) {
        return Err(GuestImageManifestError::UnsupportedTargetArch {
            actual: manifest.target_arch.clone(),
        });
    }

    if !manifest.nix_free {
        return Err(GuestImageManifestError::NixFreeRequired);
    }

    validate_store_path("kernel_path", &manifest.kernel_path)?;
    let kernel_blake3 = parse_canonical_blake3("kernel_blake3", &manifest.kernel_blake3)?;

    validate_store_path("initrd_path", &manifest.initrd_path)?;
    let initrd_blake3 = parse_canonical_blake3("initrd_blake3", &manifest.initrd_blake3)?;

    validate_store_path("guest_bin_path", &manifest.guest_bin_path)?;
    let guest_bin_blake3 = parse_canonical_blake3("guest_bin_blake3", &manifest.guest_bin_blake3)?;

    let rescue_bin_blake3 = match (&manifest.rescue_bin_path, &manifest.rescue_bin_blake3) {
        (Some(path), Some(digest_hex)) => {
            validate_store_path("rescue_bin_path", path)?;
            Some(parse_canonical_blake3("rescue_bin_blake3", digest_hex)?)
        }
        (None, None) => None,
        (Some(_), None) | (None, Some(_)) => {
            return Err(GuestImageManifestError::UnpairedRescueBinary);
        }
    };

    if let Some(ca_dir) = manifest.fleet_tcb_ca_dir.as_deref() {
        validate_store_path("fleet_tcb_ca_dir", ca_dir)?;
    }

    validate_non_claims(&manifest.non_claims)?;

    let declared_closure = parse_canonical_blake3("closure_digest_blake3", &manifest.closure_digest_blake3)?;
    let expected_closure = compute_guest_image_closure_digest_bytes(manifest);
    if !ct_eq_32(&declared_closure, &expected_closure) {
        return Err(GuestImageManifestError::ClosureDigestMismatch {
            expected: HEXLOWER.encode(&expected_closure),
            actual: manifest.closure_digest_blake3.clone(),
        });
    }

    Ok(ValidatedGuestImageManifest {
        kernel_blake3,
        initrd_blake3,
        guest_bin_blake3,
        rescue_bin_blake3,
        closure_digest_blake3: declared_closure,
    })
}

fn update_len_prefixed_str(hasher: &mut blake3::Hasher, value: &str) {
    let len = u64::try_from(value.len()).unwrap_or(u64::MAX);
    hasher.update(&len.to_le_bytes());
    hasher.update(value.as_bytes());
}

fn validate_store_path(field: &'static str, path: &str) -> Result<(), GuestImageManifestError> {
    let bytes = path.as_bytes();
    if bytes.is_empty() || bytes.len() > GUEST_MANIFEST_MAX_PATH_BYTES {
        return Err(GuestImageManifestError::InvalidPathLength {
            field,
            len: bytes.len(),
        });
    }

    let mut prev = 0u8;
    for (offset, &byte) in bytes.iter().enumerate() {
        if byte < ASCII_MIN_PRINTABLE || byte == ASCII_DEL {
            return Err(GuestImageManifestError::ForbiddenControlByte { field, offset, byte });
        }
        if prev == b'.' && byte == b'.' {
            return Err(GuestImageManifestError::PathTraversal {
                field,
                offset: offset.saturating_sub(1),
            });
        }
        prev = byte;
    }

    if strip_allowed_store_prefix(path).is_none() {
        return Err(GuestImageManifestError::InvalidStorePathPrefix {
            field,
            value: path.to_string(),
        });
    }

    Ok(())
}

fn parse_canonical_blake3(
    field: &'static str,
    hex: &str,
) -> Result<[u8; GUEST_MANIFEST_BLAKE3_BYTES], GuestImageManifestError> {
    let is_canonical = hex.len() == GUEST_MANIFEST_BLAKE3_HEX_LEN
        && hex.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !is_canonical {
        return Err(GuestImageManifestError::InvalidBlake3Hex {
            field,
            value: hex.to_string(),
        });
    }

    let decoded = HEXLOWER.decode(hex.as_bytes()).map_err(|_| GuestImageManifestError::InvalidBlake3Hex {
        field,
        value: hex.to_string(),
    })?;
    let digest: [u8; GUEST_MANIFEST_BLAKE3_BYTES] =
        decoded.try_into().map_err(|_| GuestImageManifestError::InvalidBlake3Hex {
            field,
            value: hex.to_string(),
        })?;
    if digest == [0u8; GUEST_MANIFEST_BLAKE3_BYTES] {
        return Err(GuestImageManifestError::ZeroBlake3Digest { field });
    }
    Ok(digest)
}

fn validate_non_claims(non_claims: &[String]) -> Result<(), GuestImageManifestError> {
    if non_claims.is_empty() {
        return Err(GuestImageManifestError::EmptyNonClaims);
    }
    if non_claims.len() > GUEST_MANIFEST_MAX_NON_CLAIMS {
        return Err(GuestImageManifestError::TooManyNonClaims {
            count: non_claims.len(),
        });
    }
    for (index, entry) in non_claims.iter().enumerate() {
        if entry.trim().is_empty() || entry.len() > GUEST_MANIFEST_MAX_NON_CLAIM_BYTES {
            return Err(GuestImageManifestError::InvalidNonClaimEntry { index });
        }
        for (offset, &byte) in entry.as_bytes().iter().enumerate() {
            if byte < ASCII_MIN_PRINTABLE || byte == ASCII_DEL {
                return Err(GuestImageManifestError::ForbiddenControlByte {
                    field: "non_claims",
                    offset,
                    byte,
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::vec;

    use super::*;

    fn digest_for(label: &[u8]) -> String {
        blake3::hash(label).to_hex().to_string()
    }

    fn valid_manifest() -> MantleGuestImageManifest {
        let mut manifest = MantleGuestImageManifest {
            schema: MANTLE_GUEST_IMAGE_MANIFEST_SCHEMA_V1.to_string(),
            profile: "chaoscontrol-three-guest-raft-v1".to_string(),
            target_arch: "x86_64-linux".to_string(),
            nix_free: true,
            kernel_path: "/mantle/store/0000000000000000000000000000000a-linux-6.12/bzImage".to_string(),
            kernel_blake3: digest_for(b"kernel-image"),
            initrd_path: "/mantle/store/0000000000000000000000000000000b-initrd/initrd.zst".to_string(),
            initrd_blake3: digest_for(b"initrd-image"),
            guest_bin_path: "/nix/store/0000000000000000000000000000000c-molten-guest-node/bin/molten-guest-node"
                .to_string(),
            guest_bin_blake3: digest_for(b"molten-guest-node"),
            rescue_bin_path: Some(
                "/mantle/store/0000000000000000000000000000000d-onixos-rescue/bin/onixos-rescue".to_string(),
            ),
            rescue_bin_blake3: Some(digest_for(b"onixos-rescue")),
            fleet_tcb_ca_dir: Some("/mantle/store/0000000000000000000000000000000e-noble-fleet-tcb".to_string()),
            closure_digest_blake3: String::new(),
            non_claims: vec![
                "Does not attest live KVM host kernel integrity outside the verified guest artifacts.".to_string(),
                "Does not replace per-campaign deterministic fault-injection seed replay receipts.".to_string(),
            ],
        };
        manifest.closure_digest_blake3 = compute_guest_image_closure_digest(&manifest);
        manifest
    }

    #[test]
    fn valid_manifest_passes_for_all_profiles_arches_and_optional_fields() {
        for profile in ALLOWED_GUEST_IMAGE_PROFILES {
            for arch in ALLOWED_GUEST_IMAGE_ARCHES {
                let mut manifest = valid_manifest();
                manifest.profile = profile.to_string();
                manifest.target_arch = arch.to_string();
                manifest.closure_digest_blake3 = compute_guest_image_closure_digest(&manifest);

                let validated = validate_mantle_guest_image_manifest(&manifest).expect("valid manifest must pass");
                assert_eq!(HEXLOWER.encode(&validated.closure_digest_blake3), manifest.closure_digest_blake3);
                assert!(validated.rescue_bin_blake3.is_some());

                // JSON round-trip preserves exact validity.
                let encoded = serde_json::to_vec(&manifest).expect("serialize manifest");
                let decoded: MantleGuestImageManifest = serde_json::from_slice(&encoded).expect("deserialize manifest");
                assert_eq!(decoded, manifest);
                assert!(validate_mantle_guest_image_manifest(&decoded).is_ok());
            }
        }

        // Omitting optional rescue_bin and fleet_tcb_ca_dir is also valid.
        let mut minimal = valid_manifest();
        minimal.rescue_bin_path = None;
        minimal.rescue_bin_blake3 = None;
        minimal.fleet_tcb_ca_dir = None;
        minimal.closure_digest_blake3 = compute_guest_image_closure_digest(&minimal);
        let validated = validate_mantle_guest_image_manifest(&minimal).expect("minimal manifest must pass");
        assert!(validated.rescue_bin_blake3.is_none());
    }

    #[test]
    fn rejects_unknown_json_field_fail_closed() {
        let manifest = valid_manifest();
        let mut value = serde_json::to_value(&manifest).expect("manifest to json value");
        value
            .as_object_mut()
            .expect("json object")
            .insert("unexpected_field".to_string(), serde_json::json!(true));
        let err = serde_json::from_value::<MantleGuestImageManifest>(value).expect_err("unknown field must fail");
        assert!(format!("{err}").contains("unknown field"));
    }

    #[test]
    fn rejects_nix_free_false() {
        let mut manifest = valid_manifest();
        manifest.nix_free = false;
        manifest.closure_digest_blake3 = compute_guest_image_closure_digest(&manifest);
        assert_eq!(validate_mantle_guest_image_manifest(&manifest), Err(GuestImageManifestError::NixFreeRequired));
    }

    #[test]
    fn rejects_bad_schema_profile_and_target_arch() {
        let mut bad_schema = valid_manifest();
        bad_schema.schema = "chaoscontrol.mantle-guest-image.v2".to_string();
        bad_schema.closure_digest_blake3 = compute_guest_image_closure_digest(&bad_schema);
        assert!(matches!(
            validate_mantle_guest_image_manifest(&bad_schema),
            Err(GuestImageManifestError::SchemaMismatch { .. })
        ));

        let mut bad_profile = valid_manifest();
        bad_profile.profile = "chaoscontrol-unapproved-v9".to_string();
        bad_profile.closure_digest_blake3 = compute_guest_image_closure_digest(&bad_profile);
        assert!(matches!(
            validate_mantle_guest_image_manifest(&bad_profile),
            Err(GuestImageManifestError::UnsupportedProfile { .. })
        ));

        let mut bad_arch = valid_manifest();
        bad_arch.target_arch = "riscv64-linux".to_string();
        bad_arch.closure_digest_blake3 = compute_guest_image_closure_digest(&bad_arch);
        assert!(matches!(
            validate_mantle_guest_image_manifest(&bad_arch),
            Err(GuestImageManifestError::UnsupportedTargetArch { .. })
        ));
    }

    #[test]
    fn rejects_path_traversal_control_chars_and_non_store_prefixes() {
        let mut traversal = valid_manifest();
        traversal.kernel_path = "/mantle/store/abc/../etc/passwd".to_string();
        assert_eq!(
            validate_mantle_guest_image_manifest(&traversal),
            Err(GuestImageManifestError::PathTraversal {
                field: "kernel_path",
                offset: 18
            })
        );

        let mut tcb_traversal = valid_manifest();
        tcb_traversal.fleet_tcb_ca_dir = Some("/nix/store/tcb/../../tmp".to_string());
        assert!(matches!(
            validate_mantle_guest_image_manifest(&tcb_traversal),
            Err(GuestImageManifestError::PathTraversal {
                field: "fleet_tcb_ca_dir",
                ..
            })
        ));

        let mut nul_path = valid_manifest();
        nul_path.initrd_path = "/mantle/store/abc\0initrd".to_string();
        assert_eq!(
            validate_mantle_guest_image_manifest(&nul_path),
            Err(GuestImageManifestError::ForbiddenControlByte {
                field: "initrd_path",
                offset: 17,
                byte: 0
            })
        );

        let mut newline_path = valid_manifest();
        newline_path.guest_bin_path = "/mantle/store/abc\nbin".to_string();
        assert!(matches!(
            validate_mantle_guest_image_manifest(&newline_path),
            Err(GuestImageManifestError::ForbiddenControlByte {
                field: "guest_bin_path",
                ..
            })
        ));

        for bad_prefix in [
            "/tmp/kernel",
            "/nix/store/",
            "/mantle/store/",
            "mantle/store/a",
            "/nix/store//a",
            "/mantle/store/.",
            "/mantle/store/./a",
            "/mantle/store/a/./b",
            "/mantle/store/a/.",
            "/nix/store/a//b",
            "/mantle/store/a/",
        ] {
            let mut m = valid_manifest();
            m.kernel_path = bad_prefix.to_string();
            assert!(
                matches!(
                    validate_mantle_guest_image_manifest(&m),
                    Err(GuestImageManifestError::InvalidStorePathPrefix {
                        field: "kernel_path",
                        ..
                    })
                ),
                "path '{bad_prefix}' must be rejected"
            );
        }
    }

    #[test]
    fn rejects_unpaired_rescue_bin() {
        let mut path_only = valid_manifest();
        path_only.rescue_bin_blake3 = None;
        path_only.closure_digest_blake3 = compute_guest_image_closure_digest(&path_only);
        assert_eq!(
            validate_mantle_guest_image_manifest(&path_only),
            Err(GuestImageManifestError::UnpairedRescueBinary)
        );

        let mut digest_only = valid_manifest();
        digest_only.rescue_bin_path = None;
        digest_only.closure_digest_blake3 = compute_guest_image_closure_digest(&digest_only);
        assert_eq!(
            validate_mantle_guest_image_manifest(&digest_only),
            Err(GuestImageManifestError::UnpairedRescueBinary)
        );
    }

    #[test]
    fn rejects_empty_or_blank_non_claims() {
        let mut empty = valid_manifest();
        empty.non_claims.clear();
        assert_eq!(validate_mantle_guest_image_manifest(&empty), Err(GuestImageManifestError::EmptyNonClaims));

        let mut blank = valid_manifest();
        blank.non_claims = vec!["   ".to_string()];
        assert_eq!(
            validate_mantle_guest_image_manifest(&blank),
            Err(GuestImageManifestError::InvalidNonClaimEntry { index: 0 })
        );
    }

    #[test]
    fn rejects_non_canonical_zero_or_1bit_tampered_closure_digest() {
        let mut upper = valid_manifest();
        upper.kernel_blake3 = upper.kernel_blake3.to_ascii_uppercase();
        assert!(matches!(
            validate_mantle_guest_image_manifest(&upper),
            Err(GuestImageManifestError::InvalidBlake3Hex {
                field: "kernel_blake3",
                ..
            })
        ));

        let mut zero = valid_manifest();
        zero.initrd_blake3 = "0".repeat(GUEST_MANIFEST_BLAKE3_HEX_LEN);
        zero.closure_digest_blake3 = compute_guest_image_closure_digest(&zero);
        assert_eq!(
            validate_mantle_guest_image_manifest(&zero),
            Err(GuestImageManifestError::ZeroBlake3Digest { field: "initrd_blake3" })
        );

        // Flip exactly 1 bit in closure_digest_blake3.
        let mut tampered = valid_manifest();
        let mut raw = HEXLOWER.decode(tampered.closure_digest_blake3.as_bytes()).expect("decode hex");
        raw[31] ^= 0x01;
        tampered.closure_digest_blake3 = HEXLOWER.encode(&raw);
        assert!(matches!(
            validate_mantle_guest_image_manifest(&tampered),
            Err(GuestImageManifestError::ClosureDigestMismatch { .. })
        ));

        // Mutating a component digest without recomputing closure_digest_blake3 fails closed.
        let mut drifted = valid_manifest();
        drifted.guest_bin_blake3 = digest_for(b"tampered-guest-bin");
        assert!(matches!(
            validate_mantle_guest_image_manifest(&drifted),
            Err(GuestImageManifestError::ClosureDigestMismatch { .. })
        ));

        // Stripping or retargeting `fleet_tcb_ca_dir` invalidates `closure_digest_blake3` fail-closed.
        let mut stripped_tcb = valid_manifest();
        stripped_tcb.fleet_tcb_ca_dir = None;
        assert!(matches!(
            validate_mantle_guest_image_manifest(&stripped_tcb),
            Err(GuestImageManifestError::ClosureDigestMismatch { .. })
        ));

        let mut retargeted_tcb = valid_manifest();
        retargeted_tcb.fleet_tcb_ca_dir =
            Some("/mantle/store/0000000000000000000000000000000f-other-fleet-tcb".to_string());
        assert!(matches!(
            validate_mantle_guest_image_manifest(&retargeted_tcb),
            Err(GuestImageManifestError::ClosureDigestMismatch { .. })
        ));
    }
}
