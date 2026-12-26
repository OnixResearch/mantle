//! Nickel 1.18 `lib/source.ncl` Source ADT deserialization, validation, and
//! lowering into `crunch-source-core` observations and fixed-output derivations.
//!
//! Mirrors `lib/source.ncl`:
//! - `'Local { root, include?, exclude? }`
//! - `'Git { url, rev, hash }`
//! - `'Url { url, hash, unpack? }`

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fmt;

use crunch_source_core::Blake3Digest;
use crunch_source_core::GitObjectFormat;
use crunch_source_core::LocatorBoundaryPolicy;
use crunch_source_core::LocatorClass;
use crunch_source_core::MAX_LOCATOR_BYTES;
use crunch_source_core::ProjectionPath;
use crunch_source_core::SnapshotProfile;
use crunch_source_core::SourceDiagnostic;
use crunch_source_core::SourceKind;
use crunch_source_core::SourceObservation;
use crunch_source_core::SourceObservationRequest;
use crunch_source_core::admit_source_observation;
use crunch_source_core::domain_digest;
use nix_compat::nixhash::HashAlgo;
use nix_compat::nixhash::NixHash;
use nix_compat::store_path;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de;
use serde::de::EnumAccess;
use serde::de::MapAccess;
use serde::de::SeqAccess;
use serde::de::VariantAccess;
use serde::de::Visitor;

use crate::error::Error;
use crate::types::CrunchDerivation;
use crate::types::FixedOutput;

/// Upper bound on the number of include or exclude glob patterns admitted on a
/// `'Local` source variant.
pub const MAX_SOURCE_PATTERNS: usize = 256;

/// Maximum byte length accepted for a declared hash string.
const MAX_HASH_BYTES: usize = 256;

/// Snapshot profile assigned to `'Local` Source ADT observations.
pub const SOURCE_ADT_LOCAL_PROFILE: &str = "mantle-source-local";
/// Snapshot profile assigned to `'Git` Source ADT observations.
pub const SOURCE_ADT_GIT_PROFILE: &str = "mantle-source-git";
/// Snapshot profile assigned to flat `'Url` (`unpack = false`) Source ADT observations.
pub const SOURCE_ADT_URL_FLAT_PROFILE: &str = "mantle-source-url-flat";
/// Snapshot profile assigned to unpacked `'Url` (`unpack = true`) Source ADT observations.
pub const SOURCE_ADT_URL_UNPACKED_PROFILE: &str = "mantle-source-url-unpacked";

const LOCAL_SPEC_DIGEST_DOMAIN: &[u8] = b"mantle-source-adt-local-spec-v1\0";
const DECLARED_HASH_DIGEST_DOMAIN: &[u8] = b"mantle-source-adt-declared-hash-v1\0";

const FETCHURL_BUILDER: &str = "builtin:fetchurl";
const FETCH_GIT_SYSTEM: &str = "builtin";
const FETCH_URL_SYSTEM: &str = "x86_64-linux";
const FETCH_ADDRESSING_MODE: &str = "input-addressed";
const DEFAULT_DERIVATION_NAME: &str = "source";

const ARCHIVE_SUFFIXES: [&str; 6] = [".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst", ".tgz", ".txz"];

/// Typed source algebraic data type matching Nickel 1.18 `lib/source.ncl`.
///
/// Deserializes from both direct Nickel `Expr::to_serde()` enum variants
/// (`'Local { ... }`, `'Git { ... }`, `'Url { ... }`) and externally-tagged
/// JSON objects (`{ "Local": ... }`, `{ "Git": ... }`, `{ "Url": ... }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum SourceAdt {
    Local {
        root: String,
        include: Vec<String>,
        exclude: Vec<String>,
    },
    Git {
        url: String,
        rev: String,
        hash: String,
    },
    Url {
        url: String,
        hash: String,
        unpack: bool,
    },
}

struct BoundedPatterns(Vec<String>);

impl<'de> Deserialize<'de> for BoundedPatterns {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PatternsVisitor;

        impl<'de> Visitor<'de> for PatternsVisitor {
            type Value = BoundedPatterns;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an array of relative source pattern strings")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut patterns = Vec::new();
                while let Some(pattern) = seq.next_element::<String>()? {
                    if patterns.len() >= MAX_SOURCE_PATTERNS {
                        return Err(de::Error::custom(format!(
                            "source pattern count exceeds limit of {MAX_SOURCE_PATTERNS}"
                        )));
                    }
                    patterns.push(pattern);
                }
                debug_assert!(patterns.len() <= MAX_SOURCE_PATTERNS);
                Ok(BoundedPatterns(patterns))
            }
        }

        deserializer.deserialize_seq(PatternsVisitor)
    }
}

fn default_local_include() -> BoundedPatterns {
    BoundedPatterns(vec!["**".to_string()])
}

