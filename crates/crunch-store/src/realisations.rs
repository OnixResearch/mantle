//! Nix Content-Addressed (CA) Realisations (`.doi`) format, signing, verification,
//! binary cache transport (`/realisations/<drv_output_id>.doi`), and `CaMappings` bridge.
//!
//! A Nix binary cache stores CA derivation realisations as JSON documents under
//! `realisations/<url-encoded-drv-output-id>.doi`:
//! ```json
//! {
//!   "id": "sha256:0123...!<outputName>",
//!   "outPath": "<32-char-nixbase32-hash>-<name>",
//!   "signatures": [
//!     "cache.example.org-1:<base64-ed25519-signature>"
//!   ],
//!   "dependentRealisations": {
//!     "sha256:...!<depOutput>": "<32-char-nixbase32-hash>-<depName>"
//!   }
//! }
//! ```

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use nix_compat::narinfo::SignatureRef;
use nix_compat::narinfo::SigningKey;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::store_path::StorePathRef;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest as _;
use sha2::Sha256;

use crate::CaMappings;
use crate::Error;
use crate::handle::StoreHandle;
use crate::push::PushTarget;
use crate::push::S3Credentials;

/// Fingerprint prefix for Nix CA realisations.
pub const REALISATION_FINGERPRINT_PREFIX: &str = "1;realisation;";

/// Maximum `.doi` payload size accepted from disk or network (1 MiB).
pub const MAX_DOI_BYTES: usize = 1024 * 1024;

/// Maximum dependent realisations allowed in a single `.doi` record.
pub const MAX_DEPENDENT_REALISATIONS: usize = 10_000;

/// Maximum signatures allowed in a single `.doi` record.
pub const MAX_REALISATION_SIGNATURES: usize = 64;

/// Parsed Nix CA derivation output identifier: `<drv_hash>!<output_name>`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DrvOutputId {
    pub drv_hash: String,
    pub output_name: String,
}

impl DrvOutputId {
    /// Construct and validate a `DrvOutputId` from hash string (e.g. `sha256:<hex>`) and output name.
    pub fn new(drv_hash: impl Into<String>, output_name: impl Into<String>) -> Result<Self, Error> {
        let id = Self {
            drv_hash: drv_hash.into(),
            output_name: output_name.into(),
        };
        id.validate()?;
        Ok(id)
    }

    /// Construct a `DrvOutputId` from raw 32-byte SHA-256 derivation modulo hash and output name.
    pub fn from_sha256(drv_hash: &[u8; 32], output_name: &str) -> Result<Self, Error> {
        let hex = data_encoding::HEXLOWER.encode(drv_hash);
        Self::new(format!("sha256:{hex}"), output_name)
    }

    /// Deterministically derive a `DrvOutputId` from an absolute `.drv` store path and output name.
    pub fn from_drv_path(drv_path_abs: &str, output_name: &str) -> Result<Self, Error> {
        let digest: [u8; 32] = Sha256::digest(drv_path_abs.as_bytes()).into();
        Self::from_sha256(&digest, output_name)
    }

    /// Parse `<drv_hash>!<output_name>`.
    pub fn parse(input: &str) -> Result<Self, Error> {
        let Some((drv_hash, output_name)) = input.split_once('!') else {
            return Err(Error::Cache(format!("invalid realisation id '{input}': missing '!' separator")));
        };
        Self::new(drv_hash, output_name)
    }

    /// Validate that both hash and output name are well-formed and free of path/framing injection chars.
    pub fn validate(&self) -> Result<(), Error> {
        if self.drv_hash.is_empty() || self.output_name.is_empty() {
            return Err(Error::Cache("realisation id hash and output name must be non-empty".to_string()));
        }
        let Some((algo, digest)) = self.drv_hash.split_once(':') else {
            return Err(Error::Cache(format!(
                "invalid realisation drv hash '{}': expected '<algo>:<digest>'",
                self.drv_hash
            )));
        };
        if algo.is_empty()
            || digest.is_empty()
            || !algo.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || !digest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'+' || b == b'/')
        {
            return Err(Error::Cache(format!("invalid realisation drv hash '{}': illegal characters", self.drv_hash)));
        }
        if self.drv_hash.contains('/') || self.drv_hash.contains("..") {
            return Err(Error::Cache(format!(
                "invalid realisation drv hash '{}': path separator not allowed",
                self.drv_hash
            )));
        }
        if self.output_name == "."
            || self.output_name == ".."
            || !self
                .output_name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'))
        {
            return Err(Error::Cache(format!("invalid realisation output name '{}'", self.output_name)));
        }
        Ok(())
    }

    /// Format as Nix canonical `<drv_hash>!<output_name>`.
    pub fn as_canonical_string(&self) -> String {
        format!("{}!{}", self.drv_hash, self.output_name)
    }
}

