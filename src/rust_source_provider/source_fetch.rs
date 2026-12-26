#![forbid(unsafe_code)]

//! Source archive acquisition, bounded HTTP/file fetch, and tar.gz extraction helpers.

use super::*;

struct StageSourceAcquisitionRequest<'a> {
    stage_id: &'a str,
    archive_dir: &'a Path,
    source_dir: &'a Path,
    sources: &'a [RustSourceProviderBootstrapSource],
    full_source_context: Option<&'a FullSourceRustExecutionContext>,
    verbose: bool,
}

pub(super) fn acquire_first_stage_sources(
    boundary: &RustSourceProviderFirstStageBoundary,
    verbose: bool,
) -> Result<Vec<RustSourceProviderFirstStageSourceAcquisition>, RustSourceProviderError> {
    acquire_stage_sources(StageSourceAcquisitionRequest {
        stage_id: &boundary.stage_id,
        archive_dir: &boundary.archive_dir,
        source_dir: &boundary.source_dir,
        sources: &boundary.sources,
        full_source_context: boundary.full_source_context.as_ref(),
        verbose,
    })
}

pub(super) fn acquire_rustc_stage1_sources(
    boundary: &RustSourceProviderRustcStage1Boundary,
    verbose: bool,
) -> Result<Vec<RustSourceProviderFirstStageSourceAcquisition>, RustSourceProviderError> {
    acquire_stage_sources(StageSourceAcquisitionRequest {
        stage_id: &boundary.stage_id,
        archive_dir: &boundary.archive_dir,
        source_dir: &boundary.source_dir,
        sources: &boundary.sources,
        full_source_context: boundary.full_source_context.as_ref(),
        verbose,
    })
}

pub(super) fn acquire_rustc_final_sources(
    boundary: &RustSourceProviderRustcFinalBoundary,
    verbose: bool,
) -> Result<Vec<RustSourceProviderFirstStageSourceAcquisition>, RustSourceProviderError> {
    acquire_stage_sources(StageSourceAcquisitionRequest {
        stage_id: &boundary.stage_id,
        archive_dir: &boundary.archive_dir,
        source_dir: &boundary.source_dir,
        sources: &boundary.sources,
        full_source_context: boundary.full_source_context.as_ref(),
        verbose,
    })
}

fn acquire_stage_sources(
    request: StageSourceAcquisitionRequest<'_>,
) -> Result<Vec<RustSourceProviderFirstStageSourceAcquisition>, RustSourceProviderError> {
    let StageSourceAcquisitionRequest {
        stage_id,
        archive_dir,
        source_dir,
        sources,
        full_source_context,
        verbose,
    } = request;
    assert!(!stage_id.trim().is_empty(), "stage id must not be empty");
    assert!(!sources.is_empty(), "stage sources must not be empty");
    assert!(!archive_dir.as_os_str().is_empty(), "archive dir must not be empty");
    rust_capability(BootstrapEffect::WriteOutput, || {
        fs::create_dir_all(archive_dir)
            .map_err(|err| RustSourceProviderError::Read(format!("create {}: {err}", archive_dir.display())))
    })?;
    rust_capability(BootstrapEffect::WriteOutput, || {
        fs::create_dir_all(source_dir)
            .map_err(|err| RustSourceProviderError::Read(format!("create {}: {err}", source_dir.display())))
    })?;
    let mut acquired = Vec::with_capacity(sources.len());
    for source in sources {
        acquired.push(acquire_stage_source(archive_dir, source_dir, source, full_source_context, verbose)?);
    }
    if acquired.len() != sources.len() {
        return Err(RustSourceProviderError::Fetch(format!("stage '{stage_id}' source acquisition count mismatch")));
    }
    Ok(acquired)
}

