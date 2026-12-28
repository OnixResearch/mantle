// r[impl mantlepkgs.functional_core]
// r[verify mantlepkgs.functional_core]
//! Deterministic CycloneDX 1.5 and SPDX 2.3 SBOM rendering and pure-Rust
//! `Cargo.lock` (v3/v4) dependency extraction.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Map;
use serde_json::Value;

pub const CYCLONEDX_SCHEMA_URL: &str = "http://cyclonedx.org/schema/bom-1.5.schema.json";
pub const CYCLONEDX_BOM_FORMAT: &str = "CycloneDX";
pub const CYCLONEDX_SPEC_VERSION: &str = "1.5";
pub const SPDX_VERSION_2_3: &str = "SPDX-2.3";
pub const SPDX_DATA_LICENSE: &str = "CC0-1.0";
pub const SPDX_DOCUMENT_ID: &str = "SPDXRef-DOCUMENT";
pub const MAX_CARGO_LOCK_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_SBOM_COMPONENTS: usize = 65_536;

const CYCLONEDX_SERIAL_DOMAIN: &[u8] = b"mantle.sbom.cyclonedx.v1.5";
const SPDX_NAMESPACE_DOMAIN: &[u8] = b"mantle.sbom.spdx.v2.3";
const SPDX_ID_COLLISION_DOMAIN: &[u8] = b"mantle.sbom.spdx.id.v1";
const DOMAIN_SEPARATOR: u8 = 0;
const HEX_DIGEST_LEN: usize = 64;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum SbomFormat {
    CycloneDx15,
    Spdx23,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum SbomComponentKind {
    Application,
    Library,
    Firmware,
    OperatingSystem,
}

impl SbomComponentKind {
    fn format_labels(self) -> (&'static str, &'static str) {
        match self {
            Self::Application => ("application", "APPLICATION"),
            Self::Library => ("library", "LIBRARY"),
            Self::Firmware => ("firmware", "FIRMWARE"),
            Self::OperatingSystem => ("operating-system", "OPERATING-SYSTEM"),
        }
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct SbomComponent {
    pub name: String,
    pub version: String,
    pub purl: String,
    pub component_type: SbomComponentKind,
    pub store_path: Option<String>,
    pub sha256: Option<String>,
    #[serde(default, alias = "blake3")]
    pub blake3_digest: Option<String>,
    pub licenses: Vec<String>,
    pub remediated_cves: Vec<String>,
    pub depends_on: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SbomDocumentInput {
    pub project_name: String,
    pub project_version: String,
    pub generated_at_utc: String,
    pub components: Vec<SbomComponent>,
}

/// Formats a Package URL (`pkg:cargo/<name>@<version>`).
pub fn format_cargo_purl(name: &str, version: &str) -> String {
    format!("pkg:cargo/{}@{}", encode_purl_segment(name), encode_purl_segment(version))
}

/// Formats a Mantle Package URL (`pkg:mantle/<name>@<version>`).
pub fn format_mantle_purl(name: &str, version: &str) -> String {
    format!("pkg:mantle/{}@{}", encode_purl_segment(name), encode_purl_segment(version))
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum LockSection {
    Header,
    Package,
    Other,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum LockArrayState {
    Idle,
    Dependencies { expect_comma: bool },
}

struct ParsedLockPackage {
    line_number: usize,
    name: Option<String>,
    version: Option<String>,
    source: Option<String>,
    checksum: Option<String>,
    raw_dependencies: Vec<String>,
    seen_keys: BTreeSet<String>,
}

impl ParsedLockPackage {
    fn new(line_number: usize) -> Self {
        Self {
            line_number,
            name: None,
            version: None,
            source: None,
            checksum: None,
            raw_dependencies: Vec::new(),
            seen_keys: BTreeSet::new(),
        }
    }
}

/// Pure-Rust parser for `Cargo.lock` (v3/v4) producing deterministic
/// `SbomComponent` entries with `pkg:cargo/<name>@<version>` PURLs, SHA-256
/// checksums, and resolved dependency edges.
pub fn parse_cargo_lock_components(cargo_lock_toml: &str) -> Result<Vec<SbomComponent>, String> {
    if cargo_lock_toml.len() > MAX_CARGO_LOCK_BYTES {
        return Err(format!("Cargo.lock input exceeds maximum size of {MAX_CARGO_LOCK_BYTES} bytes"));
    }
    if cargo_lock_toml.trim().is_empty() {
        return Err("Cargo.lock input is empty".into());
    }

    let raw_packages = parse_lock_packages(cargo_lock_toml)?;
    if raw_packages.is_empty() {
        return Err("Cargo.lock contains no [[package]] entries".into());
    }

    let mut versions_by_name: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for pkg in &raw_packages {
        let name = pkg
            .name
            .as_deref()
            .ok_or_else(|| format!("Cargo.lock [[package]] at line {} missing 'name'", pkg.line_number))?;
        let version = pkg
            .version
            .as_deref()
            .ok_or_else(|| format!("Cargo.lock [[package]] at line {} missing 'version'", pkg.line_number))?;
        versions_by_name.entry(name).or_default().insert(version);
    }

    let mut components = Vec::with_capacity(raw_packages.len());
    for pkg in &raw_packages {
        let name = pkg
            .name
            .as_deref()
            .ok_or_else(|| format!("Cargo.lock [[package]] at line {} missing 'name'", pkg.line_number))?;
        let version = pkg
            .version
            .as_deref()
            .ok_or_else(|| format!("Cargo.lock [[package]] at line {} missing 'version'", pkg.line_number))?;
        let purl = format_cargo_purl(name, version);
        let mut depends_on = Vec::with_capacity(pkg.raw_dependencies.len());
        for raw_dep in &pkg.raw_dependencies {
            if let Some(resolved_dep) = resolve_cargo_lock_dep(raw_dep, &versions_by_name) {
                depends_on.push(resolved_dep);
            }
        }
        depends_on.sort();
        depends_on.dedup();

        components.push(SbomComponent {
            name: name.to_string(),
            version: version.to_string(),
            purl,
            component_type: SbomComponentKind::Library,
            store_path: None,
            sha256: pkg.checksum.clone(),
            blake3_digest: None,
            licenses: Vec::new(),
            remediated_cves: Vec::new(),
            depends_on,
        });
    }

    components.sort();
    debug_assert_eq!(components.len(), raw_packages.len());
    Ok(components)
}

fn parse_lock_packages(cargo_lock_toml: &str) -> Result<Vec<ParsedLockPackage>, String> {
    let mut packages = Vec::new();
    let mut current: Option<ParsedLockPackage> = None;
    let mut section = LockSection::Header;
    let mut array_state = LockArrayState::Idle;
    let mut seen_header_keys: BTreeSet<String> = BTreeSet::new();

    for (idx, raw_line) in cargo_lock_toml.lines().enumerate() {
        let line_number = idx.saturating_add(1);
        let stripped = strip_toml_comment(raw_line)?;
        let line = stripped.trim();
        if line.is_empty() {
            continue;
        }

        if let LockArrayState::Dependencies { expect_comma } = array_state {
            let pkg = current.as_mut().ok_or_else(|| format!("internal parser state error at line {line_number}"))?;
            array_state = parse_toml_string_array_fragment(line, line_number, expect_comma, &mut pkg.raw_dependencies)?;
            continue;
        }

        if line.starts_with('[') {
            if let Some(inner) = line.strip_prefix("[[").and_then(|rest| rest.strip_suffix("]]")) {
                let table_name = inner.trim();
                if table_name.is_empty() || table_name.contains(['[', ']']) {
                    return Err(format!("malformed TOML array table header at line {line_number}"));
                }
                flush_lock_package(&mut current, &mut packages)?;
                if table_name == "package" {
                    current = Some(ParsedLockPackage::new(line_number));
                    section = LockSection::Package;
                } else {
                    section = LockSection::Other;
                }
                continue;
            }
            if !line.starts_with("[[")
                && !line.ends_with("]]")
                && let Some(inner) = line.strip_prefix('[').and_then(|rest| rest.strip_suffix(']'))
            {
                let table_name = inner.trim();
                if table_name.is_empty() || table_name.contains(['[', ']']) {
                    return Err(format!("malformed TOML table header at line {line_number}"));
                }
                flush_lock_package(&mut current, &mut packages)?;
                section = LockSection::Other;
                continue;
            }
            return Err(format!("malformed TOML table header at line {line_number}"));
        }

        let Some((raw_key, raw_value)) = line.split_once('=') else {
            return Err(format!("invalid Cargo.lock line {line_number}: expected 'key = value'"));
        };
        let key = raw_key.trim();
        let value = raw_value.trim();
        if key.is_empty() {
            return Err(format!("empty key in Cargo.lock at line {line_number}"));
        }

        match section {
            LockSection::Header => {
                if !seen_header_keys.insert(key.to_string()) {
                    return Err(format!("duplicate header key '{key}' in Cargo.lock at line {line_number}"));
                }
                if key == "version" {
                    validate_lockfile_version(value, line_number)?;
                }
            }
            LockSection::Package => {
                let pkg = current
                    .as_mut()
                    .ok_or_else(|| format!("field '{key}' outside [[package]] at line {line_number}"))?;
                array_state = apply_package_field(pkg, key, value, line_number)?;
            }
            LockSection::Other => {}
        }
    }

    if matches!(array_state, LockArrayState::Dependencies { .. }) {
        return Err("unterminated dependencies array in Cargo.lock".into());
    }
    flush_lock_package(&mut current, &mut packages)?;
    Ok(packages)
}

fn validate_lockfile_version(value: &str, line_number: usize) -> Result<(), String> {
    match value {
        "1" | "2" | "3" | "4" => Ok(()),
        _ => Err(format!("unsupported Cargo.lock version '{value}' at line {line_number}")),
    }
}

fn apply_package_field(
    pkg: &mut ParsedLockPackage,
    key: &str,
    value: &str,
    line_number: usize,
) -> Result<LockArrayState, String> {
    if !pkg.seen_keys.insert(key.to_string()) {
        return Err(format!("duplicate key '{key}' in Cargo.lock [[package]] at line {line_number}"));
    }
    match key {
        "name" => {
            let parsed = parse_toml_basic_string(value, line_number)?;
            validate_non_empty_text(&parsed, "package name")?;
            pkg.name = Some(parsed);
            Ok(LockArrayState::Idle)
        }
        "version" => {
            let parsed = parse_toml_basic_string(value, line_number)?;
            validate_non_empty_text(&parsed, "package version")?;
            pkg.version = Some(parsed);
            Ok(LockArrayState::Idle)
        }
        "source" => {
            let parsed = parse_toml_basic_string(value, line_number)?;
            pkg.source = Some(parsed);
            Ok(LockArrayState::Idle)
        }
        "checksum" => {
            let parsed = parse_toml_basic_string(value, line_number)?;
            let normalized = normalize_hex_digest(&parsed, "Cargo.lock checksum")?;
            pkg.checksum = Some(normalized);
            Ok(LockArrayState::Idle)
        }
        "dependencies" => {
            let Some(after_open) = value.strip_prefix('[') else {
                return Err(format!("expected '[' for dependencies at line {line_number}"));
            };
            parse_toml_string_array_fragment(after_open, line_number, false, &mut pkg.raw_dependencies)
        }
        _ => Ok(LockArrayState::Idle),
    }
}

fn flush_lock_package(
    current: &mut Option<ParsedLockPackage>,
    packages: &mut Vec<ParsedLockPackage>,
) -> Result<(), String> {
    let Some(pkg) = current.take() else {
        return Ok(());
    };
    if pkg.name.is_none() {
        return Err(format!("Cargo.lock [[package]] at line {} missing 'name'", pkg.line_number));
    }
    if pkg.version.is_none() {
        return Err(format!("Cargo.lock [[package]] at line {} missing 'version'", pkg.line_number));
    }
    if packages.len() >= MAX_SBOM_COMPONENTS {
        return Err(format!("Cargo.lock exceeds maximum component limit of {MAX_SBOM_COMPONENTS}"));
    }
    packages.push(pkg);
    Ok(())
}

fn strip_toml_comment(line: &str) -> Result<&str, String> {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return Ok(&line[..idx]),
            _ => {}
        }
    }
    if in_quotes {
        return Err("unterminated string literal in Cargo.lock".into());
    }
    Ok(line)
}

fn parse_toml_basic_string(raw: &str, line_number: usize) -> Result<String, String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('"') {
        return Err(format!("expected double-quoted string at line {line_number}"));
    }
    let (parsed, tail) = consume_quoted_prefix(trimmed, line_number)?;
    if !tail.trim().is_empty() {
        return Err(format!("unexpected trailing tokens after string literal at line {line_number}"));
    }
    Ok(parsed)
}

fn unescape_toml_string(inner: &str, line_number: usize) -> Result<String, String> {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let escaped = chars.next().ok_or_else(|| format!("trailing backslash in string at line {line_number}"))?;
            match escaped {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                other => out.push(other),
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

fn parse_toml_string_array_fragment(
    fragment: &str,
    line_number: usize,
    mut expect_comma: bool,
    out: &mut Vec<String>,
) -> Result<LockArrayState, String> {
    let mut rest = fragment.trim_start();
    while !rest.is_empty() {
        if let Some(after_close) = rest.strip_prefix(']') {
            if !after_close.trim().is_empty() {
                return Err(format!("unexpected trailing tokens after ']' at line {line_number}"));
            }
            return Ok(LockArrayState::Idle);
        }
        if let Some(after_comma) = rest.strip_prefix(',') {
            if !expect_comma {
                return Err(format!("unexpected ',' in dependencies array at line {line_number}"));
            }
            expect_comma = false;
            rest = after_comma.trim_start();
            continue;
        }
        if expect_comma {
            return Err(format!("expected ',' or ']' in dependencies array at line {line_number}"));
        }
        if !rest.starts_with('"') {
            return Err(format!("expected quoted dependency string at line {line_number}"));
        }
        let (parsed, tail) = consume_quoted_prefix(rest, line_number)?;
        validate_non_empty_text(&parsed, "Cargo.lock dependency")?;
        out.push(parsed);
        expect_comma = true;
        rest = tail.trim_start();
    }
    Ok(LockArrayState::Dependencies { expect_comma })
}

fn consume_quoted_prefix(input: &str, line_number: usize) -> Result<(String, &str), String> {
    let after_open = input.strip_prefix('"').ok_or_else(|| format!("expected opening quote at line {line_number}"))?;
    let mut escaped = false;
    for (idx, ch) in after_open.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => {
                let raw_inner = &after_open[..idx];
                let unescaped = unescape_toml_string(raw_inner, line_number)?;
                let remaining = &after_open[idx + 1..];
                return Ok((unescaped, remaining));
            }
            _ => {}
        }
    }
    Err(format!("unterminated dependency string at line {line_number}"))
}

fn resolve_cargo_lock_dep(raw_dep: &str, versions_by_name: &BTreeMap<&str, BTreeSet<&str>>) -> Option<String> {
    let mut parts = raw_dep.split_whitespace();
    let name = parts.next()?;
    let maybe_version = parts.next().filter(|token| !token.starts_with('('));
    if let Some(version) = maybe_version {
        return Some(format_cargo_purl(name, version));
    }
    if let Some(versions) = versions_by_name.get(name)
        && versions.len() == 1
        && let Some(only_version) = versions.iter().next()
    {
        return Some(format_cargo_purl(name, only_version));
    }
    Some(format!("pkg:cargo/{}", encode_purl_segment(name)))
}

struct NormalizedComponent {
    component: SbomComponent,
    bom_ref: String,
    spdx_id: String,
    cdx_depends_on: Vec<String>,
    spdx_depends_on: Vec<String>,
}

/// Renders a deterministic, spec-compliant CycloneDX 1.5 or SPDX 2.3 JSON SBOM.
pub fn render_sbom_json(input: &SbomDocumentInput, format: SbomFormat) -> Result<String, String> {
    validate_document_header(input)?;
    let (normalized, depended_on) = normalize_components(&input.components)?;
    let doc = match format {
        SbomFormat::CycloneDx15 => build_cyclonedx_15_document(input, &normalized, &depended_on),
        SbomFormat::Spdx23 => build_spdx_23_document(input, &normalized, &depended_on),
    };
    serde_json::to_string_pretty(&doc).map_err(|err| format!("failed to serialize SBOM JSON: {err}"))
}

fn validate_document_header(input: &SbomDocumentInput) -> Result<(), String> {
    validate_non_empty_text(&input.project_name, "project_name")?;
    validate_non_empty_text(&input.project_version, "project_version")?;
    validate_non_empty_text(&input.generated_at_utc, "generated_at_utc")?;
    if input.generated_at_utc.chars().any(char::is_whitespace) {
        return Err("generated_at_utc must not contain whitespace".into());
    }
    Ok(())
}

fn normalize_components(
    raw_components: &[SbomComponent],
) -> Result<(Vec<NormalizedComponent>, BTreeSet<usize>), String> {
    if raw_components.len() > MAX_SBOM_COMPONENTS {
        return Err(format!("SBOM input exceeds maximum component limit of {MAX_SBOM_COMPONENTS}"));
    }
    let mut prepared = Vec::with_capacity(raw_components.len());
    for raw in raw_components {
        prepared.push(sanitize_component(raw)?);
    }
    prepared.sort();
    let coalesced = dedup_and_coalesce_components(prepared);
    let coalesced_len = coalesced.len();

    let mut used_bom_refs = BTreeSet::new();
    let mut used_spdx_ids = BTreeSet::new();
    let mut normalized = Vec::with_capacity(coalesced_len);

    for component in coalesced {
        let bom_ref = allocate_unique_bom_ref(&component.purl, &mut used_bom_refs);
        let spdx_id = allocate_unique_spdx_id(&component.name, &component.version, &component.purl, &mut used_spdx_ids);
        normalized.push(NormalizedComponent {
            component,
            bom_ref,
            spdx_id,
            cdx_depends_on: Vec::new(),
            spdx_depends_on: Vec::new(),
        });
    }

    let depended_on = wire_component_dependencies(&mut normalized);
    debug_assert_eq!(normalized.len(), coalesced_len);
    Ok((normalized, depended_on))
}

fn components_share_identity(left: &SbomComponent, right: &SbomComponent) -> bool {
    left.name == right.name
        && left.version == right.version
        && left.purl == right.purl
        && left.component_type == right.component_type
        && left.store_path == right.store_path
        && left.sha256 == right.sha256
        && left.blake3_digest == right.blake3_digest
}

fn merge_sorted_unique(target: &mut Vec<String>, extra: Vec<String>) {
    if extra.is_empty() {
        return;
    }
    target.extend(extra);
    target.sort();
    target.dedup();
}

fn dedup_and_coalesce_components(sorted_components: Vec<SbomComponent>) -> Vec<SbomComponent> {
    let mut coalesced: Vec<SbomComponent> = Vec::with_capacity(sorted_components.len());
    for component in sorted_components {
        if let Some(last) = coalesced.last_mut()
            && components_share_identity(last, &component)
        {
            merge_sorted_unique(&mut last.licenses, component.licenses);
            merge_sorted_unique(&mut last.remediated_cves, component.remediated_cves);
            merge_sorted_unique(&mut last.depends_on, component.depends_on);
            continue;
        }
        coalesced.push(component);
    }
    coalesced
}

fn sanitize_component(raw: &SbomComponent) -> Result<SbomComponent, String> {
    validate_non_empty_text(&raw.name, "component.name")?;
    validate_non_empty_text(&raw.version, "component.version")?;
    let name = raw.name.trim();
    let version = raw.version.trim();
    let purl = if raw.purl.trim().is_empty() {
        format_mantle_purl(name, version)
    } else {
        validate_non_empty_text(&raw.purl, "component.purl")?;
        raw.purl.trim().to_string()
    };
    let store_path = match &raw.store_path {
        Some(path) => {
            validate_non_empty_text(path, "component.store_path")?;
            Some(path.trim().to_string())
        }
        None => None,
    };
    let sha256 = match &raw.sha256 {
        Some(digest) => Some(normalize_hex_digest(digest, "component.sha256")?),
        None => None,
    };
    let blake3_digest = match &raw.blake3_digest {
        Some(digest) => Some(normalize_hex_digest(digest, "component.blake3_digest")?),
        None => None,
    };
    let licenses = normalize_string_list(&raw.licenses, "component.licenses")?;
    let remediated_cves = normalize_string_list(&raw.remediated_cves, "component.remediated_cves")?;
    let depends_on = normalize_string_list(&raw.depends_on, "component.depends_on")?;

    Ok(SbomComponent {
        name: name.to_string(),
        version: version.to_string(),
        purl,
        component_type: raw.component_type,
        store_path,
        sha256,
        blake3_digest,
        licenses,
        remediated_cves,
        depends_on,
    })
}

fn normalize_string_list(items: &[String], field: &str) -> Result<Vec<String>, String> {
    let mut normalized = Vec::with_capacity(items.len());
    for item in items {
        validate_non_empty_text(item, field)?;
        normalized.push(item.trim().to_string());
    }
    normalized.sort();
    normalized.dedup();
    Ok(normalized)
}

fn allocate_unique_bom_ref(base: &str, used: &mut BTreeSet<String>) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}#{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix = suffix.saturating_add(1);
    }
}