impl std::fmt::Display for DrvOutputId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}!{}", self.drv_hash, self.output_name)
    }
}

/// Nix Content-Addressed Realisation (`.doi`) record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Realisation {
    /// Derivation output ID (`<drv_hash>!<output_name>`).
    pub id: String,
    /// Realised store path basename (`<32-char-nixbase32-hash>-<name>`).
    #[serde(rename = "outPath")]
    pub out_path: String,
    /// Ed25519 signatures in Nix `key-name:<base64>` format.
    #[serde(default)]
    pub signatures: Vec<String>,
    /// Dependent CA realisations (`drv_output_id -> out_path`).
    #[serde(default, rename = "dependentRealisations")]
    pub dependent_realisations: BTreeMap<String, String>,
}

impl Realisation {
    /// Create a new unsigned `Realisation`.
    pub fn new(id: impl Into<String>, out_path: impl Into<String>) -> Result<Self, Error> {
        let realisation = Self {
            id: id.into(),
            out_path: out_path.into(),
            signatures: Vec::new(),
            dependent_realisations: BTreeMap::new(),
        };
        realisation.validate()?;
        Ok(realisation)
    }

    /// Build a `Realisation` from a `CaMappings` resolved absolute path (`<store_dir>/<hash>-<name>`).
    pub fn from_ca_mapping(drv_output_id: &str, ca_path_abs: &str, store_dir: &str) -> Result<Self, Error> {
        let basename = normalize_store_path_basename(ca_path_abs, store_dir)?;
        Self::new(drv_output_id, basename)
    }

    /// Validate structural integrity, store-path syntax, and bounds.
    pub fn validate(&self) -> Result<(), Error> {
        DrvOutputId::parse(&self.id)?;
        validate_store_path_basename(&self.out_path)?;
        if self.signatures.len() > MAX_REALISATION_SIGNATURES {
            return Err(Error::Cache(format!(
                "realisation {} exceeds signature limit of {MAX_REALISATION_SIGNATURES}",
                self.id
            )));
        }
        if self.dependent_realisations.len() > MAX_DEPENDENT_REALISATIONS {
            return Err(Error::Cache(format!(
                "realisation {} exceeds dependentRealisations limit of {MAX_DEPENDENT_REALISATIONS}",
                self.id
            )));
        }
        for (dep_id, dep_out_path) in &self.dependent_realisations {
            DrvOutputId::parse(dep_id)?;
            validate_store_path_basename(dep_out_path)?;
        }
        Ok(())
    }

    /// Compute the deterministic signing fingerprint:
    /// `1;realisation;<id>;<out_path>;<dep_id_1>=<dep_out_1>,<dep_id_2>=<dep_out_2>`
    pub fn fingerprint(&self) -> String {
        let mut fp = String::with_capacity(
            REALISATION_FINGERPRINT_PREFIX.len()
                + self.id.len()
                + self.out_path.len()
                + 2
                + self.dependent_realisations.len().saturating_mul(96),
        );
        fp.push_str(REALISATION_FINGERPRINT_PREFIX);
        fp.push_str(&self.id);
        fp.push(';');
        fp.push_str(&self.out_path);
        fp.push(';');
        for (index, (dep_id, dep_out_path)) in self.dependent_realisations.iter().enumerate() {
            if index > 0 {
                fp.push(',');
            }
            fp.push_str(dep_id);
            fp.push('=');
            fp.push_str(dep_out_path);
        }
        fp
    }

    /// Sign this realisation with a Nix-format Ed25519 `SigningKey`.
    pub fn sign(&mut self, signing_key: &SigningKey<ed25519_dalek::SigningKey>) -> Result<(), Error> {
        self.validate()?;
        let fp = self.fingerprint();
        let sig = signing_key.sign(fp.as_bytes()).to_string();
        if !self.signatures.contains(&sig) {
            if self.signatures.len() >= MAX_REALISATION_SIGNATURES {
                return Err(Error::Cache(format!(
                    "realisation {} exceeds signature limit of {MAX_REALISATION_SIGNATURES}",
                    self.id
                )));
            }
            self.signatures.push(sig);
        }
        Ok(())
    }