fn default_local_exclude() -> BoundedPatterns {
    BoundedPatterns(Vec::new())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalPayload {
    root: String,
    #[serde(default = "default_local_include")]
    include: BoundedPatterns,
    #[serde(default = "default_local_exclude")]
    exclude: BoundedPatterns,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GitPayload {
    url: String,
    rev: String,
    hash: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UrlPayload {
    url: String,
    hash: String,
    #[serde(default)]
    unpack: bool,
}

impl From<LocalPayload> for SourceAdt {
    fn from(payload: LocalPayload) -> Self {
        Self::Local {
            root: payload.root,
            include: payload.include.0,
            exclude: payload.exclude.0,
        }
    }
}

impl From<GitPayload> for SourceAdt {
    fn from(payload: GitPayload) -> Self {
        Self::Git {
            url: payload.url,
            rev: payload.rev,
            hash: payload.hash,
        }
    }
}

impl From<UrlPayload> for SourceAdt {
    fn from(payload: UrlPayload) -> Self {
        Self::Url {
            url: payload.url,
            hash: payload.hash,
            unpack: payload.unpack,
        }
    }
}

impl<'de> Deserialize<'de> for SourceAdt {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SourceAdtVisitor;

        impl<'de> Visitor<'de> for SourceAdtVisitor {
            type Value = SourceAdt;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a Nickel Source ADT enum variant ('Local, 'Git, 'Url) or externally-tagged object")
            }

            fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
                let (tag, variant): (String, _) = data.variant()?;
                match tag.as_str() {
                    "Local" => variant.newtype_variant::<LocalPayload>().map(SourceAdt::from),
                    "Git" => variant.newtype_variant::<GitPayload>().map(SourceAdt::from),
                    "Url" => variant.newtype_variant::<UrlPayload>().map(SourceAdt::from),
                    other => Err(de::Error::custom(format!(
                        "unknown Source ADT variant '{other}'; expected Local, Git, or Url"
                    ))),
                }
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let Some(tag) = map.next_key::<String>()? else {
                    return Err(de::Error::custom("empty Source ADT object; expected Local, Git, or Url"));
                };
                let parsed = match tag.as_str() {
                    "Local" => SourceAdt::from(map.next_value::<LocalPayload>()?),
                    "Git" => SourceAdt::from(map.next_value::<GitPayload>()?),
                    "Url" => SourceAdt::from(map.next_value::<UrlPayload>()?),
                    other => {
                        return Err(de::Error::custom(format!(
                            "unknown Source ADT variant '{other}'; expected Local, Git, or Url"
                        )));
                    }
                };
                if let Some(extra) = map.next_key::<String>()? {
                    return Err(de::Error::custom(format!(
                        "Source ADT object must contain exactly one variant key, found extra key '{extra}'"
                    )));
                }
                Ok(parsed)
            }
        }

        deserializer.deserialize_any(SourceAdtVisitor)
    }
}

impl SourceAdt {
    /// Return the `crunch-source-core` [`SourceKind`] corresponding to this variant.
    pub fn source_kind(&self) -> SourceKind {
        match self {
            Self::Local { .. } => SourceKind::LocalLogical,
            Self::Git { .. } => SourceKind::Git,
            Self::Url { .. } => SourceKind::FixedUrl,
        }
    }

    /// Map this Source ADT variant to its `crunch-source-core` [`LocatorClass`].
    pub fn to_locator_class(&self) -> LocatorClass {
        match self {
            Self::Local { root, .. } => LocatorClass::LocalLogical { path: root.clone() },
            Self::Git { url, .. } => LocatorClass::GitRemote { remote: url.clone() },
            Self::Url { url, .. } => LocatorClass::FixedUrl { url: url.clone() },
        }
    }

    /// Validate this Source ADT against all Rust and `crunch-source-core`
    /// boundary invariants under the default strict [`LocatorBoundaryPolicy`].
    pub fn validate(&self) -> Result<(), Error> {
        self.validate_with_policy(&LocatorBoundaryPolicy::default())
    }

    /// Validate this Source ADT under an explicit [`LocatorBoundaryPolicy`].
    pub fn validate_with_policy(&self, policy: &LocatorBoundaryPolicy) -> Result<(), Error> {
        let _ = self.to_observation_request_with_policy(policy)?;
        Ok(())
    }

    /// Lower this Source ADT into a validated `crunch-source-core`
    /// [`SourceObservationRequest`] under the default strict [`LocatorBoundaryPolicy`].
    pub fn to_observation_request(&self) -> Result<SourceObservationRequest, Error> {
        self.to_observation_request_with_policy(&LocatorBoundaryPolicy::default())
    }

    /// Lower this Source ADT into a validated `crunch-source-core`
    /// [`SourceObservationRequest`] under an explicit [`LocatorBoundaryPolicy`].
    pub fn to_observation_request_with_policy(
        &self,
        policy: &LocatorBoundaryPolicy,
    ) -> Result<SourceObservationRequest, Error> {
        let (request, _) = self.build_and_admit(None, policy)?;
        Ok(request)
    }

    /// Lower this Source ADT into a validated [`SourceObservationRequest`] using
    /// a caller-measured content payload [`Blake3Digest`].
    pub fn to_observation_request_with_payload(
        &self,
        payload_blake3: Blake3Digest,
        policy: &LocatorBoundaryPolicy,
    ) -> Result<SourceObservationRequest, Error> {
        let (request, _) = self.build_and_admit(Some(payload_blake3), policy)?;
        Ok(request)
    }

    /// Lower and admit this Source ADT into a canonical [`SourceObservation`].
    pub fn admit(&self, policy: &LocatorBoundaryPolicy) -> Result<SourceObservation, Error> {
        let (_, observation) = self.build_and_admit(None, policy)?;
        Ok(observation)
    }

    /// Lower `'Git` and `'Url` Source ADTs into Mantle `builtin:fetchurl`
    /// fixed-output [`CrunchDerivation`]s matching `lib/fetch.ncl`.
    ///
    /// Returns `Ok(None)` for valid `'Local` sources (which are not remote
    /// fixed-output derivations). Always validates the source first so invalid
    /// variants fail closed.
    pub fn to_fixed_output_derivation(&self, name: Option<&str>) -> Result<Option<CrunchDerivation>, Error> {
        self.validate()?;
        match self {
            Self::Local { .. } => Ok(None),
            Self::Git { url, rev, hash } => {
                let parsed_hash = parse_source_hash(hash)?;
                let drv_name = resolve_derivation_name(name, url, true, false)?;
                let mut env = HashMap::with_capacity(3);
                env.insert("url".to_string(), url.clone());
                env.insert("type".to_string(), "git".to_string());
                env.insert("rev".to_string(), rev.clone());
                Ok(Some(CrunchDerivation {
                    name: drv_name,
                    builder: FETCHURL_BUILDER.to_string(),
                    system: FETCH_GIT_SYSTEM.to_string(),
                    args: Vec::new(),
                    outputs: vec!["out".to_string()],
                    dynamic_plan_outputs: Vec::new(),
                    env,
                    inputs: Vec::new(),
                    fixed_output: Some(FixedOutput {
                        hash: hash.clone(),
                        algo: parsed_hash.algo().to_string(),
                        mode: "recursive".to_string(),
                    }),
                    addressing_mode: FETCH_ADDRESSING_MODE.to_string(),
                    provenance: None,
                }))
            }
            Self::Url { url, hash, unpack } => {
                let parsed_hash = parse_source_hash(hash)?;
                let drv_name = resolve_derivation_name(name, url, false, *unpack)?;
                let mut env = HashMap::with_capacity(if *unpack { 2 } else { 1 });
                env.insert("url".to_string(), url.clone());
                if *unpack {
                    env.insert("unpack".to_string(), "1".to_string());
                }
                Ok(Some(CrunchDerivation {
                    name: drv_name,
                    builder: FETCHURL_BUILDER.to_string(),
                    system: FETCH_URL_SYSTEM.to_string(),
                    args: Vec::new(),
                    outputs: vec!["out".to_string()],
                    dynamic_plan_outputs: Vec::new(),
                    env,
                    inputs: Vec::new(),
                    fixed_output: Some(FixedOutput {
                        hash: hash.clone(),
                        algo: parsed_hash.algo().to_string(),
                        mode: if *unpack { "recursive" } else { "flat" }.to_string(),
                    }),
                    addressing_mode: FETCH_ADDRESSING_MODE.to_string(),
                    provenance: None,
                }))
            }
        }
    }

    fn build_and_admit(
        &self,
        payload_override: Option<Blake3Digest>,
        policy: &LocatorBoundaryPolicy,
    ) -> Result<(SourceObservationRequest, SourceObservation), Error> {
        let request = match self {
            Self::Local { root, include, exclude } => {
                let projection = validate_local_root(root)?;
                validate_pattern_list("include", include)?;
                validate_pattern_list("exclude", exclude)?;
                let payload_blake3 = match payload_override {
                    Some(digest) => digest,
                    None => domain_digest(LOCAL_SPEC_DIGEST_DOMAIN, &(root, include, exclude))
                        .map_err(|err| Error::InvalidSource(format!("computing local source spec digest: {err}")))?,
                };
                SourceObservationRequest {
                    kind: SourceKind::LocalLogical,
                    locator: self.to_locator_class(),
                    mutable_ref_hint: None,
                    git_object_format: None,
                    git_revision: None,
                    projection,
                    snapshot_profile: SnapshotProfile {
                        name: SOURCE_ADT_LOCAL_PROFILE.to_string(),
                        version: 1,
                    },
                    payload_blake3,
                }
            }
            Self::Git { url, rev, hash } => {
                validate_locator_url(url)?;
                let object_format = infer_git_object_format(rev)?;
                let git_revision = crunch_source_core::GitRevision::parse(rev).map_err(|_| {
                    Error::InvalidSource(format!(
                        "git revision '{rev}' must be an immutable lowercase 40-char SHA-1 or 64-char SHA-256 hex digest"
                    ))
                })?;
                let parsed_hash = parse_source_hash(hash)?;
                let payload_blake3 = match payload_override {
                    Some(digest) => digest,
                    None => payload_digest_from_hash(&parsed_hash)?,
                };
                SourceObservationRequest {
                    kind: SourceKind::Git,
                    locator: self.to_locator_class(),
                    mutable_ref_hint: None,
                    git_object_format: Some(object_format),
                    git_revision: Some(git_revision),
                    projection: default_source_projection()?,
                    snapshot_profile: SnapshotProfile {
                        name: SOURCE_ADT_GIT_PROFILE.to_string(),
                        version: 1,
                    },
                    payload_blake3,
                }
            }
            Self::Url { url, hash, unpack } => {
                validate_locator_url(url)?;
                let parsed_hash = parse_source_hash(hash)?;
                let payload_blake3 = match payload_override {
                    Some(digest) => digest,
                    None => payload_digest_from_hash(&parsed_hash)?,
                };
                let profile_name = if *unpack {
                    SOURCE_ADT_URL_UNPACKED_PROFILE
                } else {
                    SOURCE_ADT_URL_FLAT_PROFILE
                };
                SourceObservationRequest {
                    kind: SourceKind::FixedUrl,
                    locator: self.to_locator_class(),
                    mutable_ref_hint: None,
                    git_object_format: None,
                    git_revision: None,
                    projection: default_source_projection()?,
                    snapshot_profile: SnapshotProfile {
                        name: profile_name.to_string(),
                        version: 1,
                    },
                    payload_blake3,
                }
            }
        };

        let admission = admit_source_observation(&request, policy);
        let Some(observation) = admission.observation else {
            return Err(Error::InvalidSource(format_diagnostics(&admission.diagnostics)));
        };
        debug_assert!(admission.diagnostics.is_empty());
        debug_assert_eq!(observation.kind, request.kind);
        Ok((request, observation))
    }
}

fn default_source_projection() -> Result<ProjectionPath, Error> {
    ProjectionPath::parse("source").map_err(|diag| Error::InvalidSource(format!("{}: {}", diag.code, diag.message)))
}

fn validate_local_root(root: &str) -> Result<ProjectionPath, Error> {
    if root.is_empty() || root.len() > MAX_LOCATOR_BYTES {
        return Err(Error::InvalidSource(format!(
            "local source root must be non-empty and at most {MAX_LOCATOR_BYTES} bytes"
        )));
    }
    if root == "." {
        return default_source_projection();
    }
    ProjectionPath::parse(root).map_err(|diag| {
        Error::InvalidSource(format!("invalid local source root '{root}' ({}): {}", diag.code, diag.message))
    })
}

fn validate_pattern_list(field: &str, patterns: &[String]) -> Result<(), Error> {
    if patterns.len() > MAX_SOURCE_PATTERNS {
        return Err(Error::InvalidSource(format!(
            "local source '{field}' pattern count {} exceeds limit of {MAX_SOURCE_PATTERNS}",
            patterns.len()
        )));
    }
    for pattern in patterns {
        if pattern.is_empty() || pattern.len() > MAX_LOCATOR_BYTES {
            return Err(Error::InvalidSource(format!(
                "local source '{field}' pattern must be non-empty and at most {MAX_LOCATOR_BYTES} bytes"
            )));
        }
        ProjectionPath::parse(pattern).map_err(|diag| {
            Error::InvalidSource(format!(
                "invalid local source '{field}' pattern '{pattern}' ({}): {}",
                diag.code, diag.message
            ))
        })?;
    }
    Ok(())
}

fn validate_locator_url(url: &str) -> Result<(), Error> {
    if url.is_empty() || url.len() > MAX_LOCATOR_BYTES {
        return Err(Error::InvalidSource(format!(
            "source url must be non-empty and at most {MAX_LOCATOR_BYTES} bytes"
        )));
    }
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .or_else(|| url.strip_prefix("file://"))
        .ok_or_else(|| {
            Error::InvalidSource(format!("source url must start with http://, https://, or file://: '{url}'"))
        })?;
    if rest.is_empty() {
        return Err(Error::InvalidSource(format!("source url is missing host or path after scheme: '{url}'")));
    }
    if url.bytes().any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace()) {
        return Err(Error::InvalidSource("source url must not contain whitespace or control characters".to_string()));
    }
    Ok(())
}

