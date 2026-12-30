#![forbid(unsafe_code)]

//! Direct-LAN Iroh QUIC (`ALPN /onix/secrets/1`) client for the native Aspen Vault Authority.
//!
//! Wire-compatible with `OnixResearch/aspen/crates/molten-vault-shell`:
//! - Direct-LAN `iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)` with
//!   `iroh::RelayMode::Disabled`.
//! - Mutual Ed25519 authentication via Iroh `EndpointId` (client verifies `conn.remote_id() ==
//!   expected_id`).
//! - Bounded JSON request/response (`VaultFetchRequest`, `MAX_IROH_RESPONSE_BYTES = 2 MiB`, `10s`
//!   timeout) with explicit memory zeroization of secret keys and plaintext buffers.

use std::fs;
use std::fs::OpenOptions;
use std::io::Read;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::net::SocketAddr;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use base64::Engine;
use data_encoding::HEXLOWER_PERMISSIVE;
use iroh::Endpoint;
use iroh::EndpointAddr;
use iroh::EndpointId;
use iroh::RelayMode;
use iroh::SecretKey;
use iroh::TransportAddr;
use iroh::endpoint::presets;
use rand::RngCore;
use serde::Deserialize;
use serde::Serialize;
use zeroize::Zeroize;
use zeroize::Zeroizing;

/// Canonical ALPN protocol identifier for direct-LAN Aspen Vault secret fetches.
pub const ALPN_ONIX_SECRETS_V1: &[u8] = b"/onix/secrets/1";
/// Explicit Iroh vault endpoint address override (`iroh://<64-hex-id>@<ip>:<port>`).
pub const ASPEN_VAULT_IROH_ADDR_ENV: &str = "ASPEN_VAULT_IROH_ADDR";
/// Path to the vault Iroh transport discovery JSON file.
pub const ASPEN_VAULT_IROH_TRANSPORT_JSON_ENV: &str = "ASPEN_VAULT_IROH_TRANSPORT_JSON";
/// Default runtime roaming path for Aspen Vault Iroh transport discovery metadata.
pub const DEFAULT_RUNTIME_IROH_TRANSPORT_JSON: &str = "/run/aspen-vault/iroh-transport.json";
/// Default static host path for Aspen Vault Iroh transport discovery metadata.
pub const DEFAULT_IROH_TRANSPORT_JSON: &str = "/etc/aspen-vault/iroh-transport.json";
/// Backwards-compatible alias for `DEFAULT_IROH_TRANSPORT_JSON`.
pub const DEFAULT_IROH_TRANSPORT_JSON_PATH: &str = DEFAULT_IROH_TRANSPORT_JSON;
/// Explicit client Ed25519 Iroh secret key path override.
pub const ASPEN_VAULT_IROH_KEY_FILE_ENV: &str = "ASPEN_VAULT_IROH_KEY_FILE";
/// Optional explicit client machine override for `VaultFetchRequest.machine`.
pub const ASPEN_VAULT_MACHINE_ENV: &str = "ASPEN_VAULT_MACHINE";
/// Maximum permitted client Ed25519 key file size in bytes.
pub const MAX_IROH_KEY_FILE_BYTES: u64 = 128;
/// Maximum permitted secret fetch response size over `/onix/secrets/1` (2 MiB).
pub const MAX_IROH_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

const MAX_TRANSPORT_JSON_BYTES: u64 = 64 * 1024;
const DEFAULT_IROH_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_IROH_TIMEOUT: Duration = Duration::from_secs(3);
const IROH_SCHEME_PREFIX: &str = "iroh://";
const ENDPOINT_ID_HEX_LEN: usize = 64;
const SECRET_KEY_LEN: usize = 32;

/// Resolved direct-LAN Iroh Vault authority target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IrohVaultTarget {
    pub endpoint_id: EndpointId,
    pub socket_addr: SocketAddr,
    pub machine: Option<String>,
    pub source: String,
}

impl IrohVaultTarget {
    /// Construct a direct-IP `iroh::EndpointAddr` for dialing this vault authority.
    pub fn endpoint_addr(&self) -> EndpointAddr {
        EndpointAddr::from_parts(self.endpoint_id, [TransportAddr::Ip(self.socket_addr)])
    }

    /// Format as canonical `iroh://<64-hex-id>@<socket_addr>`.
    pub fn canonical_addr_string(&self) -> String {
        format!("{IROH_SCHEME_PREFIX}{}@{}", self.endpoint_id, self.socket_addr)
    }
}

/// Parameters for one secret fetch over `/onix/secrets/1`.
#[derive(Clone, Copy, Debug)]
pub struct SecretFetchSpec<'a> {
    pub id: &'a str,
    pub unit: &'a str,
    pub machine: Option<&'a str>,
    pub capability_token: Option<&'a str>,
}