    /// Verify signatures against `trusted_keys`. Returns the first matching trusted key name, or `None`.
    pub fn verify_any(&self, trusted_keys: &[VerifyingKey]) -> Result<Option<String>, Error> {
        self.validate()?;
        let fp = self.fingerprint();
        for sig_str in &self.signatures {
            let Ok(sig) = SignatureRef::parse(sig_str) else {
                continue;
            };
            for key in trusted_keys {
                if key.verify(&fp, &sig) {
                    return Ok(Some(key.name().to_string()));
                }
            }
        }
        Ok(None)
    }

    /// Verify that at least one signature matches `trusted_keys`, failing closed otherwise.
    pub fn verify_required(&self, trusted_keys: &[VerifyingKey]) -> Result<String, Error> {
        if trusted_keys.is_empty() {
            return Err(Error::Cache(format!(
                "realisation {} verification failed: no trusted public keys configured",
                self.id
            )));
        }
        self.verify_any(trusted_keys)?.ok_or_else(|| {
            Error::Cache(format!("realisation {} has no valid signature matching trusted public keys", self.id))
        })
    }

    /// Serialize to Nix `.doi` JSON bytes.
    pub fn to_json_bytes(&self) -> Result<Vec<u8>, Error> {
        self.validate()?;
        serde_json::to_vec(self).map_err(|e| Error::Export(format!("serializing realisation {}: {e}", self.id)))
    }

    /// Serialize to Nix `.doi` JSON string.
    pub fn to_json_string(&self) -> Result<String, Error> {
        self.validate()?;
        serde_json::to_string(self).map_err(|e| Error::Export(format!("serializing realisation {}: {e}", self.id)))
    }

    /// Parse and validate a Nix `.doi` JSON document.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_DOI_BYTES {
            return Err(Error::Cache(format!(
                "realisation .doi payload ({} bytes) exceeds limit of {MAX_DOI_BYTES} bytes",
                bytes.len()
            )));
        }
        let realisation: Self =
            serde_json::from_slice(bytes).map_err(|e| Error::Cache(format!("parsing realisation .doi JSON: {e}")))?;
        realisation.validate()?;
        Ok(realisation)
    }

    /// Parse and validate a Nix `.doi` JSON string.
    pub fn from_json_str(input: &str) -> Result<Self, Error> {
        Self::from_json_bytes(input.as_bytes())
    }

    /// Return the parsed `DrvOutputId` (`drv_hash` and `output_name`).
    pub fn parsed_id(&self) -> Result<DrvOutputId, Error> {
        DrvOutputId::parse(&self.id)
    }

    /// Return the absolute store path (`<store_dir>/<out_path>`).
    pub fn absolute_out_path(&self, store_dir: &str) -> Result<String, Error> {
        validate_store_path_basename(&self.out_path)?;
        let prefix = store_dir.trim_end_matches('/');
        Ok(format!("{prefix}/{}", self.out_path))
    }
}