pub(super) fn acquire_stage_source(
    archive_dir: &Path,
    source_dir: &Path,
    source: &RustSourceProviderBootstrapSource,
    full_source_context: Option<&FullSourceRustExecutionContext>,
    verbose: bool,
) -> Result<RustSourceProviderFirstStageSourceAcquisition, RustSourceProviderError> {
    let source_component = safe_source_component(&source.id)?;
    ensure_supported_first_stage_archive(&source.url)?;
    let archive_path = archive_dir.join(format!("{source_component}.{FIRST_STAGE_SOURCE_ARCHIVE_EXTENSION}"));
    let extracted_path = source_dir.join(&source_component);
    let source_bytes = fetch_first_stage_source_bytes(source, full_source_context)?;
    let archive_sha256_hex = sha256_hex(&source_bytes.bytes);
    if archive_sha256_hex != source.sha256_hex {
        return Err(RustSourceProviderError::Digest(format!(
            "source '{}' digest mismatch: expected {}, got {archive_sha256_hex}",
            source.id, source.sha256_hex
        )));
    }
    rust_capability(BootstrapEffect::WriteOutput, || {
        fs::write(&archive_path, &source_bytes.bytes)
            .map_err(|err| RustSourceProviderError::Fetch(format!("write {}: {err}", archive_path.display())))
    })?;
    rust_capability(BootstrapEffect::WriteOutput, || prepare_empty_directory(&extracted_path))?;
    let archive_entry_count =
        rust_capability(BootstrapEffect::WriteOutput, || extract_first_stage_tar_gz(&archive_path, &extracted_path))?;
    let extracted_digest_blake3 =
        rust_capability(BootstrapEffect::VerifyOutput, || content_digest_blake3(&extracted_path))?;
    debug_assert_eq!(archive_sha256_hex, source.sha256_hex);
    debug_assert_eq!(extracted_digest_blake3.len(), BLAKE3_DIGEST_HEX_LEN);
    if verbose {
        eprintln!(
            "  acquired source {} sha256={} extracted={} entries={}",
            source.id,
            archive_sha256_hex,
            extracted_path.display(),
            archive_entry_count
        );
    }
    Ok(RustSourceProviderFirstStageSourceAcquisition {
        id: source.id.clone(),
        url: source.url.clone(),
        source_policy: source_bytes.source_policy.to_string(),
        source_input_path: source_bytes.source_input_path,
        archive_path,
        archive_sha256_hex,
        extracted_path,
        extracted_digest_blake3,
        archive_entry_count,
    })
}

pub(super) fn write_first_stage_sources_manifest(
    boundary: &RustSourceProviderFirstStageBoundary,
    sources: &[RustSourceProviderFirstStageSourceAcquisition],
) -> Result<(), RustSourceProviderError> {
    if sources.len() != boundary.sources.len() {
        return Err(RustSourceProviderError::Fetch("first stage sources manifest count mismatch".to_string()));
    }
    let manifest = serde_json::json!({
        "schema": FIRST_STAGE_SOURCES_MANIFEST_SCHEMA,
        "stage_id": boundary.stage_id,
        "route_plan_digest_blake3": boundary.route_plan_digest_blake3,
        "route_policy_digest_blake3": boundary.route_policy_digest_blake3,
        "source_count": sources.len(),
        "sources": sources,
        "blocked_reason": RUST_SOURCE_PROVIDER_BLOCKED_REASON,
    });
    write_json_pretty(&boundary.sources_manifest_path, &manifest, "first stage sources manifest")
}