fn allocate_unique_spdx_id(name: &str, version: &str, purl: &str, used: &mut BTreeSet<String>) -> String {
    let base = format!("SPDXRef-Package-{}-{}", sanitize_spdx_token(name), sanitize_spdx_token(version));
    if used.insert(base.clone()) {
        return base;
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(SPDX_ID_COLLISION_DOMAIN);
    hasher.update(&[DOMAIN_SEPARATOR]);
    hasher.update(purl.as_bytes());
    let digest = hasher.finalize().to_hex();
    let short = &digest.as_str()[..8];
    let hashed = format!("{base}-{short}");
    if used.insert(hashed.clone()) {
        return hashed;
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{hashed}-{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix = suffix.saturating_add(1);
    }
}

fn wire_component_dependencies(normalized: &mut [NormalizedComponent]) -> BTreeSet<usize> {
    let mut by_purl: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut by_name_version: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut by_name: BTreeMap<String, Vec<usize>> = BTreeMap::new();

    for (idx, item) in normalized.iter().enumerate() {
        by_purl.entry(item.component.purl.clone()).or_default().push(idx);
        let name_ver = format!("{}@{}", item.component.name, item.component.version);
        by_name_version.entry(name_ver).or_default().push(idx);
        by_name.entry(item.component.name.clone()).or_default().push(idx);
    }

    let bom_refs: Vec<String> = normalized.iter().map(|item| item.bom_ref.clone()).collect();
    let spdx_ids: Vec<String> = normalized.iter().map(|item| item.spdx_id.clone()).collect();
    let mut depended_on = BTreeSet::new();

    for (idx, item) in normalized.iter_mut().enumerate() {
        let mut cdx_set = BTreeSet::new();
        let mut spdx_set = BTreeSet::new();
        for raw_dep in &item.component.depends_on {
            let target_idx = by_purl
                .get(raw_dep)
                .and_then(|indices| indices.first().copied())
                .or_else(|| by_name_version.get(raw_dep).and_then(|indices| indices.first().copied()))
                .or_else(|| {
                    by_name
                        .get(raw_dep)
                        .filter(|indices| indices.len() == 1)
                        .and_then(|indices| indices.first().copied())
                });

            if let Some(target) = target_idx
                && target != idx
            {
                depended_on.insert(target);
                cdx_set.insert(bom_refs[target].clone());
                spdx_set.insert(spdx_ids[target].clone());
            }
        }
        item.cdx_depends_on = cdx_set.into_iter().collect();
        item.spdx_depends_on = spdx_set.into_iter().collect();
    }

    depended_on
}

fn build_cyclonedx_15_document(
    input: &SbomDocumentInput,
    components: &[NormalizedComponent],
    depended_on: &BTreeSet<usize>,
) -> Value {
    let root_purl = format_mantle_purl(&input.project_name, &input.project_version);
    let mut root_ref = root_purl.clone();
    if components.iter().any(|item| item.bom_ref == root_ref) {
        root_ref = format!("root:{root_purl}");
        let mut suffix = 2usize;
        while components.iter().any(|item| item.bom_ref == root_ref) {
            root_ref = format!("root:{root_purl}#{suffix}");
            suffix = suffix.saturating_add(1);
        }
    }

    let serial_number = deterministic_cyclonedx_serial(input, components);
    let cdx_components: Vec<Value> = components.iter().map(cyclonedx_component_value).collect();
    let dependencies = build_cyclonedx_dependencies(&root_ref, components, depended_on);
    let vulnerabilities = build_cyclonedx_vulnerabilities(components);

    let mut root_component = Map::new();
    root_component.insert("type".into(), Value::String(SbomComponentKind::Application.format_labels().0.into()));
    root_component.insert("bom-ref".into(), Value::String(root_ref));
    root_component.insert("name".into(), Value::String(input.project_name.trim().into()));
    root_component.insert("version".into(), Value::String(input.project_version.trim().into()));
    root_component.insert("purl".into(), Value::String(root_purl));

    let mut tool_component = Map::new();
    tool_component.insert("type".into(), Value::String("application".into()));
    tool_component.insert("name".into(), Value::String("mantle".into()));
    tool_component.insert("version".into(), Value::String("0.1.0".into()));

    let mut tools = Map::new();
    tools.insert("components".into(), Value::Array(vec![Value::Object(tool_component)]));

    let mut metadata = Map::new();
    metadata.insert("timestamp".into(), Value::String(input.generated_at_utc.trim().into()));
    metadata.insert("tools".into(), Value::Object(tools));
    metadata.insert("component".into(), Value::Object(root_component));

    let mut doc = Map::new();
    doc.insert("$schema".into(), Value::String(CYCLONEDX_SCHEMA_URL.into()));
    doc.insert("bomFormat".into(), Value::String(CYCLONEDX_BOM_FORMAT.into()));
    doc.insert("specVersion".into(), Value::String(CYCLONEDX_SPEC_VERSION.into()));
    doc.insert("serialNumber".into(), Value::String(serial_number));
    doc.insert("version".into(), Value::Number(1u64.into()));
    doc.insert("metadata".into(), Value::Object(metadata));
    doc.insert("components".into(), Value::Array(cdx_components));
    doc.insert("dependencies".into(), Value::Array(dependencies));
    doc.insert("vulnerabilities".into(), Value::Array(vulnerabilities));
    Value::Object(doc)
}

fn cyclonedx_component_value(item: &NormalizedComponent) -> Value {
    let comp = &item.component;
    let mut obj = Map::new();
    obj.insert("type".into(), Value::String(comp.component_type.format_labels().0.into()));
    obj.insert("bom-ref".into(), Value::String(item.bom_ref.clone()));
    obj.insert("name".into(), Value::String(comp.name.clone()));
    obj.insert("version".into(), Value::String(comp.version.clone()));
    obj.insert("purl".into(), Value::String(comp.purl.clone()));

    let mut hashes = Vec::new();
    if let Some(sha256) = &comp.sha256 {
        hashes.push(json_pair("alg", "SHA-256", "content", sha256));
    }
    if let Some(blake3_digest) = &comp.blake3_digest {
        hashes.push(json_pair("alg", "BLAKE3", "content", blake3_digest));
    }
    if !hashes.is_empty() {
        obj.insert("hashes".into(), Value::Array(hashes));
    }

    if !comp.licenses.is_empty() {
        let licenses: Vec<Value> = comp.licenses.iter().map(|lic| cyclonedx_license_value(lic)).collect();
        obj.insert("licenses".into(), Value::Array(licenses));
    }

    let mut properties = Vec::new();
    if let Some(store_path) = &comp.store_path {
        properties.push(json_pair("name", "mantle:store_path", "value", store_path));
    }
    for cve in &comp.remediated_cves {
        properties.push(json_pair("name", "mantle:remediated_cve", "value", cve));
    }
    if !properties.is_empty() {
        obj.insert("properties".into(), Value::Array(properties));
    }

    Value::Object(obj)
}

fn cyclonedx_license_value(license: &str) -> Value {
    let is_expression = license.contains(" OR ") || license.contains(" AND ") || license.contains(" WITH ");
    let mut entry = Map::new();
    if is_expression {
        entry.insert("expression".into(), Value::String(license.into()));
    } else {
        let mut inner = Map::new();
        inner.insert("id".into(), Value::String(license.into()));
        entry.insert("license".into(), Value::Object(inner));
    }
    Value::Object(entry)
}

fn build_cyclonedx_dependencies(
    root_ref: &str,
    components: &[NormalizedComponent],
    depended_on: &BTreeSet<usize>,
) -> Vec<Value> {
    let top_level_refs: Vec<Value> = top_level_indices(components.len(), depended_on)
        .into_iter()
        .map(|idx| Value::String(components[idx].bom_ref.clone()))
        .collect();

    let mut deps = Vec::with_capacity(components.len().saturating_add(1));
    let mut root_dep = Map::new();
    root_dep.insert("ref".into(), Value::String(root_ref.into()));
    root_dep.insert("dependsOn".into(), Value::Array(top_level_refs));
    deps.push(Value::Object(root_dep));

    for item in components {
        let mut entry = Map::new();
        entry.insert("ref".into(), Value::String(item.bom_ref.clone()));
        entry
            .insert("dependsOn".into(), Value::Array(item.cdx_depends_on.iter().cloned().map(Value::String).collect()));
        deps.push(Value::Object(entry));
    }
    deps
}

fn build_cyclonedx_vulnerabilities(components: &[NormalizedComponent]) -> Vec<Value> {
    let mut by_cve: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for item in components {
        for cve in &item.component.remediated_cves {
            by_cve.entry(cve.as_str()).or_default().insert(item.bom_ref.as_str());
        }
    }

    let mut vulnerabilities = Vec::with_capacity(by_cve.len());
    for (cve_id, affected_refs) in by_cve {
        let mut source = Map::new();
        source.insert("name".into(), Value::String(advisory_source_name(cve_id).into()));

        let mut analysis = Map::new();
        analysis.insert("state".into(), Value::String("resolved".into()));
        analysis.insert("response".into(), Value::Array(vec![Value::String("update".into())]));
        analysis.insert(
            "detail".into(),
            Value::String("Remediated in Mantle store build (not_affected in resolved closure)".into()),
        );

        let affects: Vec<Value> = affected_refs
            .into_iter()
            .map(|bom_ref| {
                let mut target = Map::new();
                target.insert("ref".into(), Value::String(bom_ref.into()));
                Value::Object(target)
            })
            .collect();

        let mut vuln = Map::new();
        vuln.insert("id".into(), Value::String(cve_id.into()));
        vuln.insert("source".into(), Value::Object(source));
        vuln.insert("analysis".into(), Value::Object(analysis));
        vuln.insert("affects".into(), Value::Array(affects));
        vulnerabilities.push(Value::Object(vuln));
    }
    vulnerabilities
}

fn advisory_source_name(cve_id: &str) -> &'static str {
    if cve_id.starts_with("CVE-") {
        "NVD"
    } else if cve_id.starts_with("GHSA-") {
        "GHSA"
    } else if cve_id.starts_with("RUSTSEC-") {
        "RustSec"
    } else if cve_id.starts_with("OSV-") {
        "OSV"
    } else {
        "Mantle"
    }
}

fn build_spdx_23_document(
    input: &SbomDocumentInput,
    components: &[NormalizedComponent],
    depended_on: &BTreeSet<usize>,
) -> Value {
    let project_name = input.project_name.trim();
    let project_version = input.project_version.trim();
    let matching_root_idx = components
        .iter()
        .position(|item| item.component.name == project_name && item.component.version == project_version);

    let mut packages = Vec::with_capacity(components.len().saturating_add(1));
    let root_spdx_id = if let Some(idx) = matching_root_idx {
        components[idx].spdx_id.clone()
    } else {
        let synthetic_id =
            format!("SPDXRef-Root-{}-{}", sanitize_spdx_token(project_name), sanitize_spdx_token(project_version));
        packages.push(spdx_root_package_value(&synthetic_id, project_name, project_version));
        synthetic_id
    };

    for item in components {
        packages.push(spdx_component_package_value(item));
    }

    let mut relationships = Vec::new();
    relationships.push(spdx_relationship_value(SPDX_DOCUMENT_ID, "DESCRIBES", &root_spdx_id));

    if matching_root_idx.is_none() {
        for idx in top_level_indices(components.len(), depended_on) {
            relationships.push(spdx_relationship_value(&root_spdx_id, "DEPENDS_ON", &components[idx].spdx_id));
        }
    }

    for item in components {
        for dep_spdx_id in &item.spdx_depends_on {
            relationships.push(spdx_relationship_value(&item.spdx_id, "DEPENDS_ON", dep_spdx_id));
        }
    }

    let mut creation_info = Map::new();
    creation_info.insert("created".into(), Value::String(input.generated_at_utc.trim().into()));
    creation_info
        .insert("creators".into(), Value::Array(vec![Value::String("Tool: mantlepkgs-core-sbom-0.1.0".into())]));

    let mut doc = Map::new();
    doc.insert("spdxVersion".into(), Value::String(SPDX_VERSION_2_3.into()));
    doc.insert("dataLicense".into(), Value::String(SPDX_DATA_LICENSE.into()));
    doc.insert("SPDXID".into(), Value::String(SPDX_DOCUMENT_ID.into()));
    doc.insert("name".into(), Value::String(format!("{project_name}-{project_version}-sbom")));
    doc.insert("documentNamespace".into(), Value::String(deterministic_spdx_namespace(input, components)));
    doc.insert("creationInfo".into(), Value::Object(creation_info));
    doc.insert("documentDescribes".into(), Value::Array(vec![Value::String(root_spdx_id)]));
    doc.insert("packages".into(), Value::Array(packages));
    doc.insert("relationships".into(), Value::Array(relationships));
    Value::Object(doc)
}

fn spdx_root_package_value(spdx_id: &str, name: &str, version: &str) -> Value {
    let purl = format_mantle_purl(name, version);
    let mut pkg = Map::new();
    pkg.insert("SPDXID".into(), Value::String(spdx_id.into()));
    pkg.insert("name".into(), Value::String(name.into()));
    pkg.insert("versionInfo".into(), Value::String(version.into()));
    pkg.insert("downloadLocation".into(), Value::String("NOASSERTION".into()));
    pkg.insert("filesAnalyzed".into(), Value::Bool(false));
    pkg.insert("primaryPackagePurpose".into(), Value::String("APPLICATION".into()));
    pkg.insert("licenseConcluded".into(), Value::String("NOASSERTION".into()));
    pkg.insert("licenseDeclared".into(), Value::String("NOASSERTION".into()));
    pkg.insert("externalRefs".into(), Value::Array(vec![spdx_purl_external_ref(&purl)]));
    Value::Object(pkg)
}

fn spdx_component_package_value(item: &NormalizedComponent) -> Value {
    let comp = &item.component;
    let license_expr = if comp.licenses.is_empty() {
        String::from("NOASSERTION")
    } else {
        comp.licenses.join(" AND ")
    };

    let mut pkg = Map::new();
    pkg.insert("SPDXID".into(), Value::String(item.spdx_id.clone()));
    pkg.insert("name".into(), Value::String(comp.name.clone()));
    pkg.insert("versionInfo".into(), Value::String(comp.version.clone()));
    pkg.insert("downloadLocation".into(), Value::String("NOASSERTION".into()));
    pkg.insert("filesAnalyzed".into(), Value::Bool(false));
    pkg.insert("primaryPackagePurpose".into(), Value::String(comp.component_type.format_labels().1.into()));
    pkg.insert("licenseConcluded".into(), Value::String(license_expr.clone()));
    pkg.insert("licenseDeclared".into(), Value::String(license_expr));

    let mut checksums = Vec::new();
    if let Some(sha256) = &comp.sha256 {
        checksums.push(json_pair("algorithm", "SHA256", "checksumValue", sha256));
    }
    if let Some(blake3_digest) = &comp.blake3_digest {
        checksums.push(json_pair("algorithm", "BLAKE3", "checksumValue", blake3_digest));
    }
    if !checksums.is_empty() {
        pkg.insert("checksums".into(), Value::Array(checksums));
    }

    pkg.insert("externalRefs".into(), Value::Array(vec![spdx_purl_external_ref(&comp.purl)]));

    let mut notes = Vec::new();
    if let Some(store_path) = &comp.store_path {
        notes.push(format!("mantle:store_path={store_path}"));
    }
    for cve in &comp.remediated_cves {
        notes.push(format!("mantle:remediated_cve={cve}"));
    }
    if !notes.is_empty() {
        pkg.insert("comment".into(), Value::String(notes.join("; ")));
    }

    Value::Object(pkg)
}

fn spdx_purl_external_ref(purl: &str) -> Value {
    let mut ext = Map::new();
    ext.insert("referenceCategory".into(), Value::String("PACKAGE-MANAGER".into()));
    ext.insert("referenceType".into(), Value::String("purl".into()));
    ext.insert("referenceLocator".into(), Value::String(purl.into()));
    Value::Object(ext)
}

fn spdx_relationship_value(from: &str, rel_type: &str, to: &str) -> Value {
    let mut rel = Map::new();
    rel.insert("spdxElementId".into(), Value::String(from.into()));
    rel.insert("relationshipType".into(), Value::String(rel_type.into()));
    rel.insert("relatedSpdxElement".into(), Value::String(to.into()));
    Value::Object(rel)
}

fn top_level_indices(count: usize, depended_on: &BTreeSet<usize>) -> Vec<usize> {
    let roots: Vec<usize> = (0..count).filter(|idx| !depended_on.contains(idx)).collect();
    if roots.is_empty() && count > 0 {
        (0..count).collect()
    } else {
        roots
    }
}

fn deterministic_cyclonedx_serial(input: &SbomDocumentInput, components: &[NormalizedComponent]) -> String {
    let hash = hash_sbom_identity(CYCLONEDX_SERIAL_DOMAIN, input, components);
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hash.as_bytes()[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "urn:uuid:{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

fn deterministic_spdx_namespace(input: &SbomDocumentInput, components: &[NormalizedComponent]) -> String {
    let hash = hash_sbom_identity(SPDX_NAMESPACE_DOMAIN, input, components);
    let hex = hash.to_hex();
    let short = &hex.as_str()[..16];
    format!(
        "https://mantle.onix.dev/spdx/{}-{}-{short}",
        sanitize_spdx_token(input.project_name.trim()),
        sanitize_spdx_token(input.project_version.trim()),
    )
}

fn hash_sbom_identity(domain: &[u8], input: &SbomDocumentInput, components: &[NormalizedComponent]) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    hasher.update(&[DOMAIN_SEPARATOR]);
    hash_tagged_bytes(&mut hasher, b'N', input.project_name.trim().as_bytes());
    hash_tagged_bytes(&mut hasher, b'V', input.project_version.trim().as_bytes());
    hash_tagged_bytes(&mut hasher, b'T', input.generated_at_utc.trim().as_bytes());
    for item in components {
        hash_tagged_bytes(&mut hasher, b'R', item.bom_ref.as_bytes());
        hash_tagged_bytes(&mut hasher, b'P', item.component.purl.as_bytes());
        if let Some(sha256) = &item.component.sha256 {
            hash_tagged_bytes(&mut hasher, b'S', sha256.as_bytes());
        }
        if let Some(blake3_digest) = &item.component.blake3_digest {
            hash_tagged_bytes(&mut hasher, b'B', blake3_digest.as_bytes());
        }
        if let Some(store_path) = &item.component.store_path {
            hash_tagged_bytes(&mut hasher, b'L', store_path.as_bytes());
        }
        for cve in &item.component.remediated_cves {
            hash_tagged_bytes(&mut hasher, b'C', cve.as_bytes());
        }
    }
    hasher.finalize()
}

fn hash_tagged_bytes(hasher: &mut blake3::Hasher, tag: u8, data: &[u8]) {
    let len_u64 = u64::try_from(data.len()).unwrap_or(u64::MAX);
    hasher.update(&[tag]);
    hasher.update(&len_u64.to_le_bytes());
    hasher.update(data);
    hasher.update(&[DOMAIN_SEPARATOR]);
}

fn json_pair(first_key: &str, first_val: &str, second_key: &str, second_val: &str) -> Value {
    let mut map = Map::new();
    map.insert(first_key.into(), Value::String(first_val.into()));
    map.insert(second_key.into(), Value::String(second_val.into()));
    Value::Object(map)
}

fn validate_non_empty_text(value: &str, field: &str) -> Result<(), String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(format!("{field} must not contain control characters"));
    }
    Ok(())
}