/// Percent-encode a realisation ID for use as a single URL path segment / filename stem.
///
/// Unreserved RFC 3986 characters (`A-Za-z0-9-._~`) are preserved; all others
/// (such as `:` and `!`) are uppercase percent-encoded (`%3A`, `%21`).
pub fn encode_realisation_id_segment(drv_output_id: &str) -> String {
    let mut out = String::with_capacity(drv_output_id.len().saturating_add(16));
    for &b in drv_output_id.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Relative binary-cache path for a CA realisation: `realisations/<url-encoded-id>.doi`.
pub fn realisation_relative_url(drv_output_id: &str) -> Result<String, Error> {
    DrvOutputId::parse(drv_output_id)?;
    let encoded = encode_realisation_id_segment(drv_output_id);
    Ok(format!("realisations/{encoded}.doi"))
}

/// Ingest a validated `Realisation` into a `CaMappings` table, returning the full resolved CA store path.
pub fn ingest_realisation_into_ca_mappings(
    realisation: &Realisation,
    drv_path_abs: &str,
    store_dir: &str,
    ca_mappings: &mut CaMappings,
) -> Result<String, Error> {
    realisation.validate()?;
    let parsed_id = realisation.parsed_id()?;
    let prefix = format!("{}/", store_dir.trim_end_matches('/'));
    if !drv_path_abs.starts_with(&prefix) {
        return Err(Error::Cache(format!("derivation path '{drv_path_abs}' does not match store prefix '{prefix}'")));
    }
    let ca_path_abs = realisation.absolute_out_path(store_dir)?;
    ca_mappings.insert(drv_path_abs, &parsed_id.output_name, &ca_path_abs);
    Ok(ca_path_abs)
}

/// Verify (fail-closed unless `allow_unsigned`) and ingest a `Realisation` into `StoreHandle`'s
/// persistent `ca_mappings`.
pub fn ingest_realisation_into_store(
    handle: &mut StoreHandle,
    realisation: &Realisation,
    drv_path_abs: &str,
    trusted_keys: &[VerifyingKey],
    allow_unsigned: bool,
) -> Result<String, Error> {
    realisation.validate()?;
    if !allow_unsigned {
        realisation.verify_required(trusted_keys)?;
    }
    let parsed_id = realisation.parsed_id()?;
    let store_dir = handle.store_dir().to_string();
    let prefix = format!("{}/", store_dir.trim_end_matches('/'));
    if !drv_path_abs.starts_with(&prefix) {
        return Err(Error::Cache(format!("derivation path '{drv_path_abs}' does not match store prefix '{prefix}'")));
    }
    let ca_path_abs = realisation.absolute_out_path(&store_dir)?;
    handle.insert_ca_mapping(drv_path_abs, &parsed_id.output_name, &ca_path_abs);
    Ok(ca_path_abs)
}

/// Export a `Realisation` atomically to `<dest>/realisations/<url-encoded-id>.doi`.
pub async fn export_realisation_to_cache_dir(dest: &Path, realisation: &Realisation) -> Result<PathBuf, Error> {
    realisation.validate()?;
    let rel_path = realisation_relative_url(&realisation.id)?;
    let target_path = dest.join(rel_path);
    if let Some(parent) = target_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| Error::Export(format!("creating realisations directory {}: {e}", parent.display())))?;
    }
    let payload = realisation.to_json_bytes()?;
    let mut tmp_os = target_path.as_os_str().to_owned();
    tmp_os.push(".tmp");
    let tmp_path = PathBuf::from(tmp_os);
    tokio::fs::write(&tmp_path, &payload)
        .await
        .map_err(|e| Error::Export(format!("writing realisation {}: {e}", tmp_path.display())))?;
    tokio::fs::rename(&tmp_path, &target_path)
        .await
        .map_err(|e| Error::Export(format!("renaming realisation {}: {e}", target_path.display())))?;
    Ok(target_path)
}

/// Read and verify a `Realisation` from a local binary cache directory.
///
/// Looks up `<cache_dir>/realisations/<url-encoded-id>.doi` first, falling back to
/// `<cache_dir>/realisations/<raw-id>.doi` for compatibility with unencoded local caches.
pub async fn pull_realisation_from_cache_dir(
    cache_dir: &Path,
    drv_output_id: &str,
    trusted_keys: &[VerifyingKey],
    allow_unsigned: bool,
) -> Result<Option<Realisation>, Error> {
    DrvOutputId::parse(drv_output_id)?;
    let encoded_rel = realisation_relative_url(drv_output_id)?;
    let encoded_path = cache_dir.join(&encoded_rel);
    let raw_path = cache_dir.join("realisations").join(format!("{drv_output_id}.doi"));

    let candidate_path = if encoded_path.exists() {
        encoded_path
    } else if raw_path.exists() {
        raw_path
    } else {
        return Ok(None);
    };

    let bytes = tokio::fs::read(&candidate_path)
        .await
        .map_err(|e| Error::Cache(format!("reading realisation {}: {e}", candidate_path.display())))?;
    let realisation = Realisation::from_json_bytes(&bytes)?;
    if realisation.id != drv_output_id {
        return Err(Error::Cache(format!(
            "realisation id mismatch in {}: expected '{drv_output_id}', got '{}'",
            candidate_path.display(),
            realisation.id
        )));
    }
    if !allow_unsigned {
        realisation.verify_required(trusted_keys)?;
    }
    Ok(Some(realisation))
}