/// Result of probing Aspen Vault over direct-LAN Iroh QUIC ALPN `/onix/secrets/1`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IrohVaultProbeOutcome {
    pub reachable: bool,
    pub target: Option<String>,
    pub enrolled_key_present: bool,
    pub detail: String,
}

#[derive(Serialize)]
#[serde(deny_unknown_fields)]
struct VaultFetchRequest<'a> {
    id: &'a str,
    unit: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    machine: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capability_token: Option<&'a str>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum VaultErrorField {
    Object {
        code: Option<String>,
        message: Option<String>,
    },
    Message(String),
}

#[derive(Deserialize)]
struct VaultFetchResponse {
    status: Option<u16>,
    plaintext_b64: Option<String>,
    code: Option<String>,
    error: Option<VaultErrorField>,
    message: Option<String>,
}

#[derive(Deserialize)]
struct IrohTransportConfig {
    enabled: bool,
    #[serde(default)]
    self_endpoint_id: Option<String>,
    #[serde(default)]
    iroh_listen: Option<String>,
    #[serde(default)]
    machine: Option<String>,
}

/// Parse `iroh://<64-hex-endpoint-id>@<ip>:<port>` (IPv4 or `[ipv6]:port`).
pub fn parse_iroh_vault_addr(raw: &str) -> Result<(EndpointId, SocketAddr), String> {
    let trimmed = raw.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Err(String::from("HTTP URLs are forbidden; use iroh://<64-hex-endpoint-id>@<ip>:<port>"));
    }
    let Some(rest) = trimmed.strip_prefix(IROH_SCHEME_PREFIX) else {
        return Err(format!("invalid Iroh vault address '{trimmed}': must start with '{IROH_SCHEME_PREFIX}'"));
    };
    let Some((id_part, addr_part)) = rest.split_once('@') else {
        return Err(format!("invalid Iroh vault address '{trimmed}': missing '@<ip>:<port>'"));
    };
    if addr_part.contains('@') || addr_part.contains('/') {
        return Err(format!("invalid Iroh vault address '{trimmed}': unexpected '@' or '/' in socket address"));
    }
    let endpoint_id = parse_endpoint_id_hex(id_part)?;
    let sock_addr = parse_socket_addr_nonzero(addr_part, false)?;
    Ok((endpoint_id, sock_addr))
}

/// Resolve the Aspen Vault Iroh target from `ASPEN_VAULT_IROH_ADDR`,
/// `ASPEN_VAULT_IROH_TRANSPORT_JSON`, runtime `/run/aspen-vault/iroh-transport.json`,
/// or static fallback `/etc/aspen-vault/iroh-transport.json`.
pub fn resolve_iroh_target() -> Result<IrohVaultTarget, String> {
    let raw_addr = std::env::var(ASPEN_VAULT_IROH_ADDR_ENV).ok();
    let explicit_transport =
        std::env::var_os(ASPEN_VAULT_IROH_TRANSPORT_JSON_ENV).filter(|v| !v.is_empty()).map(PathBuf::from);
    resolve_iroh_target_with_paths(
        raw_addr.as_deref(),
        explicit_transport.as_deref(),
        Path::new(DEFAULT_RUNTIME_IROH_TRANSPORT_JSON),
        Path::new(DEFAULT_IROH_TRANSPORT_JSON),
    )
}

fn resolve_iroh_target_with_paths(
    raw_addr_env: Option<&str>,
    explicit_transport_json: Option<&Path>,
    runtime_default: &Path,
    static_default: &Path,
) -> Result<IrohVaultTarget, String> {
    if let Some(raw_addr) = raw_addr_env.filter(|v| !v.trim().is_empty()) {
        let (endpoint_id, socket_addr) = parse_iroh_vault_addr(raw_addr)?;
        return Ok(IrohVaultTarget {
            endpoint_id,
            socket_addr,
            machine: None,
            source: String::from(ASPEN_VAULT_IROH_ADDR_ENV),
        });
    }

    if let Some(explicit_path) = explicit_transport_json {
        return load_iroh_target_from_transport_json(explicit_path);
    }

    if fs::symlink_metadata(runtime_default).is_ok() {
        return load_iroh_target_from_transport_json(runtime_default);
    }

    load_iroh_target_from_transport_json(static_default)
}