pub(super) fn write_rustc_stage_sources_manifest(
    boundary: &RustSourceProviderRustcStageBoundary,
    sources: &[RustSourceProviderFirstStageSourceAcquisition],
    stage_label: &str,
    schema: &str,
    candidate_only: bool,
) -> Result<(), RustSourceProviderError> {
    if sources.len() != boundary.sources.len() {
        return Err(RustSourceProviderError::Fetch(format!("{stage_label} sources manifest count mismatch")));
    }
    debug_assert_eq!(sources.len(), boundary.sources.len());
    debug_assert!(!boundary.stage_id.is_empty());
    let mut manifest = serde_json::json!({
        "schema": schema,
        "stage_id": boundary.stage_id,
        "bootstrap_stage_id": boundary.bootstrap_stage_id,
        "route_plan_digest_blake3": boundary.route_plan_digest_blake3,
        "route_policy_digest_blake3": boundary.route_policy_digest_blake3,
        "source_count": sources.len(),
        "sources": sources,
        "bootstrap_provider_candidate": {
            "path": boundary.bootstrap_provider_candidate_dir.display().to_string(),
            "metadata_digest_blake3": boundary.bootstrap_provider_metadata_digest_blake3,
            "policy_digest_blake3": boundary.bootstrap_provider_policy_digest_blake3,
        },
        "next_blocked_reason": RUST_SOURCE_PROVIDER_BLOCKED_REASON,
    });
    if candidate_only && let Some(map) = manifest.as_object_mut() {
        map.insert("candidate_only".to_string(), serde_json::Value::Bool(true));
    }
    let label = format!("{stage_label} sources manifest");
    write_json_pretty(&boundary.sources_manifest_path, &manifest, &label)
}

pub(super) fn write_rustc_stage1_sources_manifest(
    boundary: &RustSourceProviderRustcStage1Boundary,
    sources: &[RustSourceProviderFirstStageSourceAcquisition],
) -> Result<(), RustSourceProviderError> {
    write_rustc_stage_sources_manifest(boundary, sources, "rustc stage1", RUSTC_STAGE1_SOURCES_MANIFEST_SCHEMA, false)
}

pub(super) fn write_rustc_final_sources_manifest(
    boundary: &RustSourceProviderRustcFinalBoundary,
    sources: &[RustSourceProviderFirstStageSourceAcquisition],
) -> Result<(), RustSourceProviderError> {
    write_rustc_stage_sources_manifest(boundary, sources, "rustc final", RUSTC_FINAL_SOURCES_MANIFEST_SCHEMA, true)
}

pub(super) fn select_first_stage_source<'a>(
    boundary: &'a RustSourceProviderFirstStageBoundary,
    id_prefix: &str,
) -> Result<&'a RustSourceProviderBootstrapSource, RustSourceProviderError> {
    let mut matches = boundary.sources.iter().filter(|source| source.id.starts_with(id_prefix));
    let Some(source) = matches.next() else {
        return Err(RustSourceProviderError::Build(format!(
            "first stage '{}' has no source with id prefix '{id_prefix}'",
            boundary.stage_id
        )));
    };
    if matches.next().is_none() {
        return Ok(source);
    }
    Err(RustSourceProviderError::Build(format!(
        "first stage '{}' has multiple sources with id prefix '{id_prefix}'",
        boundary.stage_id
    )))
}

pub(super) fn validate_first_stage_build_inputs(
    sources: &RustSourceProviderFirstStageBuildSources,
) -> Result<(), RustSourceProviderError> {
    require_first_stage_path(&sources.mrustc_path, "mrustc source dir", true)?;
    require_first_stage_path(&sources.rust_path, "Rust source dir", true)?;
    require_first_stage_path(&sources.mrustc_archive_path, "mrustc source archive", false)?;
    require_first_stage_path(&sources.rust_archive_path, "Rust source archive", false)?;
    require_first_stage_path(&sources.mrustc_path.join(FIRST_STAGE_MAKEFILE), "mrustc Makefile", false)?;
    require_first_stage_path(
        &sources.mrustc_path.join(FIRST_STAGE_MINICARGO_MAKEFILE),
        "mrustc minicargo makefile",
        false,
    )
}