/// Pull a verified `Realisation` from a local binary cache directory and ingest it into `StoreHandle`.
pub async fn pull_and_ingest_realisation_from_cache_dir(
    handle: &mut StoreHandle,
    cache_dir: &Path,
    drv_output_id: &str,
    drv_path_abs: &str,
    trusted_keys: &[VerifyingKey],
    allow_unsigned: bool,
) -> Result<Option<Realisation>, Error> {
    let Some(realisation) =
        pull_realisation_from_cache_dir(cache_dir, drv_output_id, trusted_keys, allow_unsigned).await?
    else {
        return Ok(None);
    };
    ingest_realisation_into_store(handle, &realisation, drv_path_abs, trusted_keys, allow_unsigned)?;
    Ok(Some(realisation))
}

/// Options for HTTP / S3 realisation push operations.
#[derive(Debug, Clone, Default)]
pub struct RealisationHttpOptions {
    /// Overwrite even if `HEAD realisations/<id>.doi` returns 200 OK.
    pub force: bool,
    /// Optional `Authorization: Bearer <token>` header.
    pub bearer_token: Option<String>,
    /// Optional AWS SigV4 credentials when `base_url` uses the `s3://` scheme.
    pub s3_credentials: Option<S3Credentials>,
}

/// Push a `Realisation` to an HTTP(S) or `s3://` binary cache at `realisations/<url-encoded-id>.doi`.
///
/// Checks `HEAD` first and returns `Ok(false)` when already present (unless `options.force` is true).
/// Returns `Ok(true)` when uploaded.
pub async fn push_realisation_to_http_cache(
    base_url: &str,
    realisation: &Realisation,
    options: &RealisationHttpOptions,
) -> Result<bool, Error> {
    realisation.validate()?;
    let rel_path = realisation_relative_url(&realisation.id)?;
    let target = PushTarget::parse(base_url, options.bearer_token.as_deref(), options.s3_credentials.as_ref())?;
    let client = crate::push::build_push_http_client()?;

    if !options.force && target.head_exists(&client, &rel_path).await? {
        return Ok(false);
    }

    let payload = realisation.to_json_bytes()?;
    target.put_object(&client, &rel_path, payload, "application/json").await?;
    Ok(true)
}

/// Pull and verify a `Realisation` from an HTTP(S) or `s3://` binary cache at
/// `realisations/<url-encoded-id>.doi`. Returns `Ok(None)` on HTTP 404.
pub async fn pull_realisation_from_http_cache(
    base_url: &str,
    drv_output_id: &str,
    trusted_keys: &[VerifyingKey],
    allow_unsigned: bool,
    bearer_token: Option<&str>,
) -> Result<Option<Realisation>, Error> {
    pull_realisation_from_http_cache_with_s3(base_url, drv_output_id, trusted_keys, allow_unsigned, bearer_token, None)
        .await
}

/// Pull and verify a `Realisation` from an HTTP(S) or `s3://` binary cache with optional SigV4 credentials.
pub async fn pull_realisation_from_http_cache_with_s3(
    base_url: &str,
    drv_output_id: &str,
    trusted_keys: &[VerifyingKey],
    allow_unsigned: bool,
    bearer_token: Option<&str>,
    s3_credentials: Option<&S3Credentials>,
) -> Result<Option<Realisation>, Error> {
    DrvOutputId::parse(drv_output_id)?;
    let rel_path = realisation_relative_url(drv_output_id)?;
    let target = PushTarget::parse(base_url, bearer_token, s3_credentials)?;
    let client = crate::push::build_push_http_client()?;

    let Some(bytes) = target.get_object(&client, &rel_path).await? else {
        return Ok(None);
    };
    let realisation = Realisation::from_json_bytes(&bytes)?;
    if realisation.id != drv_output_id {
        return Err(Error::Cache(format!(
            "realisation id mismatch from {base_url}/{rel_path}: expected '{drv_output_id}', got '{}'",
            realisation.id
        )));
    }
    if !allow_unsigned {
        realisation.verify_required(trusted_keys)?;
    }
    Ok(Some(realisation))
}

/// Pull a verified `Realisation` from an HTTP(S) binary cache and ingest it into `StoreHandle`'s `ca_mappings`.
pub async fn pull_and_ingest_realisation_from_http_cache(
    handle: &mut StoreHandle,
    base_url: &str,
    drv_output_id: &str,
    drv_path_abs: &str,
    trusted_keys: &[VerifyingKey],
    allow_unsigned: bool,
    bearer_token: Option<&str>,
) -> Result<Option<Realisation>, Error> {
    let Some(realisation) =
        pull_realisation_from_http_cache(base_url, drv_output_id, trusted_keys, allow_unsigned, bearer_token).await?
    else {
        return Ok(None);
    };
    ingest_realisation_into_store(handle, &realisation, drv_path_abs, trusted_keys, allow_unsigned)?;
    Ok(Some(realisation))
}