fn infer_git_object_format(rev: &str) -> Result<GitObjectFormat, Error> {
    match rev.len() {
        40 => Ok(GitObjectFormat::Sha1),
        64 => Ok(GitObjectFormat::Sha256),
        _ => Err(Error::InvalidSource(format!(
            "git revision '{rev}' must be an immutable lowercase 40-char SHA-1 or 64-char SHA-256 hex digest"
        ))),
    }
}

fn parse_source_hash(hash: &str) -> Result<NixHash, Error> {
    if hash.is_empty() || hash.len() > MAX_HASH_BYTES {
        return Err(Error::InvalidHash(format!("source hash must be non-empty and at most {MAX_HASH_BYTES} bytes")));
    }
    if hash.contains('-') {
        return NixHash::from_sri(hash).map_err(|err| Error::InvalidHash(format!("{hash}: {err}")));
    }
    let digest_bytes = data_encoding::HEXLOWER
        .decode(hash.as_bytes())
        .map_err(|err| Error::InvalidHash(format!("{hash}: {err}")))?;
    let algo = match digest_bytes.len() {
        16 => HashAlgo::Md5,
        20 => HashAlgo::Sha1,
        32 => HashAlgo::Sha256,
        64 => HashAlgo::Sha512,
        other => {
            return Err(Error::InvalidHash(format!(
                "{hash}: unsupported hex digest length {other} bytes (expected 16, 20, 32, or 64)"
            )));
        }
    };
    NixHash::from_algo_and_digest(algo, &digest_bytes).map_err(|err| Error::InvalidHash(format!("{hash}: {err}")))
}