/// Parse an Aspen Vault `iroh-transport.json` discovery document.
pub fn load_iroh_target_from_transport_json(path: &Path) -> Result<IrohVaultTarget, String> {
    let sym_meta =
        fs::symlink_metadata(path).map_err(|err| format!("stat Iroh transport config '{}': {err}", path.display()))?;
    let read_path = if sym_meta.file_type().is_symlink() {
        let canonical = fs::canonicalize(path)
            .map_err(|err| format!("resolving Iroh transport config symlink '{}': {err}", path.display()))?;
        if !is_allowed_transport_symlink_target(&canonical) {
            return Err(format!(
                "refusing Iroh transport config symlink '{}' pointing outside /run/aspen-vault/, /etc/, /nix/store/, or /mantle/store/ (resolved '{}')",
                path.display(),
                canonical.display()
            ));
        }
        canonical
    } else {
        path.to_path_buf()
    };
    let bytes = read_bounded_regular_file(&read_path, MAX_TRANSPORT_JSON_BYTES, true)
        .map_err(|err| format!("reading Iroh transport config '{}': {err}", path.display()))?;
    let cfg: IrohTransportConfig = serde_json::from_slice(&bytes)
        .map_err(|err| format!("parsing Iroh transport config '{}': {err}", path.display()))?;
    if !cfg.enabled {
        return Err(format!("aspen-vault Iroh transport is disabled in '{}'", path.display()));
    }
    let raw_endpoint_id = cfg
        .self_endpoint_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Iroh transport config '{}' missing 'self_endpoint_id'", path.display()))?;
    let raw_listen = cfg
        .iroh_listen
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Iroh transport config '{}' missing 'iroh_listen'", path.display()))?;
    let endpoint_id = parse_endpoint_id_hex(raw_endpoint_id)?;
    let socket_addr = parse_socket_addr_nonzero(raw_listen, true)?;
    let machine = cfg.machine.map(|m| m.trim().to_string()).filter(|m| !m.is_empty());
    Ok(IrohVaultTarget {
        endpoint_id,
        socket_addr,
        machine,
        source: path.display().to_string(),
    })
}

/// Load the client Ed25519 Iroh secret key via canonical precedence:
/// 1. `$ASPEN_VAULT_IROH_KEY_FILE` (fail closed if set and unreadable/invalid)
/// 2. `$CREDENTIALS_DIRECTORY/iroh-key` (if present)
/// 3. `$HOME/.local/share/onix/aspen-vault-iroh.key`
pub fn load_client_secret_key() -> Result<SecretKey, String> {
    if let Some(explicit) = std::env::var_os(ASPEN_VAULT_IROH_KEY_FILE_ENV).filter(|v| !v.is_empty()) {
        return load_secret_key_from_path(Path::new(&explicit));
    }
    if let Some(cred_dir) = std::env::var_os("CREDENTIALS_DIRECTORY").filter(|v| !v.is_empty()) {
        let candidate = PathBuf::from(cred_dir).join("iroh-key");
        if fs::symlink_metadata(&candidate).is_ok() {
            return load_secret_key_from_path(&candidate);
        }
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let candidate = PathBuf::from(home).join(".local/share/onix/aspen-vault-iroh.key");
        return load_secret_key_from_path(&candidate);
    }
    Err(String::from(
        "no aspen-vault Iroh client key found (checked $ASPEN_VAULT_IROH_KEY_FILE, $CREDENTIALS_DIRECTORY/iroh-key, $HOME/.local/share/onix/aspen-vault-iroh.key)",
    ))
}

/// Load a 32-byte raw or 64-char hex Ed25519 Iroh key from disk via `O_NOFOLLOW`, rejecting
/// `/nix/store` and `/mantle/store` paths and zeroizing all temporary key buffers.
pub fn load_secret_key_from_path(path: &Path) -> Result<SecretKey, String> {
    reject_immutable_store_path(path)?;
    let mut raw = read_bounded_regular_file(path, MAX_IROH_KEY_FILE_BYTES, true)
        .map_err(|err| format!("reading Iroh client key '{}': {err}", path.display()))?;
    let parsed = parse_secret_key_bytes(&raw);
    raw.zeroize();
    let mut key_bytes = parsed?;
    let key = SecretKey::from_bytes(&key_bytes);
    key_bytes.zeroize();
    Ok(key)
}