pub(super) fn require_first_stage_path(
    path: &Path,
    label: &str,
    directory: bool,
) -> Result<(), RustSourceProviderError> {
    if directory && path.is_dir() {
        return Ok(());
    }
    if !directory && path.is_file() {
        return Ok(());
    }
    Err(RustSourceProviderError::Build(format!("missing {label}: {}", path.display())))
}

pub(super) fn validate_first_stage_build_product(path: &Path, label: &str) -> Result<(), RustSourceProviderError> {
    if path.is_file() || path.is_dir() {
        return Ok(());
    }
    Err(RustSourceProviderError::Build(format!("missing first-stage product {label}: {}", path.display())))
}

pub(super) fn fetch_first_stage_source_bytes(
    source: &RustSourceProviderBootstrapSource,
    full_source_context: Option<&FullSourceRustExecutionContext>,
) -> Result<RustSourceProviderSourceBytes, RustSourceProviderError> {
    if let Some(context) = full_source_context {
        return rust_capability(BootstrapEffect::ReadInput, || {
            read_full_source_archive_bytes(source, &context.rust_source_archive_dir)
        });
    }
    let parsed = url::Url::parse(&source.url)
        .map_err(|err| RustSourceProviderError::Fetch(format!("source '{}' url parse: {err}", source.id)))?;
    let bytes = match parsed.scheme() {
        "file" => rust_capability(BootstrapEffect::ReadInput, || read_file_url_limited(&source.id, &parsed))?,
        "http" | "https" => rust_capability(BootstrapEffect::FetchSources, || {
            fetch_http_source_bytes(HttpSourceRequest {
                source_id: &source.id,
                url: &source.url,
            })
        })?,
        scheme => {
            return Err(RustSourceProviderError::Fetch(format!(
                "source '{}' uses unsupported url scheme '{scheme}'",
                source.id
            )));
        }
    };
    Ok(RustSourceProviderSourceBytes {
        bytes,
        source_policy: "authenticated-network-or-file",
        source_input_path: None,
    })
}

pub(super) fn read_full_source_archive_bytes(
    source: &RustSourceProviderBootstrapSource,
    archive_dir: &Path,
) -> Result<RustSourceProviderSourceBytes, RustSourceProviderError> {
    let source_component = safe_source_component(&source.id)?;
    let path = archive_dir.join(format!("{source_component}.{FIRST_STAGE_SOURCE_ARCHIVE_EXTENSION}"));
    let metadata = fs::symlink_metadata(&path).map_err(|error| {
        RustSourceProviderError::Fetch(format!("offline source '{}' {}: {error}", source.id, path.display()))
    })?;
    if !metadata.file_type().is_file() || metadata.len() == 0 || metadata.len() > FIRST_STAGE_FETCH_MAX_BYTES {
        return Err(RustSourceProviderError::Fetch(format!(
            "offline source '{}' must be a nonempty bounded regular file without symlink traversal: {}",
            source.id,
            path.display()
        )));
    }
    let mut file = File::open(&path).map_err(|error| {
        RustSourceProviderError::Fetch(format!("offline source '{}' open {}: {error}", source.id, path.display()))
    })?;
    let bytes = read_limited_bytes(&mut file, &format!("offline source '{}' {}", source.id, path.display()))?;
    Ok(RustSourceProviderSourceBytes {
        bytes,
        source_policy: "authenticated-offline-only",
        source_input_path: Some(path),
    })
}

pub(super) fn read_file_url_limited(source_id: &str, url: &url::Url) -> Result<Vec<u8>, RustSourceProviderError> {
    let path = url
        .to_file_path()
        .map_err(|_| RustSourceProviderError::Fetch(format!("source '{source_id}' file url is not a local path")))?;
    let mut file = File::open(&path).map_err(|err| {
        RustSourceProviderError::Fetch(format!("source '{source_id}' open {}: {err}", path.display()))
    })?;
    read_limited_bytes(&mut file, &format!("source '{source_id}' {}", path.display()))
}