fn payload_digest_from_hash(nix_hash: &NixHash) -> Result<Blake3Digest, Error> {
    if let NixHash::Blake3(bytes) = nix_hash {
        let hex = data_encoding::HEXLOWER.encode(bytes);
        return Blake3Digest::parse(hex)
            .map_err(|err| Error::InvalidHash(format!("encoding blake3 payload digest: {err}")));
    }
    let canonical_sri = nix_hash.to_sri_string();
    domain_digest(DECLARED_HASH_DIGEST_DOMAIN, &canonical_sri)
        .map_err(|err| Error::InvalidHash(format!("hashing declared source digest: {err}")))
}

fn resolve_derivation_name(
    explicit_name: Option<&str>,
    url: &str,
    is_git: bool,
    unpack: bool,
) -> Result<String, Error> {
    if let Some(explicit) = explicit_name {
        store_path::validate_name(explicit.as_bytes())
            .map_err(|err| Error::InvalidSource(format!("invalid derivation name '{explicit}': {err}")))?;
        return Ok(explicit.to_string());
    }
    let path_without_query = url.split(['?', '#']).next().unwrap_or(url).trim_end_matches('/');
    let mut candidate = path_without_query.rsplit('/').next().unwrap_or(DEFAULT_DERIVATION_NAME);
    if is_git {
        if let Some(stripped) = candidate.strip_suffix(".git") {
            candidate = stripped;
        }
    } else if unpack {
        for suffix in ARCHIVE_SUFFIXES {
            if let Some(stripped) = candidate.strip_suffix(suffix) {
                candidate = stripped;
                break;
            }
        }
    }
    let sanitized: String = candidate
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.' | '_' | '?' | '=') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = sanitized.trim_start_matches('.');
    let final_name = if trimmed.is_empty() || store_path::validate_name(trimmed.as_bytes()).is_err() {
        DEFAULT_DERIVATION_NAME.to_string()
    } else {
        trimmed.to_string()
    };
    debug_assert!(store_path::validate_name(final_name.as_bytes()).is_ok());
    Ok(final_name)
}