/// Fetch one or more secrets from Aspen Vault over a single verified direct-LAN Iroh QUIC
/// connection (`ALPN /onix/secrets/1`), returning zeroizing plaintext buffers in request order.
pub fn fetch_secrets_batch(specs: &[SecretFetchSpec<'_>]) -> Result<Vec<Zeroizing<Vec<u8>>>, String> {
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    let target = resolve_iroh_target()?;
    let secret_key = load_client_secret_key()?;
    let env_machine =
        std::env::var(ASPEN_VAULT_MACHINE_ENV).ok().map(|m| m.trim().to_string()).filter(|m| !m.is_empty());
    let owned_specs: Vec<(String, String, Option<String>, Option<String>)> = specs
        .iter()
        .map(|spec| {
            (
                spec.id.to_string(),
                spec.unit.to_string(),
                spec.machine.map(str::to_string).or_else(|| env_machine.clone()),
                spec.capability_token.map(str::to_string),
            )
        })
        .collect();

    block_on_iroh(async move { fetch_batch_async(target, secret_key, owned_specs).await })
}

/// Probe direct-LAN Iroh QUIC reachability on `ALPN /onix/secrets/1`, verifying
/// `conn.remote_id() == expected_id` using the enrolled key if present (or an ephemeral key
/// otherwise) and closing cleanly.
pub fn probe_vault_iroh() -> IrohVaultProbeOutcome {
    let target = match resolve_iroh_target() {
        Ok(target) => target,
        Err(err) => {
            return IrohVaultProbeOutcome {
                reachable: false,
                target: None,
                enrolled_key_present: false,
                detail: format!("aspen-vault Iroh target unavailable: {err}"),
            };
        }
    };
    let canonical = target.canonical_addr_string();
    let (secret_key, enrolled_key_present, key_note) = match load_client_secret_key() {
        Ok(key) => (key, true, String::from("enrolled client key present")),
        Err(err) => {
            let ephemeral = generate_ephemeral_secret_key();
            (ephemeral, false, format!("ephemeral probe key; no enrolled key ({err})"))
        }
    };

    let probe_res = block_on_iroh(async move { probe_target_async(target, secret_key).await });
    match probe_res {
        Ok(()) => IrohVaultProbeOutcome {
            reachable: true,
            target: Some(canonical.clone()),
            enrolled_key_present,
            detail: format!("aspen-vault Iroh endpoint {canonical} reachable ({key_note})"),
        },
        Err(err) => IrohVaultProbeOutcome {
            reachable: false,
            target: Some(canonical.clone()),
            enrolled_key_present,
            detail: format!("aspen-vault Iroh endpoint {canonical} unreachable ({key_note}): {err}"),
        },
    }
}

async fn fetch_batch_async(
    target: IrohVaultTarget,
    secret_key: SecretKey,
    specs: Vec<(String, String, Option<String>, Option<String>)>,
) -> Result<Vec<Zeroizing<Vec<u8>>>, String> {
    let endpoint = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .secret_key(secret_key)
        .bind()
        .await
        .map_err(|err| format!("binding Iroh client endpoint: {err}"))?;

    let result = fetch_batch_over_endpoint(&endpoint, &target, &specs).await;
    endpoint.close().await;
    result
}

async fn fetch_batch_over_endpoint(
    endpoint: &Endpoint,
    target: &IrohVaultTarget,
    specs: &[(String, String, Option<String>, Option<String>)],
) -> Result<Vec<Zeroizing<Vec<u8>>>, String> {
    let addr = target.endpoint_addr();
    let expected_id = target.endpoint_id;
    let conn = tokio::time::timeout(DEFAULT_IROH_TIMEOUT, endpoint.connect(addr, ALPN_ONIX_SECRETS_V1))
        .await
        .map_err(|_| format!("iroh secrets connect to {} timed out", target.canonical_addr_string()))?
        .map_err(|err| format!("iroh secrets connect to {} failed: {err}", target.canonical_addr_string()))?;

    if conn.remote_id() != expected_id {
        conn.close(1_u32.into(), b"endpoint id mismatch");
        return Err(String::from("iroh remote endpoint id mismatch"));
    }

    let mut plaintexts = Vec::with_capacity(specs.len());
    for (id, unit, machine, capability_token) in specs {
        let req = VaultFetchRequest {
            id,
            unit,
            machine: machine.as_deref(),
            capability_token: capability_token.as_deref(),
        };
        let fetch_res = fetch_one_over_conn(&conn, &req).await;
        match fetch_res {
            Ok(secret) => plaintexts.push(secret),
            Err(err) => {
                conn.close(1_u32.into(), b"fetch failed");
                return Err(err);
            }
        }
    }

    conn.close(0_u32.into(), b"done");
    Ok(plaintexts)
}

async fn fetch_one_over_conn(
    conn: &iroh::endpoint::Connection,
    req: &VaultFetchRequest<'_>,
) -> Result<Zeroizing<Vec<u8>>, String> {
    let raw_payload =
        serde_json::to_vec(req).map_err(|err| format!("encoding Iroh fetch payload for '{}': {err}", req.id))?;
    let mut raw_response = tokio::time::timeout(DEFAULT_IROH_TIMEOUT, async {
        let (mut send, mut recv) =
            conn.open_bi().await.map_err(|err| format!("iroh secrets open_bi for '{}': {err}", req.id))?;
        send.write_all(&raw_payload)
            .await
            .map_err(|err| format!("iroh secrets write for '{}': {err}", req.id))?;
        send.finish().map_err(|err| format!("iroh secrets finish for '{}': {err}", req.id))?;
        recv.read_to_end(MAX_IROH_RESPONSE_BYTES)
            .await
            .map_err(|err| format!("iroh secrets read for '{}': {err}", req.id))
    })
    .await
    .map_err(|_| format!("iroh secrets request timed out for '{}'", req.id))??;

    let parsed_res: Result<VaultFetchResponse, _> = serde_json::from_slice(&raw_response);
    raw_response.zeroize();
    let mut parsed =
        parsed_res.map_err(|err| format!("iroh secrets response for '{}' is not valid JSON: {err}", req.id))?;

    decode_vault_fetch_response(req.id, &mut parsed)
}

fn decode_vault_fetch_response(secret_id: &str, resp: &mut VaultFetchResponse) -> Result<Zeroizing<Vec<u8>>, String> {
    let status = resp.status.unwrap_or(0);
    if status != 200 {
        if let Some(ref mut b64) = resp.plaintext_b64 {
            b64.zeroize();
        }
        let (err_code, err_msg) = match &resp.error {
            Some(VaultErrorField::Object { code, message }) => (code.as_deref(), message.as_deref()),
            Some(VaultErrorField::Message(msg)) => (None, Some(msg.as_str())),
            None => (None, None),
        };
        let code = err_code.or(resp.code.as_deref()).unwrap_or("unknown");
        let detail = err_msg.or(resp.message.as_deref()).unwrap_or("request denied");
        return Err(format!("aspen-vault denied '{secret_id}' (status={status}, code={code}): {detail}"));
    }
    let Some(mut b64) = resp.plaintext_b64.take() else {
        return Err(format!("aspen-vault response for '{secret_id}' missing 'plaintext_b64'"));
    };
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(b64.as_bytes())
        .map_err(|err| format!("aspen-vault response for '{secret_id}' has invalid base64: {err}"));
    b64.zeroize();
    decoded.map(Zeroizing::new)
}

async fn probe_target_async(target: IrohVaultTarget, secret_key: SecretKey) -> Result<(), String> {
    let endpoint = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .secret_key(secret_key)
        .bind()
        .await
        .map_err(|err| format!("binding Iroh probe endpoint: {err}"))?;

    let addr = target.endpoint_addr();
    let expected_id = target.endpoint_id;
    let outcome = tokio::time::timeout(PROBE_IROH_TIMEOUT, async {
        let conn = endpoint
            .connect(addr, ALPN_ONIX_SECRETS_V1)
            .await
            .map_err(|err| format!("iroh QUIC connect failed: {err}"))?;
        if conn.remote_id() != expected_id {
            conn.close(1_u32.into(), b"endpoint id mismatch");
            return Err(String::from("iroh remote endpoint id mismatch"));
        }
        conn.close(0_u32.into(), b"probe");
        Ok::<(), String>(())
    })
    .await
    .map_err(|_| String::from("iroh QUIC probe timed out"))?;

    endpoint.close().await;
    outcome
}

fn block_on_iroh<F, T>(fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>> + Send,
    T: Send,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|err| format!("creating Iroh Tokio runtime: {err}"))?;
                    rt.block_on(fut)
                })
                .join()
                .map_err(|_| String::from("Iroh client worker thread panicked"))?
        })
    } else {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| format!("creating Iroh Tokio runtime: {err}"))?;
        rt.block_on(fut)
    }
}