#[derive(Clone, Copy)]
pub(super) struct HttpSourceRequest<'a> {
    source_id: &'a str,
    url: &'a str,
}

pub(super) fn fetch_http_source_bytes(request: HttpSourceRequest<'_>) -> Result<Vec<u8>, RustSourceProviderError> {
    debug_assert!(!request.source_id.is_empty());
    debug_assert!(!request.url.is_empty());
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(FIRST_STAGE_FETCH_TIMEOUT_SECS)))
        .build()
        .into();
    let mut last_error = String::new();
    for attempt in 0..=FIRST_STAGE_FETCH_MAX_RETRIES {
        if attempt != 0 {
            sleep_before_first_stage_fetch_retry(request.url, attempt);
        }
        match fetch_http_source_once(&agent, request) {
            Ok(bytes) => return Ok(bytes),
            Err(err) => {
                last_error = err.to_string();
                if !is_transient_first_stage_fetch_error(&last_error) {
                    return Err(err);
                }
            }
        }
    }
    Err(RustSourceProviderError::Fetch(last_error))
}

pub(super) fn fetch_http_source_once(
    agent: &ureq::Agent,
    request: HttpSourceRequest<'_>,
) -> Result<Vec<u8>, RustSourceProviderError> {
    let response = agent.get(request.url).call().map_err(|err| {
        RustSourceProviderError::Fetch(format!("source '{}' {}: {err}", request.source_id, request.url))
    })?;
    let mut body = response.into_body();
    let mut reader = body.with_config().limit(FIRST_STAGE_FETCH_MAX_BYTES).reader();
    read_limited_bytes(&mut reader, &format!("source '{}' {}", request.source_id, request.url))
}

pub(super) fn sleep_before_first_stage_fetch_retry(url: &str, attempt: u32) {
    let exponent = attempt.saturating_sub(1).min(FIRST_STAGE_FETCH_MAX_RETRIES);
    let delay_ms = FIRST_STAGE_FETCH_RETRY_BASE_DELAY_MS.saturating_mul(1_u64 << exponent);
    eprintln!("  [rust-source-provider] retry {attempt}/{FIRST_STAGE_FETCH_MAX_RETRIES} for {url} after {delay_ms}ms");
    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
}

pub(super) fn read_limited_bytes(reader: &mut dyn Read, label: &str) -> Result<Vec<u8>, RustSourceProviderError> {
    let mut bytes = Vec::new();
    reader
        .take(FIRST_STAGE_FETCH_MAX_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|err| RustSourceProviderError::Fetch(format!("{label}: reading body: {err}")))?;
    if bytes.is_empty() {
        return Err(RustSourceProviderError::Fetch(format!("{label}: empty source body")));
    }
    Ok(bytes)
}

pub(super) fn is_transient_first_stage_fetch_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("network is unreachable")
        || lower.contains("connection reset")
        || lower.contains("timed out")
        || lower.contains("try again")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
}

pub(super) fn ensure_supported_first_stage_archive(url: &str) -> Result<(), RustSourceProviderError> {
    let lower = url.to_ascii_lowercase();
    if lower.ends_with(FIRST_STAGE_TAR_GZ_EXTENSION) || lower.ends_with(FIRST_STAGE_TGZ_EXTENSION) {
        return Ok(());
    }
    Err(RustSourceProviderError::Extract(format!("first stage source archive must be tar.gz/tgz: {url}")))
}

pub(super) fn prepare_empty_directory(path: &Path) -> Result<(), RustSourceProviderError> {
    if path.exists() && path.is_dir() {
        fs::remove_dir_all(path)
            .map_err(|err| RustSourceProviderError::Extract(format!("remove {}: {err}", path.display())))?;
    } else if path.exists() {
        fs::remove_file(path)
            .map_err(|err| RustSourceProviderError::Extract(format!("remove {}: {err}", path.display())))?;
    }
    fs::create_dir_all(path)
        .map_err(|err| RustSourceProviderError::Extract(format!("create {}: {err}", path.display())))
}