fn normalize_hex_digest(value: &str, field: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.len() != HEX_DIGEST_LEN || !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("{field} must be a 64-character hexadecimal digest"));
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn encode_purl_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(*byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn sanitize_spdx_token(raw: &str) -> String {
    let sanitized: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '.' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    if sanitized.is_empty() {
        String::from("unknown")
    } else {
        sanitized
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_SHA256_A: &str = "1b5d307320b3181d6d7954e663bd7c774a838b8220fe0593c86d9fb09f498b4b";
    const SAMPLE_SHA256_B: &str = "320119579fcad9c21884f5c4861d16174d0e06250625266f50fe6898340abefa";
    const SAMPLE_BLAKE3: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[test]
    fn parse_cargo_lock_v4_extracts_purls_checksums_and_resolved_dependencies() {
        let lockfile = r#"
# This file is automatically @generated by Cargo.
version = 4

[[package]]
name = "aead"
version = "0.5.2"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "1b5d307320b3181d6d7954e663bd7c774a838b8220fe0593c86d9fb09f498b4b"
dependencies = [
 "crypto-common 0.1.7",
 "memchr",
]

[[package]]
name = "crypto-common"
version = "0.1.7"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "320119579fcad9c21884f5c4861d16174d0e06250625266f50fe6898340abefa"

[[package]]
name = "crypto-common"
version = "0.2.2"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "memchr"
version = "2.7.4"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = []
"#;

        let components = parse_cargo_lock_components(lockfile).expect("valid Cargo.lock parses");
        assert_eq!(components.len(), 4);

        let aead = components.iter().find(|c| c.name == "aead").expect("aead component present");
        assert_eq!(aead.version, "0.5.2");
        assert_eq!(aead.purl, "pkg:cargo/aead@0.5.2");
        assert_eq!(aead.sha256.as_deref(), Some(SAMPLE_SHA256_A));
        assert_eq!(aead.component_type, SbomComponentKind::Library);
        assert_eq!(aead.depends_on, vec![
            "pkg:cargo/crypto-common@0.1.7".to_string(),
            "pkg:cargo/memchr@2.7.4".to_string(),
        ]);
    }

    #[test]
    fn parse_cargo_lock_rejects_empty_and_malformed_inputs() {
        assert!(parse_cargo_lock_components("   \n").is_err());
        assert!(parse_cargo_lock_components("version = 4\n").is_err());
        assert!(parse_cargo_lock_components("version = 99\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\n").is_err());
        assert!(parse_cargo_lock_components("[[package]]\nname = \"missing-ver\"\n").is_err());
        assert!(
            parse_cargo_lock_components("[[package]]\nname = \"a\"\nversion = \"1.0.0\"\ndependencies = [\n\"b\"\n")
                .is_err()
        );
    }

    #[test]
    fn render_cyclonedx_15_emits_spec_compliant_purls_hashes_properties_deps_and_vex() {
        let input = SbomDocumentInput {
            project_name: "mantle-cli".into(),
            project_version: "0.9.0".into(),
            generated_at_utc: "2026-12-28T06:00:00Z".into(),
            components: vec![
                SbomComponent {
                    name: "openssl".into(),
                    version: "3.4.0".into(),
                    purl: format_mantle_purl("openssl", "3.4.0"),
                    component_type: SbomComponentKind::Library,
                    store_path: Some("/mantle/store/abc123-openssl-3.4.0".into()),
                    sha256: Some(SAMPLE_SHA256_A.into()),
                    blake3_digest: Some(SAMPLE_BLAKE3.into()),
                    licenses: vec!["Apache-2.0".into()],
                    remediated_cves: vec!["CVE-2024-5535".into(), "GHSA-9999-aaaa-bbbb".into()],
                    depends_on: Vec::new(),
                },
                SbomComponent {
                    name: "curl".into(),
                    version: "8.10.1".into(),
                    purl: format_mantle_purl("curl", "8.10.1"),
                    component_type: SbomComponentKind::Application,
                    store_path: Some("/mantle/store/def456-curl-8.10.1".into()),
                    sha256: Some(SAMPLE_SHA256_B.into()),
                    blake3_digest: None,
                    licenses: vec!["MIT OR Apache-2.0".into()],
                    remediated_cves: Vec::new(),
                    depends_on: vec!["pkg:mantle/openssl@3.4.0".into()],
                },
            ],
        };

        let rendered_first = render_sbom_json(&input, SbomFormat::CycloneDx15).expect("CycloneDX 1.5 renders");
        let mut reordered = input.clone();
        reordered.components.reverse();
        let rendered_second =
            render_sbom_json(&reordered, SbomFormat::CycloneDx15).expect("reordered input renders identically");
        assert_eq!(rendered_first, rendered_second);

        let parsed: Value = serde_json::from_str(&rendered_first).expect("valid JSON");
        assert_eq!(parsed["bomFormat"], "CycloneDX");
        assert_eq!(parsed["specVersion"], "1.5");
        assert!(parsed["serialNumber"].as_str().expect("serialNumber").starts_with("urn:uuid:"));
        assert_eq!(parsed["metadata"]["timestamp"], "2026-12-28T06:00:00Z");
        assert_eq!(parsed["metadata"]["component"]["purl"], "pkg:mantle/mantle-cli@0.9.0");

        let comps = parsed["components"].as_array().expect("components array");
        assert_eq!(comps.len(), 2);
        let openssl = comps.iter().find(|c| c["name"] == "openssl").expect("openssl component");
        assert_eq!(openssl["purl"], "pkg:mantle/openssl@3.4.0");
        assert_eq!(openssl["hashes"][0]["alg"], "SHA-256");
        assert_eq!(openssl["hashes"][1]["alg"], "BLAKE3");
        let props = openssl["properties"].as_array().expect("properties");
        assert!(
            props
                .iter()
                .any(|p| p["name"] == "mantle:store_path" && p["value"] == "/mantle/store/abc123-openssl-3.4.0")
        );
        assert!(props.iter().any(|p| p["name"] == "mantle:remediated_cve" && p["value"] == "CVE-2024-5535"));

        let deps = parsed["dependencies"].as_array().expect("dependencies");
        let curl_dep = deps.iter().find(|d| d["ref"] == "pkg:mantle/curl@8.10.1").expect("curl dependency entry");
        assert_eq!(curl_dep["dependsOn"], serde_json::json!(["pkg:mantle/openssl@3.4.0"]));

        let vulns = parsed["vulnerabilities"].as_array().expect("vulnerabilities");
        assert_eq!(vulns.len(), 2);
        let cve = vulns.iter().find(|v| v["id"] == "CVE-2024-5535").expect("CVE VEX entry");
        assert_eq!(cve["source"]["name"], "NVD");
        assert_eq!(cve["analysis"]["state"], "resolved");
        assert_eq!(cve["affects"][0]["ref"], "pkg:mantle/openssl@3.4.0");
    }

    #[test]
    fn render_spdx_23_emits_external_purls_checksums_and_relationships() {
        let lockfile = r#"
version = 3

[[package]]
name = "app-crate"
version = "1.2.0"
dependencies = [
 "dep-crate",
]

[[package]]
name = "dep-crate"
version = "0.4.1"
checksum = "320119579fcad9c21884f5c4861d16174d0e06250625266f50fe6898340abefa"
"#;
        let components = parse_cargo_lock_components(lockfile).expect("Cargo.lock v3 parses");
        let input = SbomDocumentInput {
            project_name: "app-crate".into(),
            project_version: "1.2.0".into(),
            generated_at_utc: "2026-12-28T06:00:00Z".into(),
            components,
        };

        let rendered = render_sbom_json(&input, SbomFormat::Spdx23).expect("SPDX 2.3 renders");
        let parsed: Value = serde_json::from_str(&rendered).expect("valid SPDX JSON");
        assert_eq!(parsed["spdxVersion"], "SPDX-2.3");
        assert_eq!(parsed["dataLicense"], "CC0-1.0");
        assert_eq!(parsed["SPDXID"], "SPDXRef-DOCUMENT");

        let packages = parsed["packages"].as_array().expect("packages array");
        assert_eq!(packages.len(), 2);
        let dep_pkg = packages.iter().find(|p| p["name"] == "dep-crate").expect("dep-crate package");
        assert_eq!(dep_pkg["externalRefs"][0]["referenceCategory"], "PACKAGE-MANAGER");
        assert_eq!(dep_pkg["externalRefs"][0]["referenceType"], "purl");
        assert_eq!(dep_pkg["externalRefs"][0]["referenceLocator"], "pkg:cargo/dep-crate@0.4.1");
        assert_eq!(dep_pkg["checksums"][0]["algorithm"], "SHA256");
        assert_eq!(dep_pkg["checksums"][0]["checksumValue"], SAMPLE_SHA256_B);

        let relationships = parsed["relationships"].as_array().expect("relationships");
        assert!(relationships.iter().any(|r| {
            r["spdxElementId"] == "SPDXRef-DOCUMENT"
                && r["relationshipType"] == "DESCRIBES"
                && r["relatedSpdxElement"] == "SPDXRef-Package-app-crate-1.2.0"
        }));
        assert!(relationships.iter().any(|r| {
            r["spdxElementId"] == "SPDXRef-Package-app-crate-1.2.0"
                && r["relationshipType"] == "DEPENDS_ON"
                && r["relatedSpdxElement"] == "SPDXRef-Package-dep-crate-0.4.1"
        }));
    }

    #[test]
    fn format_purls_percent_encodes_special_characters() {
        assert_eq!(format_cargo_purl("serde_json", "1.0.140+meta"), "pkg:cargo/serde_json@1.0.140%2Bmeta");
        assert_eq!(format_mantle_purl("openssl", "3.4.0"), "pkg:mantle/openssl@3.4.0");
    }

    #[test]
    fn parse_cargo_lock_handles_git_sources_inline_arrays_and_spdx_id_collisions() {
        let lockfile = r#"
version = 4

[[package]]
name = "foo_bar"
version = "0.1.0"
source = "git+https://github.com/OnixResearch/basalt.git?rev=187c1626#187c1626"
dependencies = ["foo-bar 0.1.0 (registry+https://github.com/rust-lang/crates.io-index)"]

[[package]]
name = "foo-bar"
version = "0.1.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "1b5d307320b3181d6d7954e663bd7c774a838b8220fe0593c86d9fb09f498b4b"

[patch.unused]
ignored = "value"
"#;

        let components = parse_cargo_lock_components(lockfile).expect("git + inline array lockfile parses");
        assert_eq!(components.len(), 2);
        let foo_under = components.iter().find(|c| c.name == "foo_bar").expect("foo_bar present");
        assert_eq!(foo_under.depends_on, vec!["pkg:cargo/foo-bar@0.1.0".to_string()]);

        let input = SbomDocumentInput {
            project_name: "workspace".into(),
            project_version: "0.1.0".into(),
            generated_at_utc: "2026-12-28T06:00:00Z".into(),
            components,
        };
        let spdx_json = render_sbom_json(&input, SbomFormat::Spdx23).expect("SPDX renders");
        let parsed: Value = serde_json::from_str(&spdx_json).expect("valid SPDX JSON");
        let spdx_ids: BTreeSet<&str> = parsed["packages"]
            .as_array()
            .expect("packages")
            .iter()
            .filter_map(|p| p["SPDXID"].as_str())
            .collect();
        assert_eq!(spdx_ids.len(), 3, "root + two colliding sanitized names must have unique SPDXIDs");
    }

    #[test]
    fn render_sbom_defaults_mantle_purl_and_rejects_invalid_digests() {
        let valid_input = SbomDocumentInput {
            project_name: "appliance".into(),
            project_version: "2.0.0".into(),
            generated_at_utc: "2026-12-28T06:00:00Z".into(),
            components: vec![SbomComponent {
                name: "busybox".into(),
                version: "1.36.1".into(),
                purl: String::new(),
                component_type: SbomComponentKind::Firmware,
                store_path: Some("/mantle/store/xyz-busybox-1.36.1".into()),
                sha256: None,
                blake3_digest: Some(SAMPLE_BLAKE3.into()),
                licenses: vec!["GPL-2.0-only".into()],
                remediated_cves: vec!["CVE-2023-42363".into()],
                depends_on: Vec::new(),
            }],
        };

        let spdx_json = render_sbom_json(&valid_input, SbomFormat::Spdx23).expect("SPDX renders");
        let spdx: Value = serde_json::from_str(&spdx_json).expect("valid JSON");
        let busybox = spdx["packages"]
            .as_array()
            .expect("packages")
            .iter()
            .find(|p| p["name"] == "busybox")
            .expect("busybox");
        assert_eq!(busybox["primaryPackagePurpose"], "FIRMWARE");
        assert_eq!(busybox["externalRefs"][0]["referenceLocator"], "pkg:mantle/busybox@1.36.1");
        assert_eq!(
            busybox["comment"],
            "mantle:store_path=/mantle/store/xyz-busybox-1.36.1; mantle:remediated_cve=CVE-2023-42363"
        );

        let mut bad_digest = valid_input;
        bad_digest.components[0].sha256 = Some("not-hex".into());
        assert!(render_sbom_json(&bad_digest, SbomFormat::CycloneDx15).is_err());
    }

    #[test]
    fn parse_and_render_multi_version_dependencies_preserve_distinct_edges() {
        let lockfile = r#"
version = 4

[[package]]
name = "proc-macro-host"
version = "0.1.0"
dependencies = [
 "syn 1.0.109",
 "syn 2.0.117 (registry+https://github.com/rust-lang/crates.io-index)",
]

[[package]]
name = "syn"
version = "1.0.109"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "1b5d307320b3181d6d7954e663bd7c774a838b8220fe0593c86d9fb09f498b4b"

[[package]]
name = "syn"
version = "2.0.117"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "320119579fcad9c21884f5c4861d16174d0e06250625266f50fe6898340abefa"
"#;

        let components = parse_cargo_lock_components(lockfile).expect("multi-version lockfile parses");
        assert_eq!(components.len(), 3);
        let host = components.iter().find(|c| c.name == "proc-macro-host").expect("host present");
        assert_eq!(host.depends_on, vec!["pkg:cargo/syn@1.0.109".to_string(), "pkg:cargo/syn@2.0.117".to_string(),]);

        let input = SbomDocumentInput {
            project_name: "proc-macro-host".into(),
            project_version: "0.1.0".into(),
            generated_at_utc: "2026-12-28T06:00:00Z".into(),
            components,
        };

        let cdx_json = render_sbom_json(&input, SbomFormat::CycloneDx15).expect("CycloneDX renders");
        let cdx: Value = serde_json::from_str(&cdx_json).expect("valid CycloneDX JSON");
        let host_cdx_dep = cdx["dependencies"]
            .as_array()
            .expect("dependencies")
            .iter()
            .find(|d| d["ref"] == "pkg:cargo/proc-macro-host@0.1.0")
            .expect("host dependency entry");
        assert_eq!(host_cdx_dep["dependsOn"], serde_json::json!(["pkg:cargo/syn@1.0.109", "pkg:cargo/syn@2.0.117"]));

        let spdx_json = render_sbom_json(&input, SbomFormat::Spdx23).expect("SPDX renders");
        let spdx: Value = serde_json::from_str(&spdx_json).expect("valid SPDX JSON");
        let rels = spdx["relationships"].as_array().expect("relationships");
        assert!(rels.iter().any(|r| {
            r["spdxElementId"] == "SPDXRef-Package-proc-macro-host-0.1.0"
                && r["relationshipType"] == "DEPENDS_ON"
                && r["relatedSpdxElement"] == "SPDXRef-Package-syn-1.0.109"
        }));
        assert!(rels.iter().any(|r| {
            r["spdxElementId"] == "SPDXRef-Package-proc-macro-host-0.1.0"
                && r["relationshipType"] == "DEPENDS_ON"
                && r["relatedSpdxElement"] == "SPDXRef-Package-syn-2.0.117"
        }));
    }

    #[test]
    fn git_and_workspace_crates_without_checksum_omit_empty_hash_arrays() {
        let lockfile = r#"
version = 4

[[package]]
name = "local-workspace-app"
version = "0.2.0"
dependencies = [
 "git-dep",
]

[[package]]
name = "git-dep"
version = "0.3.0"
source = "git+https://github.com/OnixResearch/example.git?branch=main#0123456789abcdef"
"#;

        let components = parse_cargo_lock_components(lockfile).expect("checksumless workspace/git lockfile parses");
        assert_eq!(components.len(), 2);
        assert!(components.iter().all(|c| c.sha256.is_none()));

        let input = SbomDocumentInput {
            project_name: "local-workspace-app".into(),
            project_version: "0.2.0".into(),
            generated_at_utc: "2026-12-28T06:00:00Z".into(),
            components,
        };

        let cdx: Value =
            serde_json::from_str(&render_sbom_json(&input, SbomFormat::CycloneDx15).expect("CycloneDX renders"))
                .expect("valid CycloneDX JSON");
        for comp in cdx["components"].as_array().expect("components") {
            assert!(comp.get("hashes").is_none(), "checksumless component must not emit empty hashes array");
        }

        let spdx: Value = serde_json::from_str(&render_sbom_json(&input, SbomFormat::Spdx23).expect("SPDX renders"))
            .expect("valid SPDX JSON");
        for pkg in spdx["packages"].as_array().expect("packages") {
            assert!(pkg.get("checksums").is_none(), "checksumless package must not emit empty checksums array");
        }
    }

    #[test]
    fn special_characters_and_build_metadata_produce_encoded_purls_and_collision_free_spdx_ids() {
        let lockfile = r#"
version = 4

[[package]]
name = "my_crate.ext"
version = "1.0.0+spec-1.1.0"
dependencies = [
 "my-crate.ext 1.0.0-spec-1.1.0",
]

[[package]]
name = "my-crate.ext"
version = "1.0.0-spec-1.1.0"
"#;

        let components = parse_cargo_lock_components(lockfile).expect("special char lockfile parses");
        let under = components.iter().find(|c| c.name == "my_crate.ext").expect("my_crate.ext present");
        assert_eq!(under.purl, "pkg:cargo/my_crate.ext@1.0.0%2Bspec-1.1.0");
        assert_eq!(under.depends_on, vec!["pkg:cargo/my-crate.ext@1.0.0-spec-1.1.0".to_string()]);

        let input = SbomDocumentInput {
            project_name: "special_host".into(),
            project_version: "1.0.0+build.42".into(),
            generated_at_utc: "2026-12-28T06:00:00Z".into(),
            components,
        };

        let cdx: Value =
            serde_json::from_str(&render_sbom_json(&input, SbomFormat::CycloneDx15).expect("CycloneDX renders"))
                .expect("valid CycloneDX JSON");
        assert_eq!(cdx["metadata"]["component"]["purl"], "pkg:mantle/special_host@1.0.0%2Bbuild.42");

        let spdx: Value = serde_json::from_str(&render_sbom_json(&input, SbomFormat::Spdx23).expect("SPDX renders"))
            .expect("valid SPDX JSON");
        let packages = spdx["packages"].as_array().expect("packages");
        let mut spdx_ids = BTreeSet::new();
        for pkg in packages {
            let id = pkg["SPDXID"].as_str().expect("SPDXID string");
            let suffix = id.strip_prefix("SPDXRef-").expect("SPDXRef- prefix");
            assert!(
                suffix.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '.'),
                "SPDXID '{id}' contains invalid characters"
            );
            assert!(spdx_ids.insert(id), "duplicate SPDXID '{id}'");
        }
        assert_eq!(spdx_ids.len(), 3);
    }

    #[test]
    fn parse_cargo_lock_rejects_malformed_truncated_unclosed_and_oversized_inputs() {
        let cases = [
            // Unclosed string quote on name
            "version = 4\n[[package]]\nname = \"unterminated\nversion = \"1.0.0\"\n",
            // Truncated array-table header
            "version = 4\n[[package]\nname = \"a\"\nversion = \"1.0.0\"\n",
            // Mismatched table header brackets
            "version = 4\n[package]]\nname = \"a\"\nversion = \"1.0.0\"\n",
            // Empty table header
            "version = 4\n[]\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\n",
            // Extra quoted token on scalar field
            "version = 4\n[[package]]\nname = \"a\" \"b\"\nversion = \"1.0.0\"\n",
            // Missing comma between dependency entries
            "version = 4\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\ndependencies = [\"b\" \"c\"]\n",
            // Leading comma in dependencies
            "version = 4\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\ndependencies = [,\"b\"]\n",
            // Double comma in dependencies
            "version = 4\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\ndependencies = [\"b\",,\"c\"]\n",
            // Unclosed dependency quote
            "version = 4\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\ndependencies = [\"b]\n",
            // Escaped control character in package name
            "version = 4\n[[package]]\nname = \"bad\\nname\"\nversion = \"1.0.0\"\n",
            // Empty dependency entry
            "version = 4\n[[package]]\nname = \"a\"\nversion = \"1.0.0\"\ndependencies = [\"\"]\n",
        ];
        for (idx, bad) in cases.iter().enumerate() {
            assert!(parse_cargo_lock_components(bad).is_err(), "malformed case {idx} must return Err");
        }

        let oversized_lock = " ".repeat(MAX_CARGO_LOCK_BYTES + 1);
        let err = parse_cargo_lock_components(&oversized_lock).expect_err("oversized Cargo.lock must error");
        assert!(err.contains("exceeds maximum size"), "unexpected error: {err}");

        let oversized_components = SbomDocumentInput {
            project_name: "oversized".into(),
            project_version: "1.0.0".into(),
            generated_at_utc: "2026-12-28T06:00:00Z".into(),
            components: vec![
                SbomComponent {
                    name: "c".into(),
                    version: "1.0.0".into(),
                    purl: String::new(),
                    component_type: SbomComponentKind::Library,
                    store_path: None,
                    sha256: None,
                    blake3_digest: None,
                    licenses: Vec::new(),
                    remediated_cves: Vec::new(),
                    depends_on: Vec::new(),
                };
                MAX_SBOM_COMPONENTS + 1
            ],
        };
        let comp_err = render_sbom_json(&oversized_components, SbomFormat::CycloneDx15)
            .expect_err("oversized component list must error");
        assert!(comp_err.contains("exceeds maximum component limit"), "unexpected error: {comp_err}");
    }

    #[test]
    fn render_sbom_deterministically_deduplicates_and_coalesces_duplicate_components() {
        let base_a = SbomComponent {
            name: " openssl ".into(),
            version: " 3.4.0 ".into(),
            purl: String::new(),
            component_type: SbomComponentKind::Library,
            store_path: Some("/mantle/store/abc-openssl-3.4.0".into()),
            sha256: Some(SAMPLE_SHA256_A.into()),
            blake3_digest: None,
            licenses: vec!["Apache-2.0".into()],
            remediated_cves: Vec::new(),
            depends_on: Vec::new(),
        };
        let base_b = SbomComponent {
            name: "openssl".into(),
            version: "3.4.0".into(),
            purl: "pkg:mantle/openssl@3.4.0".into(),
            component_type: SbomComponentKind::Library,
            store_path: Some("/mantle/store/abc-openssl-3.4.0".into()),
            sha256: Some(SAMPLE_SHA256_A.into()),
            blake3_digest: None,
            licenses: vec!["Apache-2.0".into()],
            remediated_cves: vec!["CVE-2024-5535".into()],
            depends_on: Vec::new(),
        };
        let distinct_digest = SbomComponent {
            name: "openssl".into(),
            version: "3.4.0".into(),
            purl: "pkg:mantle/openssl@3.4.0".into(),
            component_type: SbomComponentKind::Library,
            store_path: Some("/mantle/store/def-openssl-3.4.0".into()),
            sha256: Some(SAMPLE_SHA256_B.into()),
            blake3_digest: None,
            licenses: vec!["Apache-2.0".into()],
            remediated_cves: Vec::new(),
            depends_on: Vec::new(),
        };

        let input_ab = SbomDocumentInput {
            project_name: "dedup-check".into(),
            project_version: "1.0.0".into(),
            generated_at_utc: "2026-12-28T06:00:00Z".into(),
            components: vec![base_a.clone(), base_b.clone(), base_a.clone()],
        };
        let input_ba = SbomDocumentInput {
            project_name: "dedup-check".into(),
            project_version: "1.0.0".into(),
            generated_at_utc: "2026-12-28T06:00:00Z".into(),
            components: vec![base_b, base_a.clone()],
        };

        let cdx_ab = render_sbom_json(&input_ab, SbomFormat::CycloneDx15).expect("CycloneDX renders");
        let cdx_ba = render_sbom_json(&input_ba, SbomFormat::CycloneDx15).expect("reordered CycloneDX renders");
        assert_eq!(cdx_ab, cdx_ba, "deduplicated output must be order-independent");

        let parsed: Value = serde_json::from_str(&cdx_ab).expect("valid JSON");
        let comps = parsed["components"].as_array().expect("components");
        assert_eq!(comps.len(), 1, "identical-identity duplicate components must collapse to one");
        assert_eq!(comps[0]["bom-ref"], "pkg:mantle/openssl@3.4.0");
        let props = comps[0]["properties"].as_array().expect("properties");
        assert!(props.iter().any(|p| p["name"] == "mantle:remediated_cve" && p["value"] == "CVE-2024-5535"));

        // Distinct artifact identity (different sha256/store_path) with same PURL must remain distinct.
        let distinct_input = SbomDocumentInput {
            project_name: "dedup-check".into(),
            project_version: "1.0.0".into(),
            generated_at_utc: "2026-12-28T06:00:00Z".into(),
            components: vec![base_a, distinct_digest],
        };
        let distinct_cdx: Value = serde_json::from_str(
            &render_sbom_json(&distinct_input, SbomFormat::CycloneDx15).expect("distinct CycloneDX renders"),
        )
        .expect("valid JSON");
        assert_eq!(distinct_cdx["components"].as_array().expect("components").len(), 2);
        let distinct_spdx: Value = serde_json::from_str(
            &render_sbom_json(&distinct_input, SbomFormat::Spdx23).expect("distinct SPDX renders"),
        )
        .expect("valid SPDX JSON");
        let spdx_ids: BTreeSet<&str> = distinct_spdx["packages"]
            .as_array()
            .expect("packages")
            .iter()
            .filter_map(|p| p["SPDXID"].as_str())
            .collect();
        assert_eq!(spdx_ids.len(), 3, "synthetic root + two distinct builds must have unique SPDXIDs");
    }

    #[test]
    fn parse_cargo_lock_rejects_duplicate_keys_in_package_and_header() {
        let duplicate_cases = [
            (
                "duplicate-name",
                "version = 4\n[[package]]\nname = \"alpha\"\nname = \"beta\"\nversion = \"1.0.0\"\n",
            ),
            (
                "duplicate-version",
                "version = 4\n[[package]]\nname = \"alpha\"\nversion = \"1.0.0\"\nversion = \"2.0.0\"\n",
            ),
            (
                "duplicate-checksum",
                concat!(
                    "version = 4\n[[package]]\nname = \"alpha\"\nversion = \"1.0.0\"\n",
                    "checksum = \"1b5d307320b3181d6d7954e663bd7c774a838b8220fe0593c86d9fb09f498b4b\"\n",
                    "checksum = \"320119579fcad9c21884f5c4861d16174d0e06250625266f50fe6898340abefa\"\n"
                ),
            ),
            (
                "duplicate-source",
                concat!(
                    "version = 4\n[[package]]\nname = \"alpha\"\nversion = \"1.0.0\"\n",
                    "source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
                    "source = \"git+https://example.invalid/repo.git\"\n"
                ),
            ),
            (
                "duplicate-dependencies",
                "version = 4\n[[package]]\nname = \"alpha\"\nversion = \"1.0.0\"\ndependencies = []\ndependencies = [\"beta\"]\n",
            ),
            (
                "duplicate-unknown-key",
                "version = 4\n[[package]]\nname = \"alpha\"\nversion = \"1.0.0\"\nextra = \"1\"\nextra = \"2\"\n",
            ),
            (
                "duplicate-header-version",
                "version = 4\nversion = 4\n[[package]]\nname = \"alpha\"\nversion = \"1.0.0\"\n",
            ),
        ];
        for (label, lockfile) in duplicate_cases {
            let err = parse_cargo_lock_components(lockfile)
                .expect_err(&format!("{label}: duplicate key must be rejected fail-closed"));
            assert!(err.contains("duplicate"), "{label}: expected duplicate key error, got: {err}");
        }
    }

    #[test]
    fn render_cyclonedx_15_and_spdx_23_omit_dangling_dependency_references() {
        let input = SbomDocumentInput {
            project_name: "ref-check".into(),
            project_version: "1.0.0".into(),
            generated_at_utc: "2026-12-28T06:00:00Z".into(),
            components: vec![
                SbomComponent {
                    name: "app".into(),
                    version: "1.0.0".into(),
                    purl: format_cargo_purl("app", "1.0.0"),
                    component_type: SbomComponentKind::Application,
                    store_path: None,
                    sha256: None,
                    blake3_digest: None,
                    licenses: Vec::new(),
                    remediated_cves: Vec::new(),
                    depends_on: vec![
                        "pkg:cargo/real-dep@0.5.0".into(),
                        "pkg:cargo/missing-dep@9.9.9".into(),
                        "unknown-dep".into(),
                    ],
                },
                SbomComponent {
                    name: "real-dep".into(),
                    version: "0.5.0".into(),
                    purl: format_cargo_purl("real-dep", "0.5.0"),
                    component_type: SbomComponentKind::Library,
                    store_path: None,
                    sha256: None,
                    blake3_digest: None,
                    licenses: Vec::new(),
                    remediated_cves: Vec::new(),
                    depends_on: Vec::new(),
                },
            ],
        };

        let cdx: Value =
            serde_json::from_str(&render_sbom_json(&input, SbomFormat::CycloneDx15).expect("CycloneDX renders"))
                .expect("valid CycloneDX JSON");
        let emitted_refs: BTreeSet<&str> = cdx["components"]
            .as_array()
            .expect("components")
            .iter()
            .filter_map(|c| c["bom-ref"].as_str())
            .collect();
        let app_dep = cdx["dependencies"]
            .as_array()
            .expect("dependencies")
            .iter()
            .find(|d| d["ref"] == "pkg:cargo/app@1.0.0")
            .expect("app dependency node");
        let app_depends_on = app_dep["dependsOn"].as_array().expect("dependsOn array");
        assert_eq!(app_depends_on, &vec![Value::String("pkg:cargo/real-dep@0.5.0".into())]);
        for dep in app_depends_on {
            assert!(emitted_refs.contains(dep.as_str().expect("dep string")));
        }

        let spdx: Value = serde_json::from_str(&render_sbom_json(&input, SbomFormat::Spdx23).expect("SPDX renders"))
            .expect("valid SPDX JSON");
        let spdx_ids: BTreeSet<&str> =
            spdx["packages"].as_array().expect("packages").iter().filter_map(|p| p["SPDXID"].as_str()).collect();
        for rel in spdx["relationships"].as_array().expect("relationships") {
            let from = rel["spdxElementId"].as_str().expect("spdxElementId");
            let to = rel["relatedSpdxElement"].as_str().expect("relatedSpdxElement");
            assert!(from == SPDX_DOCUMENT_ID || spdx_ids.contains(from), "dangling spdxElementId: {from}");
            assert!(spdx_ids.contains(to), "dangling relatedSpdxElement: {to}");
        }
    }
}