fn generate_ephemeral_secret_key() -> SecretKey {
    let mut seed = [0u8; SECRET_KEY_LEN];
    rand::rngs::OsRng.fill_bytes(&mut seed);
    let key = SecretKey::from_bytes(&seed);
    seed.zeroize();
    key
}

fn parse_endpoint_id_hex(raw: &str) -> Result<EndpointId, String> {
    if raw.len() != ENDPOINT_ID_HEX_LEN || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid Iroh EndpointId '{raw}': must be {ENDPOINT_ID_HEX_LEN} hex characters"));
    }
    EndpointId::from_str(raw).map_err(|err| format!("invalid Iroh EndpointId '{raw}': {err}"))
}

fn parse_socket_addr_nonzero(raw: &str, map_unspecified_to_loopback: bool) -> Result<SocketAddr, String> {
    let parsed: SocketAddr = raw
        .parse()
        .map_err(|err| format!("invalid socket address '{raw}' (expected ip:port or [ipv6]:port): {err}"))?;
    if parsed.port() == 0 {
        return Err(format!("invalid socket address '{raw}': port must be in 1..=65535"));
    }
    if parsed.ip().is_unspecified() {
        if map_unspecified_to_loopback {
            let loopback = match parsed.ip() {
                IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
            };
            return Ok(SocketAddr::new(loopback, parsed.port()));
        }
        return Err(format!("invalid socket address '{raw}': unspecified bind IP is not dialable"));
    }
    Ok(parsed)
}