pub(super) fn extract_first_stage_tar_gz(archive_path: &Path, dest: &Path) -> Result<u32, RustSourceProviderError> {
    let file = File::open(archive_path)
        .map_err(|err| RustSourceProviderError::Extract(format!("open {}: {err}", archive_path.display())))?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    let mut entry_count = 0_u32;
    for entry in archive
        .entries()
        .map_err(|err| RustSourceProviderError::Extract(format!("read {}: {err}", archive_path.display())))?
    {
        entry_count = entry_count.checked_add(1).ok_or_else(|| {
            RustSourceProviderError::Extract("first stage archive entry count overflowed".to_string())
        })?;
        if entry_count > FIRST_STAGE_ARCHIVE_MAX_ENTRIES {
            return Err(RustSourceProviderError::Extract(format!(
                "first stage archive exceeds {FIRST_STAGE_ARCHIVE_MAX_ENTRIES} entries"
            )));
        }
        let entry = entry.map_err(|err| RustSourceProviderError::Extract(format!("read archive entry: {err}")))?;
        unpack_first_stage_entry(entry, dest)?;
    }
    if entry_count == 0 {
        return Err(RustSourceProviderError::Extract(format!("{} is empty", archive_path.display())));
    }
    debug_assert!(entry_count > 0);
    debug_assert!(entry_count <= FIRST_STAGE_ARCHIVE_MAX_ENTRIES);
    Ok(entry_count)
}

pub(super) fn unpack_first_stage_entry<R: Read>(
    mut entry: tar::Entry<'_, R>,
    dest: &Path,
) -> Result<(), RustSourceProviderError> {
    let raw_path = entry
        .path()
        .map_err(|err| RustSourceProviderError::Extract(format!("read archive path: {err}")))?
        .into_owned();
    let Some(relative_path) = strip_first_archive_component(&raw_path)? else {
        return Ok(());
    };
    let output_path = dest.join(relative_path);
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| RustSourceProviderError::Extract(format!("create {}: {err}", parent.display())))?;
    }
    entry
        .unpack(&output_path)
        .map_err(|err| RustSourceProviderError::Extract(format!("unpack {}: {err}", output_path.display())))?;
    Ok(())
}

pub(super) fn strip_first_archive_component(path: &Path) -> Result<Option<PathBuf>, RustSourceProviderError> {
    let mut components = path.components();
    let Some(first) = components.next() else {
        return Ok(None);
    };
    if !matches!(first, Component::Normal(_)) {
        return Err(RustSourceProviderError::Extract(format!("unsafe archive path {}", path.display())));
    }
    debug_assert!(matches!(first, Component::Normal(_)));
    let mut stripped = PathBuf::new();
    for component in components {
        match component {
            Component::Normal(part) => stripped.push(part),
            Component::CurDir => {}
            _ => return Err(RustSourceProviderError::Extract(format!("unsafe archive path {}", path.display()))),
        }
    }
    if stripped.as_os_str().is_empty() {
        return Ok(None);
    }
    debug_assert!(!stripped.is_absolute());
    Ok(Some(stripped))
}

pub(super) fn safe_source_component(source_id: &str) -> Result<String, RustSourceProviderError> {
    let mut components = Path::new(source_id).components();
    let Some(Component::Normal(first)) = components.next() else {
        return Err(RustSourceProviderError::Validate(format!("source id '{source_id}' is not a path component")));
    };
    if components.next().is_some() {
        return Err(RustSourceProviderError::Validate(format!(
            "source id '{source_id}' is not a single path component"
        )));
    }
    Ok(first.to_string_lossy().to_string())
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
    <sha2::Sha256 as sha2::Digest>::update(&mut hasher, bytes);
    data_encoding::HEXLOWER.encode(&<sha2::Sha256 as sha2::Digest>::finalize(hasher))
}