fn format_diagnostics(diagnostics: &[SourceDiagnostic]) -> String {
    if diagnostics.is_empty() {
        return "source observation rejected".to_string();
    }
    diagnostics
        .iter()
        .map(|diag| format!("{} ({}): {}", diag.code, diag.subject, diag.message))
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use crunch_source_core::MAX_PROJECTION_COMPONENTS;
    use nix_compat::nixhash::CAHash;

    use super::*;
    use crate::ConversionCache;
    use crate::convert;

    const SAMPLE_SHA1_REV: &str = "0123456789abcdef0123456789abcdef01234567";
    const SAMPLE_SHA256_REV: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SAMPLE_SHA256_SRI: &str = "sha256-Q3QXOoy+iN4VK2CflvRulYvPZXYgF0dO7FoF7CvWFTA=";
    const SAMPLE_BLAKE3_SRI: &str = "blake3-Q3QXOoy+iN4VK2CflvRulYvPZXYgF0dO7FoF7CvWFTA=";

    #[test]
    fn json_externally_tagged_roundtrip_all_variants() {
        let local_json = r#"{ "Local": { "root": "src", "include": ["**/*.rs"], "exclude": ["target/**"] } }"#;
        let local: SourceAdt = serde_json::from_str(local_json).unwrap();
        assert_eq!(local, SourceAdt::Local {
            root: "src".to_string(),
            include: vec!["**/*.rs".to_string()],
            exclude: vec!["target/**".to_string()],
        });
        assert_eq!(serde_json::from_str::<SourceAdt>(&serde_json::to_string(&local).unwrap()).unwrap(), local);

        let local_defaults: SourceAdt = serde_json::from_str(r#"{ "Local": { "root": "." } }"#).unwrap();
        assert_eq!(local_defaults, SourceAdt::Local {
            root: ".".to_string(),
            include: vec!["**".to_string()],
            exclude: Vec::new(),
        });

        let git_json = format!(
            r#"{{ "Git": {{ "url": "https://example.com/repo.git", "rev": "{SAMPLE_SHA1_REV}", "hash": "{SAMPLE_SHA256_SRI}" }} }}"#
        );
        let git: SourceAdt = serde_json::from_str(&git_json).unwrap();
        assert_eq!(git.source_kind(), SourceKind::Git);
        assert_eq!(serde_json::from_str::<SourceAdt>(&serde_json::to_string(&git).unwrap()).unwrap(), git);

        let url_json =
            format!(r#"{{ "Url": {{ "url": "https://example.com/a.tar.gz", "hash": "{SAMPLE_BLAKE3_SRI}" }} }}"#);
        let url: SourceAdt = serde_json::from_str(&url_json).unwrap();
        assert_eq!(url, SourceAdt::Url {
            url: "https://example.com/a.tar.gz".to_string(),
            hash: SAMPLE_BLAKE3_SRI.to_string(),
            unpack: false,
        });
    }

    #[test]
    fn deserialization_rejects_unknown_variant_multi_key_and_excess_patterns() {
        let err = serde_json::from_str::<SourceAdt>(r#"{ "Hg": { "url": "https://example.com" } }"#).unwrap_err();
        assert!(err.to_string().contains("unknown Source ADT variant"), "{err}");

        let err = serde_json::from_str::<SourceAdt>(
            r#"{ "Local": { "root": "src" }, "Url": { "url": "https://example.com/a", "hash": "sha256-Q3QXOoy+iN4VK2CflvRulYvPZXYgF0dO7FoF7CvWFTA=" } }"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("exactly one variant key"), "{err}");

        let too_many = vec!["src/**/*.rs"; MAX_SOURCE_PATTERNS + 1];
        let err = serde_json::from_value::<SourceAdt>(serde_json::json!({
            "Local": { "root": "src", "include": too_many }
        }))
        .unwrap_err();
        assert!(err.to_string().contains("exceeds limit"), "{err}");
    }

    #[test]
    fn local_lowers_to_admissible_observation_and_returns_none_for_fod() {
        let local = SourceAdt::Local {
            root: "src".to_string(),
            include: vec!["**/*.rs".to_string()],
            exclude: vec!["target/**".to_string()],
        };
        assert_eq!(local.to_locator_class(), LocatorClass::LocalLogical {
            path: "src".to_string()
        });
        let request = local.to_observation_request().expect("valid local source lowers");
        assert_eq!(request.kind, SourceKind::LocalLogical);
        assert_eq!(request.projection.as_string(), "src");
        assert_eq!(request.snapshot_profile.name, SOURCE_ADT_LOCAL_PROFILE);
        assert!(request.git_revision.is_none());
        assert!(request.git_object_format.is_none());

        let admitted = local.admit(&LocatorBoundaryPolicy::default()).expect("local admits");
        assert_eq!(admitted.observation_blake3.as_str().len(), 64);
        assert!(local.to_fixed_output_derivation(None).unwrap().is_none());

        // Dot root maps cleanly to "source" projection while keeping "." locator path.
        let dot_local = SourceAdt::Local {
            root: ".".to_string(),
            include: vec!["**".to_string()],
            exclude: Vec::new(),
        };
        let dot_req = dot_local.to_observation_request().expect("dot root lowers");
        assert_eq!(dot_req.locator, LocatorClass::LocalLogical { path: ".".to_string() });
        assert_eq!(dot_req.projection.as_string(), "source");
    }

    #[test]
    fn git_lowers_to_observation_and_convertible_fod() {
        let git_sha1 = SourceAdt::Git {
            url: "https://example.com/repo.git".to_string(),
            rev: SAMPLE_SHA1_REV.to_string(),
            hash: SAMPLE_SHA256_SRI.to_string(),
        };
        let req = git_sha1.to_observation_request().expect("sha1 git lowers");
        assert_eq!(req.kind, SourceKind::Git);
        assert_eq!(req.locator, LocatorClass::GitRemote {
            remote: "https://example.com/repo.git".to_string()
        });
        assert_eq!(req.git_object_format, Some(GitObjectFormat::Sha1));
        assert_eq!(req.git_revision.as_deref(), Some(SAMPLE_SHA1_REV));

        let drv = git_sha1.to_fixed_output_derivation(None).unwrap().expect("git produces FOD");
        assert_eq!(drv.name, "repo");
        assert_eq!(drv.builder, "builtin:fetchurl");
        assert_eq!(drv.system, "builtin");
        assert_eq!(drv.addressing_mode, "input-addressed");
        assert_eq!(drv.env.get("url").map(String::as_str), Some("https://example.com/repo.git"));
        assert_eq!(drv.env.get("type").map(String::as_str), Some("git"));
        assert_eq!(drv.env.get("rev").map(String::as_str), Some(SAMPLE_SHA1_REV));
        let fo = drv.fixed_output.as_ref().unwrap();
        assert_eq!(fo.algo, "sha256");
        assert_eq!(fo.mode, "recursive");

        let mut cache = ConversionCache::default();
        let (_drv_path, nix_drv) = convert(&drv, &mut cache).expect("git FOD converts cleanly");
        assert!(matches!(nix_drv.outputs["out"].ca_hash, Some(CAHash::Nar(NixHash::Sha256(_)))));

        // SHA-256 git revision + BLAKE3 SRI hash directly populates payload_blake3 with the decoded digest.
        let git_sha256 = SourceAdt::Git {
            url: "https://example.com/repo.git".to_string(),
            rev: SAMPLE_SHA256_REV.to_string(),
            hash: SAMPLE_BLAKE3_SRI.to_string(),
        };
        let req256 = git_sha256.to_observation_request().expect("sha256 git lowers");
        assert_eq!(req256.git_object_format, Some(GitObjectFormat::Sha256));
        let NixHash::Blake3(expected_bytes) = NixHash::from_sri(SAMPLE_BLAKE3_SRI).unwrap() else {
            panic!("expected blake3 hash");
        };
        assert_eq!(req256.payload_blake3.as_str(), data_encoding::HEXLOWER.encode(&expected_bytes));
    }

    #[test]
    fn url_lowers_to_observation_and_convertible_fod_for_flat_and_unpacked() {
        let unpacked = SourceAdt::Url {
            url: "https://example.com/a.tar.gz".to_string(),
            hash: SAMPLE_BLAKE3_SRI.to_string(),
            unpack: true,
        };
        let req_unpacked = unpacked.to_observation_request().expect("unpacked url lowers");
        assert_eq!(req_unpacked.kind, SourceKind::FixedUrl);
        assert_eq!(req_unpacked.snapshot_profile.name, SOURCE_ADT_URL_UNPACKED_PROFILE);

        let drv_unpacked = unpacked.to_fixed_output_derivation(None).unwrap().expect("url produces FOD");
        assert_eq!(drv_unpacked.name, "a");
        assert_eq!(drv_unpacked.builder, "builtin:fetchurl");
        assert_eq!(drv_unpacked.system, "x86_64-linux");
        assert_eq!(drv_unpacked.env.get("unpack").map(String::as_str), Some("1"));
        assert_eq!(drv_unpacked.fixed_output.as_ref().unwrap().algo, "blake3");
        assert_eq!(drv_unpacked.fixed_output.as_ref().unwrap().mode, "recursive");

        let mut cache = ConversionCache::default();
        let (_drv_path, nix_unpacked) = convert(&drv_unpacked, &mut cache).expect("unpacked url FOD converts");
        assert!(matches!(nix_unpacked.outputs["out"].ca_hash, Some(CAHash::Nar(NixHash::Blake3(_)))));

        let flat = SourceAdt::Url {
            url: "https://example.com/a.tar.gz".to_string(),
            hash: "0000000000000000000000000000000000000000000000000000000000000000".to_string(),
            unpack: false,
        };
        let req_flat = flat.to_observation_request().expect("flat hex url lowers");
        assert_eq!(req_flat.snapshot_profile.name, SOURCE_ADT_URL_FLAT_PROFILE);
        assert_ne!(
            unpacked.admit(&LocatorBoundaryPolicy::default()).unwrap().observation_blake3,
            flat.admit(&LocatorBoundaryPolicy::default()).unwrap().observation_blake3
        );

        let drv_flat = flat.to_fixed_output_derivation(Some("custom-archive")).unwrap().unwrap();
        assert_eq!(drv_flat.name, "custom-archive");
        assert!(!drv_flat.env.contains_key("unpack"));
        assert_eq!(drv_flat.fixed_output.as_ref().unwrap().algo, "sha256");
        assert_eq!(drv_flat.fixed_output.as_ref().unwrap().mode, "flat");
        let (_drv_path, nix_flat) = convert(&drv_flat, &mut cache).expect("flat url FOD converts");
        assert!(matches!(nix_flat.outputs["out"].ca_hash, Some(CAHash::Flat(NixHash::Sha256(_)))));
    }

    #[test]
    fn negative_controls_fail_closed_at_rust_boundary() {
        let invalid_cases: Vec<(&str, SourceAdt)> = vec![
            ("empty local root", SourceAdt::Local {
                root: String::new(),
                include: vec!["**".to_string()],
                exclude: Vec::new(),
            }),
            ("traversal local root", SourceAdt::Local {
                root: "../escape".to_string(),
                include: vec!["**".to_string()],
                exclude: Vec::new(),
            }),
            ("nested traversal local root", SourceAdt::Local {
                root: "a/../b".to_string(),
                include: vec!["**".to_string()],
                exclude: Vec::new(),
            }),
            ("absolute local root", SourceAdt::Local {
                root: "/etc/passwd".to_string(),
                include: vec!["**".to_string()],
                exclude: Vec::new(),
            }),
            ("backslash local root", SourceAdt::Local {
                root: "a\\b".to_string(),
                include: vec!["**".to_string()],
                exclude: Vec::new(),
            }),
            ("excess projection components", SourceAdt::Local {
                root: vec!["a"; MAX_PROJECTION_COMPONENTS + 1].join("/"),
                include: vec!["**".to_string()],
                exclude: Vec::new(),
            }),
            ("traversal include pattern", SourceAdt::Local {
                root: "src".to_string(),
                include: vec!["../secret/**".to_string()],
                exclude: Vec::new(),
            }),
            ("absolute exclude pattern", SourceAdt::Local {
                root: "src".to_string(),
                include: vec!["**".to_string()],
                exclude: vec!["/tmp/**".to_string()],
            }),
            ("secret query token on url", SourceAdt::Url {
                url: "https://example.com/a.tar.gz?token=abc".to_string(),
                hash: SAMPLE_SHA256_SRI.to_string(),
                unpack: false,
            }),
            ("secret query key on git", SourceAdt::Git {
                url: "https://example.com/repo.git?key=secret".to_string(),
                rev: SAMPLE_SHA1_REV.to_string(),
                hash: SAMPLE_SHA256_SRI.to_string(),
            }),
            ("userinfo on url", SourceAdt::Url {
                url: "https://user:pass@example.com/a.tar.gz".to_string(),
                hash: SAMPLE_SHA256_SRI.to_string(),
                unpack: false,
            }),
            ("fragment on url", SourceAdt::Url {
                url: "https://example.com/a.tar.gz#section".to_string(),
                hash: SAMPLE_SHA256_SRI.to_string(),
                unpack: false,
            }),
            ("unsupported scheme", SourceAdt::Url {
                url: "ftp://example.com/a.tar.gz".to_string(),
                hash: SAMPLE_SHA256_SRI.to_string(),
                unpack: false,
            }),
            ("mutable git rev", SourceAdt::Git {
                url: "https://example.com/repo.git".to_string(),
                rev: "main".to_string(),
                hash: SAMPLE_SHA256_SRI.to_string(),
            }),
            ("uppercase git rev", SourceAdt::Git {
                url: "https://example.com/repo.git".to_string(),
                rev: SAMPLE_SHA1_REV.to_ascii_uppercase(),
                hash: SAMPLE_SHA256_SRI.to_string(),
            }),
            ("bad sri hash", SourceAdt::Url {
                url: "https://example.com/a.tar.gz".to_string(),
                hash: "sha256-not-valid-base64!!!".to_string(),
                unpack: false,
            }),
            ("truncated hex hash", SourceAdt::Url {
                url: "https://example.com/a.tar.gz".to_string(),
                hash: "deadbeef".to_string(),
                unpack: false,
            }),
        ];

        for (label, source) in invalid_cases {
            assert!(source.validate().is_err(), "validate() must reject: {label}");
            assert!(source.to_observation_request().is_err(), "to_observation_request() must reject: {label}");
            assert!(
                source.to_fixed_output_derivation(None).is_err(),
                "to_fixed_output_derivation() must reject: {label}"
            );
        }
    }

    #[test]
    fn explicit_invalid_derivation_name_fails_closed() {
        let url = SourceAdt::Url {
            url: "https://example.com/a.tar.gz".to_string(),
            hash: SAMPLE_SHA256_SRI.to_string(),
            unpack: false,
        };
        assert!(url.to_fixed_output_derivation(Some("")).is_err());
        assert!(url.to_fixed_output_derivation(Some("../escape")).is_err());
        assert!(url.to_fixed_output_derivation(Some("a/b")).is_err());
    }
}