fn reject_immutable_store_path(path: &Path) -> Result<(), String> {
    let cwd = if path.is_relative() {
        Some(
            std::env::current_dir()
                .map_err(|err| format!("resolving current directory for Iroh key '{}': {err}", path.display()))?,
        )
    } else {
        None
    };
    reject_immutable_store_path_with_cwd(path, cwd.as_deref())
}

fn reject_immutable_store_path_with_cwd(path: &Path, cwd: Option<&Path>) -> Result<(), String> {
    let abs_candidate = if path.is_relative() {
        let Some(base) = cwd else {
            return Err(format!("refusing relative Iroh key path '{}' without base directory", path.display()));
        };
        base.join(path)
    } else {
        path.to_path_buf()
    };
    let normalized = lexically_normalize(&abs_candidate);
    if is_immutable_store_path(&normalized) {
        return Err(format!("refusing Iroh key inside immutable store path '{}'", path.display()));
    }
    if let Some(parent) = normalized.parent()
        && !parent.as_os_str().is_empty()
        && let Ok(canon_parent) = fs::canonicalize(parent)
        && is_immutable_store_path(&canon_parent)
    {
        return Err(format!("refusing Iroh key resolving into immutable store '{}'", canon_parent.display()));
    }
    Ok(())
}

fn is_allowed_transport_symlink_target(canonical: &Path) -> bool {
    canonical.starts_with("/run/aspen-vault")
        || canonical.starts_with("/etc")
        || canonical.starts_with("/nix/store")
        || canonical.starts_with("/mantle/store")
}

fn is_immutable_store_path(path: &Path) -> bool {
    path.starts_with("/nix/store") || path.starts_with("/mantle/store")
}

fn lexically_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

fn read_bounded_regular_file(path: &Path, max_bytes: u64, nofollow: bool) -> Result<Vec<u8>, String> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    if nofollow {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(not(unix))]
    let _ = nofollow;

    let file = opts.open(path).map_err(|err| format!("opening '{}': {err}", path.display()))?;
    let meta = file.metadata().map_err(|err| format!("stat '{}': {err}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("'{}' is not a regular file", path.display()));
    }
    let limit = max_bytes.saturating_add(1);
    let mut bytes = Vec::new();
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("reading '{}': {err}", path.display()))?;
    let len_u64 = u64::try_from(bytes.len()).map_err(|_| String::from("file length overflow"))?;
    if len_u64 > max_bytes {
        bytes.zeroize();
        return Err(format!("'{}' exceeds maximum size of {max_bytes} bytes", path.display()));
    }
    Ok(bytes)
}