fn normalize_store_path_basename(ca_path: &str, store_dir: &str) -> Result<String, Error> {
    let prefix = format!("{}/", store_dir.trim_end_matches('/'));
    let basename = ca_path.strip_prefix(&prefix).unwrap_or(ca_path);
    validate_store_path_basename(basename)?;
    Ok(basename.to_string())
}

fn validate_store_path_basename(basename: &str) -> Result<(), Error> {
    if basename.contains('/') || basename.contains('\\') || basename.contains(';') || basename.contains(',') {
        return Err(Error::Cache(format!(
            "invalid realisation outPath '{basename}': must be a single store path basename"
        )));
    }
    StorePathRef::from_bytes(basename.as_bytes())
        .map_err(|e| Error::Cache(format!("invalid realisation outPath '{basename}': {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::Mutex;

    use nix_compat::store_path::StorePath;
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    use super::*;
    use crate::StoreBackend;
    use crate::StoreConfig;
    use crate::StoreFallbackMode;

    fn test_keypair(seed: u8, name: &str) -> (SigningKey<ed25519_dalek::SigningKey>, VerifyingKey) {
        let secret = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
        let verifying = VerifyingKey::new(name.to_string(), secret.verifying_key());
        let signing = SigningKey::new(name.to_string(), secret);
        (signing, verifying)
    }

    fn test_store_path_basename(name: &str, digest_byte: u8) -> String {
        StorePath::<String>::from_name_and_digest_fixed(name, [digest_byte; 20]).unwrap().to_string()
    }

    async fn open_test_store(dir: &Path) -> StoreHandle {
        let state_dir = dir.join("state");
        let output_dir = dir.join("output");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&output_dir).unwrap();
        StoreHandle::open(StoreConfig {
            source_admission: None,
            backend: StoreBackend::Snix,
            state_dir,
            output_dir,
            remote_cache_urls: Vec::new(),
            fallback_mode: StoreFallbackMode::Practical,
            store_dir: "/nix/store".to_string(),
            base_state_dirs: Vec::new(),
        })
        .await
        .unwrap()
    }

    async fn spawn_doi_server(
        required_bearer: Option<String>,
    ) -> (String, Arc<Mutex<HashMap<String, Vec<u8>>>>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let objects: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
        let objects_server = Arc::clone(&objects);

        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let objects = Arc::clone(&objects_server);
                let required_bearer = required_bearer.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        let n = match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = header_str.lines();
                    let req_line = lines.next().unwrap_or_default();
                    let parts: Vec<&str> = req_line.split_whitespace().collect();
                    if parts.len() < 2 {
                        return;
                    }
                    let method = parts[0];
                    let path = parts[1].to_string();

                    let mut content_len: usize = 0;
                    let mut auth_header: Option<String> = None;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            } else if k.eq_ignore_ascii_case("authorization") {
                                auth_header = Some(v.trim().to_string());
                            }
                        }
                    }
                    while buf.len() < header_end + content_len {
                        let n = match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = buf[header_end..header_end + content_len].to_vec();

                    if let Some(ref expected) = required_bearer {
                        let expected_hdr = format!("Bearer {expected}");
                        if auth_header.as_deref() != Some(expected_hdr.as_str()) {
                            let resp = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(resp.as_bytes()).await;
                            return;
                        }
                    }

                    match method {
                        "PUT" => {
                            objects.lock().unwrap().insert(path, body);
                            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(resp.as_bytes()).await;
                        }
                        "HEAD" => {
                            let found = objects.lock().unwrap().get(&path).map(|v| v.len());
                            let resp = match found {
                                Some(len) => {
                                    format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n")
                                }
                                None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                    .to_string(),
                            };
                            let _ = stream.write_all(resp.as_bytes()).await;
                        }
                        "GET" => {
                            let data = objects.lock().unwrap().get(&path).cloned();
                            match data {
                                Some(bytes) => {
                                    let hdr = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        bytes.len()
                                    );
                                    let _ = stream.write_all(hdr.as_bytes()).await;
                                    let _ = stream.write_all(&bytes).await;
                                }
                                None => {
                                    let resp =
                                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                    let _ = stream.write_all(resp.as_bytes()).await;
                                }
                            }
                        }
                        _ => {
                            let resp =
                                "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(resp.as_bytes()).await;
                        }
                    }
                });
            }
        });

        (format!("http://{addr}"), objects, task)
    }

    #[test]
    fn realisation_sign_verify_and_tamper_rejection() {
        let (signing_key, verifying_key) = test_keypair(7, "ca-cache-1");
        let (_other_signing, wrong_verifying) = test_keypair(9, "ca-cache-1");

        let drv_id = DrvOutputId::from_sha256(&[0xab; 32], "out").unwrap();
        let dep_id = DrvOutputId::from_sha256(&[0xcd; 32], "lib").unwrap();
        let out_basename = test_store_path_basename("ca-hello", 11);
        let dep_basename = test_store_path_basename("ca-dep", 22);

        let mut r = Realisation::new(drv_id.as_canonical_string(), out_basename.clone()).unwrap();
        r.dependent_realisations.insert(dep_id.as_canonical_string(), dep_basename.clone());

        assert!(r.fingerprint().starts_with("1;realisation;sha256:"));
        assert!(r.fingerprint().contains(&out_basename));
        assert!(r.fingerprint().contains(&dep_basename));

        r.sign(&signing_key).unwrap();
        assert_eq!(r.signatures.len(), 1);

        // Valid verification succeeds.
        assert_eq!(r.verify_required(std::slice::from_ref(&verifying_key)).unwrap(), "ca-cache-1");

        // Wrong key is rejected.
        assert!(r.verify_required(std::slice::from_ref(&wrong_verifying)).is_err());

        // Tampered outPath is rejected.
        let mut tampered_out = r.clone();
        tampered_out.out_path = test_store_path_basename("ca-evil", 99);
        assert!(tampered_out.verify_required(std::slice::from_ref(&verifying_key)).is_err());

        // Tampered dependentRealisations is rejected.
        let mut tampered_dep = r.clone();
        tampered_dep
            .dependent_realisations
            .insert(dep_id.as_canonical_string(), test_store_path_basename("ca-dep-evil", 88));
        assert!(tampered_dep.verify_required(std::slice::from_ref(&verifying_key)).is_err());

        // Tampered id is rejected.
        let mut tampered_id = r.clone();
        tampered_id.id = DrvOutputId::from_sha256(&[0x11; 32], "out").unwrap().as_canonical_string();
        assert!(tampered_id.verify_required(std::slice::from_ref(&verifying_key)).is_err());

        // JSON schema matches Nix `.doi` field names.
        let json = r.to_json_string().unwrap();
        assert!(json.contains("\"outPath\""));
        assert!(json.contains("\"dependentRealisations\""));
        let reparsed = Realisation::from_json_str(&json).unwrap();
        assert_eq!(r, reparsed);
    }

    #[tokio::test]
    async fn realisation_cache_dir_roundtrip_ingests_into_ca_mappings() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join("cache");
        let mut store = open_test_store(&tmp.path().join("store")).await;
        let (signing_key, verifying_key) = test_keypair(42, "dir-key-1");

        let drv_abs = format!("/nix/store/{}", test_store_path_basename("widget.drv", 3));
        let out_abs = format!("/nix/store/{}", test_store_path_basename("widget", 4));
        let drv_output_id = DrvOutputId::from_drv_path(&drv_abs, "out").unwrap().as_canonical_string();

        let mut r = Realisation::from_ca_mapping(&drv_output_id, &out_abs, store.store_dir()).unwrap();
        r.sign(&signing_key).unwrap();

        let written = export_realisation_to_cache_dir(&cache_dir, &r).await.unwrap();
        assert!(written.exists());
        assert!(written.to_string_lossy().contains("realisations/"));
        assert!(written.to_string_lossy().ends_with(".doi"));

        // Pull with trusted key and ingest into StoreHandle's CaMappings.
        let pulled = pull_and_ingest_realisation_from_cache_dir(
            &mut store,
            &cache_dir,
            &drv_output_id,
            &drv_abs,
            std::slice::from_ref(&verifying_key),
            false,
        )
        .await
        .unwrap()
        .expect("realisation must be found");
        assert_eq!(pulled, r);
        assert_eq!(store.ca_mappings.get(&drv_abs, "out"), Some(out_abs.as_str()));

        // Verify persistence on disk in ca_mappings.json.
        let reloaded = CaMappings::load(store.state_dir());
        assert_eq!(reloaded.get(&drv_abs, "out"), Some(out_abs.as_str()));
    }

    #[tokio::test]
    async fn realisation_http_roundtrip_with_head_dedup_auth_and_ca_mapping_ingest() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = open_test_store(&tmp.path().join("store")).await;
        let (signing_key, verifying_key) = test_keypair(55, "http-key-1");
        let (base_url, objects, server_task) = spawn_doi_server(Some("secret-doi-token".to_string())).await;

        let drv_abs = format!("/nix/store/{}", test_store_path_basename("app.drv", 5));
        let out_abs = format!("/nix/store/{}", test_store_path_basename("app", 6));
        let drv_output_id = DrvOutputId::from_drv_path(&drv_abs, "bin").unwrap().as_canonical_string();

        let mut r = Realisation::from_ca_mapping(&drv_output_id, &out_abs, store.store_dir()).unwrap();
        r.sign(&signing_key).unwrap();

        // Push without bearer token fails with 401.
        let unauth = push_realisation_to_http_cache(&base_url, &r, &RealisationHttpOptions::default()).await;
        assert!(unauth.is_err());

        // Push with bearer token succeeds (uploaded = true).
        let opts = RealisationHttpOptions {
            force: false,
            bearer_token: Some("secret-doi-token".to_string()),
            s3_credentials: None,
        };
        assert!(push_realisation_to_http_cache(&base_url, &r, &opts).await.unwrap());

        // Second push without force skips via HEAD (uploaded = false).
        assert!(!push_realisation_to_http_cache(&base_url, &r, &opts).await.unwrap());

        // Verify exact URL-encoded path stored on server.
        let expected_path = format!("/{}", realisation_relative_url(&drv_output_id).unwrap());
        assert!(objects.lock().unwrap().contains_key(&expected_path));

        // Pull and ingest into StoreHandle's CaMappings.
        let pulled = pull_and_ingest_realisation_from_http_cache(
            &mut store,
            &base_url,
            &drv_output_id,
            &drv_abs,
            std::slice::from_ref(&verifying_key),
            false,
            Some("secret-doi-token"),
        )
        .await
        .unwrap()
        .expect("realisation must exist on HTTP cache");
        assert_eq!(pulled, r);
        assert_eq!(store.ca_mappings.get(&drv_abs, "bin"), Some(out_abs.as_str()));

        // Missing realisation returns Ok(None).
        let missing_id = DrvOutputId::from_sha256(&[0x99; 32], "out").unwrap().as_canonical_string();
        let missing = pull_realisation_from_http_cache(
            &base_url,
            &missing_id,
            std::slice::from_ref(&verifying_key),
            false,
            Some("secret-doi-token"),
        )
        .await
        .unwrap();
        assert!(missing.is_none());

        server_task.abort();
    }

    #[tokio::test]
    async fn tampered_realisation_rejected_without_mutating_ca_mappings_and_traversal_blocked() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join("cache-tampered");
        let mut store = open_test_store(&tmp.path().join("store-tampered")).await;
        let (signing_key, verifying_key) = test_keypair(77, "tamper-key-1");

        let drv_abs = format!("/nix/store/{}", test_store_path_basename("target.drv", 12));
        let good_out_abs = format!("/nix/store/{}", test_store_path_basename("target-good", 13));
        let drv_output_id = DrvOutputId::from_drv_path(&drv_abs, "out").unwrap().as_canonical_string();

        let mut r = Realisation::from_ca_mapping(&drv_output_id, &good_out_abs, store.store_dir()).unwrap();
        r.sign(&signing_key).unwrap();
        // Tamper out_path after signing.
        r.out_path = test_store_path_basename("target-evil", 14);
        export_realisation_to_cache_dir(&cache_dir, &r).await.unwrap();

        let err = pull_and_ingest_realisation_from_cache_dir(
            &mut store,
            &cache_dir,
            &drv_output_id,
            &drv_abs,
            std::slice::from_ref(&verifying_key),
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("no valid signature"));
        assert!(store.ca_mappings.get(&drv_abs, "out").is_none());

        // Path traversal in DrvOutputId is rejected fail-closed.
        assert!(DrvOutputId::parse("../evil!out").is_err());
        assert!(DrvOutputId::parse("sha256:abcd!../out").is_err());
        assert!(realisation_relative_url("sha256:../escape!out").is_err());
    }
}