fn parse_secret_key_bytes(raw: &[u8]) -> Result<[u8; SECRET_KEY_LEN], String> {
    if raw.len() == SECRET_KEY_LEN {
        let mut out = [0u8; SECRET_KEY_LEN];
        out.copy_from_slice(raw);
        return Ok(out);
    }
    let text = std::str::from_utf8(raw)
        .map_err(|_| String::from("iroh secret key must be 32 raw bytes or 64 hex characters"))?
        .trim();
    let mut decoded = HEXLOWER_PERMISSIVE
        .decode(text.as_bytes())
        .map_err(|err| format!("invalid hex iroh secret key: {err}"))?;
    if decoded.len() != SECRET_KEY_LEN {
        decoded.zeroize();
        return Err(String::from("hex iroh secret key must decode to exactly 32 bytes"));
    }
    let mut out = [0u8; SECRET_KEY_LEN];
    out.copy_from_slice(&decoded);
    decoded.zeroize();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_iroh_vault_addr_handles_ipv4_ipv6_and_rejects_http() {
        let key = generate_ephemeral_secret_key();
        let id_hex = key.public().to_string();

        let (id4, addr4) = parse_iroh_vault_addr(&format!("iroh://{id_hex}@127.0.0.1:8444")).expect("ipv4");
        assert_eq!(id4, key.public());
        assert_eq!(addr4, "127.0.0.1:8444".parse::<SocketAddr>().expect("v4"));

        let (id6, addr6) = parse_iroh_vault_addr(&format!("iroh://{id_hex}@[::1]:8444")).expect("ipv6");
        assert_eq!(id6, key.public());
        assert_eq!(addr6, "[::1]:8444".parse::<SocketAddr>().expect("v6"));

        assert!(parse_iroh_vault_addr("http://127.0.0.1:8443").is_err());
        assert!(parse_iroh_vault_addr("https://127.0.0.1:8443").is_err());
        assert!(parse_iroh_vault_addr(&format!("iroh://{id_hex}@127.0.0.1:0")).is_err());
        assert!(parse_iroh_vault_addr(&format!("iroh://{id_hex}@0.0.0.0:8444")).is_err());
        assert!(parse_iroh_vault_addr("iroh://deadbeef@127.0.0.1:8444").is_err());
    }

    #[test]
    fn load_secret_key_accepts_raw_and_hex_and_rejects_store_paths_and_symlinks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let raw_bytes = [0x42u8; 32];
        let raw_path = tmp.path().join("raw.key");
        fs::write(&raw_path, raw_bytes).expect("write raw key");
        let loaded_raw = load_secret_key_from_path(&raw_path).expect("load raw");
        assert_eq!(loaded_raw.to_bytes(), raw_bytes);

        let hex_path = tmp.path().join("hex.key");
        fs::write(&hex_path, format!("{}\n", HEXLOWER_PERMISSIVE.encode(&raw_bytes))).expect("write hex key");
        let loaded_hex = load_secret_key_from_path(&hex_path).expect("load hex");
        assert_eq!(loaded_hex.to_bytes(), raw_bytes);

        assert!(load_secret_key_from_path(Path::new("/nix/store/abc-key")).is_err());
        assert!(load_secret_key_from_path(Path::new("/mantle/store/abc-key")).is_err());

        #[cfg(unix)]
        {
            let link_path = tmp.path().join("link.key");
            std::os::unix::fs::symlink(&raw_path, &link_path).expect("symlink key");
            assert!(load_secret_key_from_path(&link_path).is_err());
        }
    }

    #[test]
    fn decode_vault_fetch_response_parses_real_nested_aspen_vault_error_object() {
        let raw_nested = br#"{"status":403,"error":{"code":"secret_unauthorized","message":"peer endpoint is not authorized for machine:aspen3"}}"#;
        let mut parsed: VaultFetchResponse = serde_json::from_slice(raw_nested).expect("parse nested error json");
        let err = decode_vault_fetch_response("machine:aspen3/app/tok", &mut parsed).expect_err("must deny");
        assert!(err.contains("status=403"), "err={err}");
        assert!(err.contains("code=secret_unauthorized"), "err={err}");
        assert!(err.contains("peer endpoint is not authorized"), "err={err}");

        let raw_flat = br#"{"status":400,"code":"secret_bad_request","error":"invalid id"}"#;
        let mut parsed_flat: VaultFetchResponse = serde_json::from_slice(raw_flat).expect("parse flat error json");
        let err_flat = decode_vault_fetch_response("shared/app/tok", &mut parsed_flat).expect_err("must deny");
        assert!(err_flat.contains("status=400"), "err={err_flat}");
        assert!(err_flat.contains("code=secret_bad_request"), "err={err_flat}");
        assert!(err_flat.contains("invalid id"), "err={err_flat}");
    }

    #[test]
    fn reject_immutable_store_path_blocks_relative_paths_under_store_cwd() {
        assert!(
            reject_immutable_store_path_with_cwd(Path::new("iroh.key"), Some(Path::new("/nix/store/abc-pkg"))).is_err()
        );
        assert!(
            reject_immutable_store_path_with_cwd(Path::new("./sub/iroh.key"), Some(Path::new("/mantle/store/xyz-pkg")))
                .is_err()
        );
        assert!(
            reject_immutable_store_path_with_cwd(Path::new("../store/abc-pkg/iroh.key"), Some(Path::new("/nix/var")))
                .is_err()
        );
        assert!(
            reject_immutable_store_path_with_cwd(Path::new("iroh.key"), Some(Path::new("/run/credentials/unit")))
                .is_ok()
        );
    }

    #[test]
    fn transport_json_handles_disabled_null_fields_and_rejects_untrusted_symlinks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let disabled_path = tmp.path().join("disabled.json");
        fs::write(
            &disabled_path,
            r#"{"enabled":false,"self_endpoint_id":null,"iroh_listen":null,"machine":"aspen3-server"}"#,
        )
        .expect("write disabled transport");
        let err = load_iroh_target_from_transport_json(&disabled_path).expect_err("disabled must fail cleanly");
        assert!(err.contains("is disabled"), "expected clean disabled error, got: {err}");

        #[cfg(unix)]
        {
            let target = tmp.path().join("untrusted-target.json");
            let key = generate_ephemeral_secret_key();
            fs::write(
                &target,
                serde_json::json!({
                    "enabled": true,
                    "self_endpoint_id": key.public().to_string(),
                    "iroh_listen": "127.0.0.1:8444"
                })
                .to_string(),
            )
            .expect("write target");
            let bad_link = tmp.path().join("bad-transport-link.json");
            std::os::unix::fs::symlink(&target, &bad_link).expect("symlink");
            let link_err = load_iroh_target_from_transport_json(&bad_link).expect_err("untrusted symlink must fail");
            assert!(
                link_err.contains("pointing outside /run/aspen-vault/, /etc/, /nix/store/, or /mantle/store/"),
                "err={link_err}"
            );
        }
    }

    #[test]
    fn resolve_iroh_target_prefers_runtime_over_static_and_respects_env_overrides() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let runtime_key = generate_ephemeral_secret_key();
        let static_key = generate_ephemeral_secret_key();
        let explicit_key = generate_ephemeral_secret_key();
        let env_addr_key = generate_ephemeral_secret_key();

        let runtime_path = tmp.path().join("run-aspen-vault-iroh-transport.json");
        let static_path = tmp.path().join("etc-aspen-vault-iroh-transport.json");
        let explicit_path = tmp.path().join("explicit-iroh-transport.json");

        fs::write(
            &static_path,
            serde_json::json!({
                "enabled": true,
                "self_endpoint_id": static_key.public().to_string(),
                "iroh_listen": "10.0.0.2:8444",
                "machine": "static-vault"
            })
            .to_string(),
        )
        .expect("write static transport");

        // 1. Only static exists -> falls back to static default.
        let fallback = resolve_iroh_target_with_paths(None, None, &runtime_path, &static_path).expect("static");
        assert_eq!(fallback.endpoint_id, static_key.public());
        assert_eq!(fallback.socket_addr, "10.0.0.2:8444".parse::<SocketAddr>().expect("v4"));
        assert_eq!(fallback.source, static_path.display().to_string());

        // 2. Both runtime and static exist -> runtime takes precedence over static.
        fs::write(
            &runtime_path,
            serde_json::json!({
                "enabled": true,
                "self_endpoint_id": runtime_key.public().to_string(),
                "iroh_listen": "10.99.0.5:8444",
                "machine": "roaming-vault"
            })
            .to_string(),
        )
        .expect("write runtime transport");
        let runtime = resolve_iroh_target_with_paths(None, None, &runtime_path, &static_path).expect("runtime");
        assert_eq!(runtime.endpoint_id, runtime_key.public());
        assert_eq!(runtime.socket_addr, "10.99.0.5:8444".parse::<SocketAddr>().expect("v4"));
        assert_eq!(runtime.source, runtime_path.display().to_string());

        // 3. Explicit ASPEN_VAULT_IROH_TRANSPORT_JSON overrides runtime & static.
        fs::write(
            &explicit_path,
            serde_json::json!({
                "enabled": true,
                "self_endpoint_id": explicit_key.public().to_string(),
                "iroh_listen": "192.168.1.9:8444"
            })
            .to_string(),
        )
        .expect("write explicit transport");
        let explicit =
            resolve_iroh_target_with_paths(None, Some(&explicit_path), &runtime_path, &static_path).expect("explicit");
        assert_eq!(explicit.endpoint_id, explicit_key.public());
        assert_eq!(explicit.socket_addr, "192.168.1.9:8444".parse::<SocketAddr>().expect("v4"));
        assert_eq!(explicit.source, explicit_path.display().to_string());

        // 4. Explicit ASPEN_VAULT_IROH_ADDR overrides everything.
        let addr_raw = format!("iroh://{}@127.0.0.1:9444", env_addr_key.public());
        let env_target =
            resolve_iroh_target_with_paths(Some(&addr_raw), Some(&explicit_path), &runtime_path, &static_path)
                .expect("addr override");
        assert_eq!(env_target.endpoint_id, env_addr_key.public());
        assert_eq!(env_target.socket_addr, "127.0.0.1:9444".parse::<SocketAddr>().expect("v4"));
        assert_eq!(env_target.source, ASPEN_VAULT_IROH_ADDR_ENV);
    }

    #[test]
    fn allowed_transport_symlink_targets_enforce_strict_prefixes() {
        assert!(is_allowed_transport_symlink_target(Path::new("/run/aspen-vault/iroh-transport.json")));
        assert!(is_allowed_transport_symlink_target(Path::new("/etc/aspen-vault/iroh-transport.json")));
        assert!(is_allowed_transport_symlink_target(Path::new("/nix/store/abc-vault/iroh-transport.json")));
        assert!(is_allowed_transport_symlink_target(Path::new("/mantle/store/abc-vault/iroh-transport.json")));

        assert!(!is_allowed_transport_symlink_target(Path::new("/run/aspen-vault-evil/iroh-transport.json")));
        assert!(!is_allowed_transport_symlink_target(Path::new("/tmp/iroh-transport.json")));
        assert!(!is_allowed_transport_symlink_target(Path::new("/var/tmp/iroh-transport.json")));
        assert!(!is_allowed_transport_symlink_target(Path::new("/home/brittonr/iroh-transport.json")));
    }
}
