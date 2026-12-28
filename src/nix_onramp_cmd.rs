//! Imperative shell for full Nix ↔ Mantle interoperability and the graduated Nix-user onramp:
//!
//! 1. **Loop-safe Hybrid Upstream Fallback** ([`try_hybrid_upstream_fallback`],
//!    [`find_upstream_binary_excluding_shims`]): runs Mantle natively on supported `nix` commands
//!    and transparently delegates legacy/NixOS-only commands to upstream `nix` when
//!    `MANTLE_COMPAT_MODE=hybrid`, while mathematically preventing shim recursion.
//! 2. **Expanded Native Zero-Nix Compat Executors**:
//!    - `nix search [<flake_ref>] <query>` ([`run_compat_nix_search`])
//!    - `nix why-depends <pkg> <dep>` ([`run_compat_nix_why_depends`])
//!    - `nix derivation show <*.drv...>` ([`run_compat_nix_derivation_show`])
//! 3. **Mode-Aware Compat Shim Install & Reversible Uninstall**
//!    ([`install_compat_shims_with_mode`], [`uninstall_compat_shims`]).
//! 4. **Guided Graduated Onramp (`mantle onboard`)** ([`run_nix_onramp_command`]) + teammate-safe
//!    dual-stack `.envrc` ([`write_dual_stack_envrc`]) and bidirectional `flake.nix` compat shim
//!    ([`write_flake_mantle_compat_shim`]).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use mantlepkgs_core::CompatMode;
use mantlepkgs_core::CompatRouteDecision;
use mantlepkgs_core::NativeSupportStatus;
use mantlepkgs_core::NixOnrampPlan;
use mantlepkgs_core::RepoNixFacts;
use mantlepkgs_core::UpstreamNixPresence;
use mantlepkgs_core::analyze_nix_onramp;
use mantlepkgs_core::decide_compat_route;
use mantlepkgs_core::nix_command_rosetta_stone;

use crate::compat_shims::COMPAT_SHIM_NAMES;
use crate::compat_shims::MANTLE_COMPAT_SHIM_MARKER;
use crate::compat_shims::scan_local_store_references;
use crate::errors::RunError;
use crate::nix_index_db::default_nix_index_path;
use crate::ux_packages::render_search_results;
use crate::ux_packages::search_packages;

pub(crate) const MANTLE_DUAL_ENVRC_MARKER: &str = "# mantle-dual-envrc-v1";
pub(crate) const MANTLE_FLAKE_SHIM_MARKER: &str = "# mantle-flake-compat-shim-v1";

const MAX_TEXT_SCAN_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SHIM_HEADER_BYTES: usize = 4096;
const MAX_WHY_DEPENDS_VISITED: usize = 8_192;
const MAX_DRV_SHOW_PATHS: usize = 64;

const KNOWN_FLAKE_OUTPUT_KINDS: &[&str] = &[
    "packages",
    "devShells",
    "checks",
    "apps",
    "formatter",
    "overlays",
    "nixosConfigurations",
    "darwinConfigurations",
    "homeConfigurations",
    "nixosModules",
    "darwinModules",
    "homeManagerModules",
];

/// Request for `mantle onboard`.
pub(crate) struct OnboardRequest<'a> {
    pub(crate) dir: &'a Path,
    pub(crate) show_rosetta: bool,
    pub(crate) apply: bool,
    pub(crate) target_stage: Option<u8>,
    pub(crate) force: bool,
    pub(crate) is_json: bool,
}

fn read_bounded_utf8(path: &Path, label: &str) -> Result<String, RunError> {
    assert!(!label.is_empty(), "label must not be empty");
    let meta = fs::metadata(path).map_err(|err| RunError::Build(format!("{label}: stat {}: {err}", path.display())))?;
    if meta.len() > MAX_TEXT_SCAN_BYTES {
        return Err(RunError::Build(format!(
            "{label}: {} exceeds maximum scan size ({MAX_TEXT_SCAN_BYTES} bytes)",
            path.display()
        )));
    }
    let text =
        fs::read_to_string(path).map_err(|err| RunError::Build(format!("{label}: read {}: {err}", path.display())))?;
    assert!(u64::try_from(text.len()).unwrap_or(u64::MAX) <= MAX_TEXT_SCAN_BYTES);
    Ok(text)
}

fn write_file_atomic_text(path: &Path, content: &str, label: &str) -> Result<(), RunError> {
    assert!(!label.is_empty(), "label must not be empty");
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| RunError::Internal(format!("{label}: create {}: {err}", parent.display())))?;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("mantle");
    let tmp = path.with_file_name(format!(".{name}.tmp.{}", std::process::id()));
    fs::write(&tmp, content).map_err(|err| RunError::Internal(format!("{label}: write {}: {err}", tmp.display())))?;
    fs::rename(&tmp, path).map_err(|err| RunError::Internal(format!("{label}: rename {}: {err}", path.display())))?;
    assert!(path.is_file());
    Ok(())
}

fn file_contains_shim_marker(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut buf = vec![0u8; MAX_SHIM_HEADER_BYTES];
    let Ok(bytes_read) = file.read(&mut buf) else {
        return false;
    };
    let header = String::from_utf8_lossy(&buf[..bytes_read]);
    header.contains(MANTLE_COMPAT_SHIM_MARKER)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Locate a real upstream binary on `$PATH` while excluding Mantle compat shims and
/// `current_exe()`.
///
/// Guarantees hybrid passthrough can never infinitely recurse back into Mantle.
pub(crate) fn find_upstream_binary_excluding_shims(program: &str) -> Option<PathBuf> {
    assert!(!program.is_empty(), "program name must not be empty");
    let path_var = env::var_os("PATH")?;
    let self_exe = env::current_exe().ok().and_then(|p| fs::canonicalize(p).ok());
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(program);
        if !is_executable_file(&candidate) {
            continue;
        }
        if file_contains_shim_marker(&candidate) {
            continue;
        }
        let canonical = fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
        if self_exe.as_deref() == Some(canonical.as_path()) {
            continue;
        }
        assert!(!file_contains_shim_marker(&canonical));
        return Some(canonical);
    }
    None
}

/// Read the active compat mode from `MANTLE_COMPAT_MODE` (defaults to [`CompatMode::Hybrid`]).
pub(crate) fn resolve_effective_compat_mode() -> CompatMode {
    match env::var("MANTLE_COMPAT_MODE") {
        Ok(raw) => CompatMode::parse(&raw).unwrap_or(CompatMode::Hybrid),
        Err(_) => CompatMode::Hybrid,
    }
}

/// Handle a `nix` subcommand not implemented natively by Mantle using the pure compat routing
/// policy.
pub(crate) fn try_hybrid_upstream_fallback(
    program: &str,
    args: &[OsString],
    subcommand: &str,
    hint: &str,
) -> Result<i32, RunError> {
    assert!(!program.is_empty(), "program must not be empty");
    let mode = resolve_effective_compat_mode();
    let upstream_bin = find_upstream_binary_excluding_shims(program);
    let presence = if upstream_bin.is_some() {
        UpstreamNixPresence::Available
    } else {
        UpstreamNixPresence::Absent
    };
    let decision = decide_compat_route(mode, NativeSupportStatus::RequiresUpstreamNix, presence);
    match decision {
        CompatRouteDecision::FallbackToUpstreamNix => {
            let bin = upstream_bin
                .ok_or_else(|| RunError::Internal(String::from("compat: upstream binary vanished during fallback")))?;
            if env::var("MANTLE_ONRAMP_HINTS").is_ok_and(|val| val == "1") {
                eprintln!("[mantle hybrid] delegating `{program} {subcommand}` -> {} ({hint})", bin.display());
            }
            let status = Command::new(&bin)
                .args(args)
                .status()
                .map_err(|err| RunError::Build(format!("compat fallback exec {}: {err}", bin.display())))?;
            assert!(mode == CompatMode::Hybrid);
            Ok(status.code().unwrap_or(1))
        }
        CompatRouteDecision::FailClosedWithHint | CompatRouteDecision::RunNativeMantle => {
            let label = if subcommand.is_empty() {
                String::from(program)
            } else {
                format!("{program} {subcommand}")
            };
            Err(RunError::Build(format!("{label}: {hint}")))
        }
    }
}

/// Render a guarded `# mantle-compat-shim-v1` POSIX shim with explicit `MANTLE_COMPAT_MODE`.
pub(crate) fn render_mode_compat_shim(mantle_bin: &Path, shim_name: &str, mode: CompatMode) -> String {
    assert!(!shim_name.is_empty(), "shim_name must not be empty");
    let escaped = mantle_bin.to_string_lossy().replace('"', "\\\"");
    let mode_str = mode.as_str();
    let script = format!(
        "#!/bin/sh\n{MANTLE_COMPAT_SHIM_MARKER}\n# mode: {mode_str}\n# Managed by `mantle compat install`. Remove cleanly with `mantle compat uninstall`.\n: \"${{MANTLE_COMPAT_MODE:={mode_str}}}\"\nexport MANTLE_COMPAT_MODE\nexec \"{escaped}\" compat {shim_name} \"$@\"\n"
    );
    assert!(script.contains(MANTLE_COMPAT_SHIM_MARKER));
    script
}

/// Atomically install guarded compat shims (`devenv`, `nix`, `nix-shell`, `nix-store`,
/// `nix-prefetch-url`) with explicit `Hybrid` or `Strict` mode without clobbering upstream
/// binaries.
pub(crate) fn install_compat_shims_with_mode(
    bin_dir: &Path,
    mantle_bin: &Path,
    mode: CompatMode,
    force: bool,
) -> Result<Vec<PathBuf>, RunError> {
    if bin_dir.as_os_str().is_empty() || mantle_bin.as_os_str().is_empty() {
        return Err(RunError::Build(String::from("compat install: bin_dir and mantle_bin must not be empty")));
    }
    fs::create_dir_all(bin_dir)
        .map_err(|err| RunError::Internal(format!("compat install: create {}: {err}", bin_dir.display())))?;

    for name in COMPAT_SHIM_NAMES {
        let target = bin_dir.join(name);
        if target.exists() && !force && !file_contains_shim_marker(&target) {
            return Err(RunError::Build(format!(
                "compat install: refusing to overwrite non-Mantle binary '{}' (re-run with --force or use ~/.local/bin)",
                target.display()
            )));
        }
    }

    let mut installed = Vec::with_capacity(COMPAT_SHIM_NAMES.len());
    for name in COMPAT_SHIM_NAMES {
        let target = bin_dir.join(name);
        let script = render_mode_compat_shim(mantle_bin, name, mode);
        write_file_atomic_text(&target, &script, "compat-install")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o755))
                .map_err(|err| RunError::Internal(format!("compat install: chmod {}: {err}", target.display())))?;
        }
        installed.push(target);
    }
    assert_eq!(installed.len(), COMPAT_SHIM_NAMES.len());
    Ok(installed)
}

/// Safely uninstall ONLY Mantle-managed `# mantle-compat-shim-v1` shims from `bin_dir`.
pub(crate) fn uninstall_compat_shims(bin_dir: &Path) -> Result<Vec<PathBuf>, RunError> {
    if bin_dir.as_os_str().is_empty() {
        return Err(RunError::Build(String::from("compat uninstall: bin_dir must not be empty")));
    }
    let mut removed = Vec::new();
    for name in COMPAT_SHIM_NAMES {
        let target = bin_dir.join(name);
        if target.is_file() && file_contains_shim_marker(&target) {
            fs::remove_file(&target)
                .map_err(|err| RunError::Internal(format!("compat uninstall: remove {}: {err}", target.display())))?;
            removed.push(target);
        }
    }
    assert!(removed.len() <= COMPAT_SHIM_NAMES.len());
    Ok(removed)
}

/// Native zero-Nix `nix search [<flake_ref>] <query...>` executor backed by Mantle's <10ms search.
pub(crate) fn run_compat_nix_search(args: &[OsString], store_prefix: &str, is_json: bool) -> Result<i32, RunError> {
    assert!(!store_prefix.is_empty(), "store_prefix must not be empty");
    let mut positional: Vec<String> = Vec::new();
    let mut wants_json = is_json;
    for arg in args {
        let s = arg.to_string_lossy();
        if s == "--json" {
            wants_json = true;
        } else if !s.starts_with('-') {
            positional.push(s.into_owned());
        }
    }
    let query = match positional.as_slice() {
        [] => {
            return Err(RunError::Build(String::from(
                "nix search: provide a search query (e.g. `nix search nixpkgs ripgrep`)",
            )));
        }
        [only] => only.clone(),
        [_installable, rest @ ..] => rest.join(" "),
    };
    let system = crate::shell_cmd::current_host_system();
    let index_path = default_nix_index_path(&system).filter(|p| p.is_file());
    let store_dirs = [PathBuf::from(store_prefix)];
    let hits = search_packages(&query, index_path.as_deref(), &store_dirs, 25)?;
    if wants_json {
        let encoded = serde_json::to_string_pretty(&hits)
            .map_err(|err| RunError::Internal(format!("nix search: json: {err}")))?;
        println!("{encoded}");
    } else {
        print!("{}", render_search_results(&hits, &query, false));
    }
    assert!(!query.is_empty());
    Ok(0)
}

/// Native zero-Nix `nix why-depends <package-store-path> <dependency-store-path>` BFS over
/// `/nix/store`.
pub(crate) fn run_compat_nix_why_depends(args: &[OsString]) -> Result<i32, RunError> {
    let rendered = render_compat_nix_why_depends(args)?;
    print!("{rendered}");
    Ok(0)
}

/// Render `nix why-depends` output string (used by both CLI and `mantle fast-daemon`).
pub(crate) fn render_compat_nix_why_depends(args: &[OsString]) -> Result<String, RunError> {
    let paths: Vec<String> =
        args.iter().map(|a| a.to_string_lossy().into_owned()).filter(|s| !s.starts_with('-')).collect();
    if paths.len() < 2 {
        return Err(RunError::Build(String::from(
            "nix why-depends: usage: `nix why-depends </nix/store/pkg> </nix/store/dep>`",
        )));
    }
    let root = fs::canonicalize(&paths[0]).unwrap_or_else(|_| PathBuf::from(&paths[0]));
    let target = fs::canonicalize(&paths[1]).unwrap_or_else(|_| PathBuf::from(&paths[1]));
    let root_str = root.to_string_lossy().into_owned();
    let target_str = target.to_string_lossy().into_owned();
    assert!(!root_str.is_empty());

    let mut daemon = crate::nix_daemon_client::NixDaemonClient::try_connect_default();
    let mut queue: VecDeque<String> = VecDeque::new();
    let mut parent: BTreeMap<String, Option<String>> = BTreeMap::new();
    queue.push_back(root_str.clone());
    parent.insert(root_str.clone(), None);

    let mut found = root_str == target_str;
    while !found && let Some(current) = queue.pop_front() {
        if parent.len() >= MAX_WHY_DEPENDS_VISITED {
            break;
        }
        let refs = if let Some(client) = daemon.as_mut()
            && let Ok(Some(info)) = client.query_path_info(&current)
        {
            info.references
        } else {
            scan_local_store_references(Path::new(&current)).unwrap_or_default()
        };
        for next in refs {
            if parent.contains_key(&next) {
                continue;
            }
            parent.insert(next.clone(), Some(current.clone()));
            if next == target_str {
                found = true;
                break;
            }
            queue.push_back(next);
        }
    }

    if !found {
        return Ok(format!("'{root_str}' does not depend on '{target_str}'\n"));
    }
    let mut chain = Vec::new();
    let mut cursor = Some(target_str);
    while let Some(node) = cursor {
        chain.push(node.clone());
        cursor = parent.get(&node).cloned().flatten();
    }
    chain.reverse();
    let mut out = String::new();
    for (idx, step) in chain.iter().enumerate() {
        let prefix = if idx == 0 { "" } else { "└───" };
        out.push_str(prefix);
        out.push_str(step);
        out.push('\n');
    }
    assert!(!chain.is_empty());
    Ok(out)
}

/// Native zero-Nix `nix derivation show <*.drv...>` pure-Rust streaming ATerm parser.
pub(crate) fn run_compat_nix_derivation_show(args: &[OsString]) -> Result<i32, RunError> {
    let rendered = render_compat_nix_derivation_show(args)?;
    let mut stdout = std::io::stdout().lock();
    std::io::Write::write_all(&mut stdout, rendered.as_bytes())
        .map_err(|err| RunError::Internal(format!("writing derivation show stdout: {err}")))?;
    Ok(0)
}

/// Render `nix derivation show <*.drv...>` JSON using a zero-copy single-pass ATerm streamer
/// (falls back to `nix_compat::derivation::Derivation::from_aterm_bytes` for non-standard inputs).
pub(crate) fn render_compat_nix_derivation_show(args: &[OsString]) -> Result<String, RunError> {
    let drv_paths: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .filter(|s| !s.starts_with('-') && s != "show")
        .collect();
    if drv_paths.is_empty() {
        return Err(RunError::Build(String::from(
            "nix derivation show: provide at least one `/nix/store/...drv` path",
        )));
    }
    if drv_paths.len() > MAX_DRV_SHOW_PATHS {
        return Err(RunError::Build(format!(
            "nix derivation show: too many derivation paths (max {MAX_DRV_SHOW_PATHS})"
        )));
    }

    let mut out: Vec<u8> = Vec::with_capacity(4096);
    out.push(b'{');
    let mut all_streamed = true;
    for (idx, raw_path) in drv_paths.iter().enumerate() {
        let bytes = fs::read(raw_path)
            .map_err(|err| RunError::Build(format!("nix derivation show: read {raw_path}: {err}")))?;
        if idx > 0 {
            out.push(b',');
        }
        write_json_escaped_str(&mut out, raw_path.as_bytes());
        out.push(b':');
        let start_len = out.len();
        out.reserve(bytes.len() + 256);
        if stream_aterm_drv_to_json(&bytes, &mut out).is_err() {
            out.truncate(start_len);
            all_streamed = false;
            break;
        }
    }
    if all_streamed {
        out.extend_from_slice(b"}\n");
        if let Ok(text) = String::from_utf8(out) {
            return Ok(text);
        }
    }

    // Fallback for non-standard ATerm variants.
    let mut out_map = serde_json::Map::new();
    for raw_path in &drv_paths {
        let bytes = fs::read(raw_path)
            .map_err(|err| RunError::Build(format!("nix derivation show: read {raw_path}: {err}")))?;
        let drv = nix_compat::derivation::Derivation::from_aterm_bytes(&bytes)
            .map_err(|err| RunError::Build(format!("nix derivation show: invalid ATerm {raw_path}: {err:?}")))?;
        let mut outputs_json = serde_json::Map::new();
        for (name, output) in &drv.outputs {
            let mut obj = serde_json::Map::new();
            if let Some(path) = &output.path {
                obj.insert(String::from("path"), serde_json::Value::String(path.to_absolute_path()));
            }
            outputs_json.insert(name.clone(), serde_json::Value::Object(obj));
        }
        let mut input_drvs = serde_json::Map::new();
        for (path, outs) in &drv.input_derivations {
            let list: Vec<serde_json::Value> = outs.iter().cloned().map(serde_json::Value::String).collect();
            input_drvs.insert(path.to_absolute_path(), serde_json::Value::Array(list));
        }
        let input_srcs: Vec<serde_json::Value> =
            drv.input_sources.iter().map(|p| serde_json::Value::String(p.to_absolute_path())).collect();
        let mut env_json = serde_json::Map::new();
        for (k, v) in &drv.environment {
            env_json.insert(k.clone(), serde_json::Value::String(String::from_utf8_lossy(v).into_owned()));
        }
        let entry = serde_json::json!({
            "outputs": outputs_json,
            "inputSrcs": input_srcs,
            "inputDrvs": input_drvs,
            "system": drv.system,
            "builder": drv.builder,
            "args": drv.arguments,
            "env": env_json,
        });
        out_map.insert(raw_path.clone(), entry);
    }
    let rendered = serde_json::to_string(&serde_json::Value::Object(out_map))
        .map_err(|err| RunError::Internal(format!("nix derivation show: json: {err}")))?;
    Ok(format!("{rendered}\n"))
}

struct AtermCursor<'a> {
    src: &'a [u8],
    pos: usize,
}

impl<'a> AtermCursor<'a> {
    fn new(src: &'a [u8]) -> Self {
        Self { src, pos: 0 }
    }

    #[inline]
    fn expect_bytes(&mut self, lit: &[u8]) -> Result<(), ()> {
        if self.src.len().saturating_sub(self.pos) >= lit.len() && &self.src[self.pos..self.pos + lit.len()] == lit {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(())
        }
    }

    #[inline]
    fn expect_byte(&mut self, b: u8) -> Result<(), ()> {
        if self.src.get(self.pos) == Some(&b) {
            self.pos += 1;
            Ok(())
        } else {
            Err(())
        }
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    /// Advance `p` past contiguous printable ASCII bytes excluding `"` and `\` using 8-byte SWAR.
    #[inline]
    fn scan_clean_ascii_swar(src: &[u8], mut p: usize) -> usize {
        const LO_MASK: u64 = 0x0101_0101_0101_0101;
        const HI_MASK: u64 = 0x8080_8080_8080_8080;
        const QUOTE_MASK: u64 = 0x2222_2222_2222_2222;
        const BSLASH_MASK: u64 = 0x5C5C_5C5C_5C5C_5C5C;
        const CTRL_BIAS: u64 = 0x2020_2020_2020_2020;

        let len = src.len();
        while p + 8 <= len {
            let chunk = u64::from_ne_bytes([
                src[p],
                src[p + 1],
                src[p + 2],
                src[p + 3],
                src[p + 4],
                src[p + 5],
                src[p + 6],
                src[p + 7],
            ]);
            // Any byte >= 0x80 sets its high bit.
            let has_high = chunk & HI_MASK;
            // For bytes < 0x80, (chunk - 0x20) sets high bit iff byte < 0x20.
            let has_ctrl = chunk.wrapping_sub(CTRL_BIAS) & HI_MASK;
            let qx = chunk ^ QUOTE_MASK;
            let has_quote = qx.wrapping_sub(LO_MASK) & !qx & HI_MASK;
            let bx = chunk ^ BSLASH_MASK;
            let has_bslash = bx.wrapping_sub(LO_MASK) & !bx & HI_MASK;
            if (has_high | has_ctrl | has_quote | has_bslash) != 0 {
                break;
            }
            p += 8;
        }
        p
    }

    /// Stream an ATerm quoted string directly into `out` as a valid JSON string literal,
    /// returning `true` if the decoded string was non-empty.
    fn stream_string_to_json(&mut self, out: &mut Vec<u8>) -> Result<bool, ()> {
        self.expect_byte(b'"')?;
        out.push(b'"');
        let content_start = out.len();
        let src = self.src;
        let len = src.len();
        let mut p = self.pos;
        let mut span_start = p;
        while p < len {
            p = Self::scan_clean_ascii_swar(src, p);
            if p >= len {
                break;
            }
            let b = src[p];
            if b == b'"' {
                if p > span_start {
                    out.extend_from_slice(&src[span_start..p]);
                }
                out.push(b'"');
                self.pos = p + 1;
                return Ok(out.len() > content_start + 1);
            }
            if b == b'\\' {
                if p > span_start {
                    out.extend_from_slice(&src[span_start..p]);
                }
                p += 1;
                if p >= len {
                    return Err(());
                }
                match src[p] {
                    b'"' => out.extend_from_slice(b"\\\""),
                    b'\\' => out.extend_from_slice(b"\\\\"),
                    b'n' => out.extend_from_slice(b"\\n"),
                    b'r' => out.extend_from_slice(b"\\r"),
                    b't' => out.extend_from_slice(b"\\t"),
                    other => write_json_escaped_byte(out, other),
                }
                p += 1;
                span_start = p;
                continue;
            }
            if !(0x20..0x80).contains(&b) {
                if p > span_start {
                    out.extend_from_slice(&src[span_start..p]);
                }
                if b < 0x20 {
                    write_json_escaped_byte(out, b);
                    p += 1;
                } else {
                    // Copy valid UTF-8 sequence or fall back to replacement char.
                    let rem = &src[p..];
                    match std::str::from_utf8(rem) {
                        Ok(valid) => {
                            let ch = valid.chars().next().ok_or(())?;
                            let clen = ch.len_utf8();
                            out.extend_from_slice(&src[p..p + clen]);
                            p += clen;
                        }
                        Err(e) => {
                            if e.valid_up_to() > 0 {
                                let valid_n = e.valid_up_to();
                                out.extend_from_slice(&src[p..p + valid_n]);
                                p += valid_n;
                            } else {
                                out.extend_from_slice("\u{FFFD}".as_bytes());
                                p += e.error_len().unwrap_or(1);
                            }
                        }
                    }
                }
                span_start = p;
                continue;
            }
            p += 1;
        }
        Err(())
    }

    fn read_raw_string_into(&mut self, buf: &mut Vec<u8>) -> Result<(), ()> {
        buf.clear();
        self.expect_byte(b'"')?;
        let src = self.src;
        let len = src.len();
        let mut p = self.pos;
        let mut span_start = p;
        while p < len {
            let b = src[p];
            if b == b'"' {
                if p > span_start {
                    buf.extend_from_slice(&src[span_start..p]);
                }
                self.pos = p + 1;
                return Ok(());
            }
            if b == b'\\' {
                if p > span_start {
                    buf.extend_from_slice(&src[span_start..p]);
                }
                p += 1;
                if p >= len {
                    return Err(());
                }
                match src[p] {
                    b'n' => buf.push(b'\n'),
                    b'r' => buf.push(b'\r'),
                    b't' => buf.push(b'\t'),
                    other => buf.push(other),
                }
                p += 1;
                span_start = p;
                continue;
            }
            p += 1;
        }
        Err(())
    }
}

#[inline]
fn write_json_escaped_byte(out: &mut Vec<u8>, b: u8) {
    match b {
        b'"' => out.extend_from_slice(b"\\\""),
        b'\\' => out.extend_from_slice(b"\\\\"),
        b'\n' => out.extend_from_slice(b"\\n"),
        b'\r' => out.extend_from_slice(b"\\r"),
        b'\t' => out.extend_from_slice(b"\\t"),
        0x00..=0x1f => {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            out.extend_from_slice(&[b'\\', b'u', b'0', b'0', HEX[(b >> 4) as usize], HEX[(b & 0xf) as usize]]);
        }
        _ => out.push(b),
    }
}

fn write_json_escaped_str(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'"');
    for &b in bytes {
        write_json_escaped_byte(out, b);
    }
    out.push(b'"');
}

/// Zero-copy single-pass streamer for Nix ATerm `Derive(...)` -> JSON object.
fn stream_aterm_drv_to_json(src: &[u8], out: &mut Vec<u8>) -> Result<(), ()> {
    let mut cur = AtermCursor::new(src);
    cur.expect_bytes(b"Derive(")?;
    out.push(b'{');

    // 1. outputs: [("out","path","hashAlgo","hash"),...]
    out.extend_from_slice(b"\"outputs\":{");
    cur.expect_byte(b'[')?;
    let mut scratch_path = Vec::new();
    let mut scratch_algo = Vec::new();
    let mut scratch_hash = Vec::new();
    let mut first = true;
    while cur.peek() != Some(b']') {
        if !first {
            cur.expect_byte(b',')?;
            out.push(b',');
        }
        first = false;
        cur.expect_byte(b'(')?;
        cur.stream_string_to_json(out)?;
        cur.expect_byte(b',')?;
        cur.read_raw_string_into(&mut scratch_path)?;
        cur.expect_byte(b',')?;
        cur.read_raw_string_into(&mut scratch_algo)?;
        cur.expect_byte(b',')?;
        cur.read_raw_string_into(&mut scratch_hash)?;
        cur.expect_byte(b')')?;
        out.extend_from_slice(b":{");
        let mut field_written = false;
        if !scratch_path.is_empty() {
            out.extend_from_slice(b"\"path\":");
            write_json_escaped_str(out, &scratch_path);
            field_written = true;
        }
        if !scratch_algo.is_empty() {
            if field_written {
                out.push(b',');
            }
            out.extend_from_slice(b"\"hashAlgo\":");
            write_json_escaped_str(out, &scratch_algo);
            field_written = true;
        }
        if !scratch_hash.is_empty() {
            if field_written {
                out.push(b',');
            }
            out.extend_from_slice(b"\"hash\":");
            write_json_escaped_str(out, &scratch_hash);
        }
        out.push(b'}');
    }
    cur.expect_byte(b']')?;
    out.push(b'}');
    cur.expect_byte(b',')?;

    // 2. inputDrvs: [("drvPath",["out",...]),...]
    out.extend_from_slice(b",\"inputDrvs\":{");
    cur.expect_byte(b'[')?;
    first = true;
    while cur.peek() != Some(b']') {
        if !first {
            cur.expect_byte(b',')?;
            out.push(b',');
        }
        first = false;
        cur.expect_byte(b'(')?;
        cur.stream_string_to_json(out)?;
        cur.expect_byte(b',')?;
        cur.expect_byte(b'[')?;
        out.extend_from_slice(b":[");
        let mut first_out = true;
        while cur.peek() != Some(b']') {
            if !first_out {
                cur.expect_byte(b',')?;
                out.push(b',');
            }
            first_out = false;
            cur.stream_string_to_json(out)?;
        }
        cur.expect_byte(b']')?;
        cur.expect_byte(b')')?;
        out.push(b']');
    }
    cur.expect_byte(b']')?;
    out.push(b'}');
    cur.expect_byte(b',')?;

    // 3. inputSrcs: ["src",...]
    out.extend_from_slice(b",\"inputSrcs\":[");
    cur.expect_byte(b'[')?;
    first = true;
    while cur.peek() != Some(b']') {
        if !first {
            cur.expect_byte(b',')?;
            out.push(b',');
        }
        first = false;
        cur.stream_string_to_json(out)?;
    }
    cur.expect_byte(b']')?;
    out.push(b']');
    cur.expect_byte(b',')?;

    // 4. system
    out.extend_from_slice(b",\"system\":");
    cur.stream_string_to_json(out)?;
    cur.expect_byte(b',')?;

    // 5. builder
    out.extend_from_slice(b",\"builder\":");
    cur.stream_string_to_json(out)?;
    cur.expect_byte(b',')?;

    // 6. args: ["arg",...]
    out.extend_from_slice(b",\"args\":[");
    cur.expect_byte(b'[')?;
    first = true;
    while cur.peek() != Some(b']') {
        if !first {
            cur.expect_byte(b',')?;
            out.push(b',');
        }
        first = false;
        cur.stream_string_to_json(out)?;
    }
    cur.expect_byte(b']')?;
    out.push(b']');
    cur.expect_byte(b',')?;

    // 7. env: [("key","val"),...]
    out.extend_from_slice(b",\"env\":{");
    cur.expect_byte(b'[')?;
    first = true;
    while cur.peek() != Some(b']') {
        if !first {
            cur.expect_byte(b',')?;
            out.push(b',');
        }
        first = false;
        cur.expect_byte(b'(')?;
        cur.stream_string_to_json(out)?;
        cur.expect_byte(b',')?;
        out.push(b':');
        cur.stream_string_to_json(out)?;
        cur.expect_byte(b')')?;
    }
    cur.expect_byte(b']')?;
    cur.expect_byte(b')')?;
    out.extend_from_slice(b"}}");
    Ok(())
}

/// Write a teammate-safe dual-stack `.envrc` that uses Mantle (<20ms) when installed and falls
/// back transparently to `use flake` for Nix-only teammates.
pub(crate) fn write_dual_stack_envrc(repo_dir: &Path, force: bool) -> Result<PathBuf, RunError> {
    assert!(!repo_dir.as_os_str().is_empty(), "repo_dir must not be empty");
    let envrc_path = repo_dir.join(".envrc");
    if envrc_path.is_file() && !force {
        let existing = read_bounded_utf8(&envrc_path, "dual-envrc")?;
        if !existing.contains(MANTLE_DUAL_ENVRC_MARKER) {
            return Err(RunError::Build(format!(
                "dual-envrc: refusing to overwrite existing '{}' (pass --force to replace)",
                envrc_path.display()
            )));
        }
    }
    let content = format!(
        "{MANTLE_DUAL_ENVRC_MARKER}\n# Teammate-safe Nix <-> Mantle devShell activation.\n# Uses Mantle (<20ms cached activation) when available; falls back to `use flake` on Nix-only hosts.\nif command -v mantle >/dev/null 2>&1; then\n  eval \"$(mantle direnv export --format bash)\"\nelse\n  use flake\nfi\n"
    );
    write_file_atomic_text(&envrc_path, &content, "dual-envrc")?;
    assert!(envrc_path.is_file());
    Ok(envrc_path)
}

/// Emit a bidirectional `flake.mantle-compat.nix` shim so Nix-only teammates or CI can inspect
/// and shell into a Mantle-migrated repository without breaking existing Nix workflows.
pub(crate) fn write_flake_mantle_compat_shim(
    repo_dir: &Path,
    mantle_ncl_rel: &str,
    force: bool,
) -> Result<PathBuf, RunError> {
    assert!(!mantle_ncl_rel.is_empty(), "mantle_ncl_rel must not be empty");
    let shim_path = repo_dir.join("flake.mantle-compat.nix");
    if shim_path.is_file() && !force {
        let existing = read_bounded_utf8(&shim_path, "flake-shim")?;
        if !existing.contains(MANTLE_FLAKE_SHIM_MARKER) {
            return Err(RunError::Build(format!(
                "flake-shim: refusing to overwrite existing '{}' (pass --force)",
                shim_path.display()
            )));
        }
    }
    let content = format!(
        "{MANTLE_FLAKE_SHIM_MARKER}\n# Bidirectional Nix <-> Mantle coexistence helper for `{mantle_ncl_rel}`.\n# Import this from flake.nix or run `mantle develop` / `mantle build` directly.\n{{ pkgs }}:\n{{\n  mantleManifest = ./{mantle_ncl_rel};\n  mantleDevShellHook = ''\n    if command -v mantle >/dev/null 2>&1; then\n      echo \"[mantle] Tip: run \\`mantle develop\\` or \\`mantle onboard\\` for <20ms shells and shared Rust/Iroh CAS.\"\n    fi\n  '';\n  mantleShell = pkgs.mkShell {{\n    name = \"mantle-compat-shell\";\n    shellHook = ''\n      export MANTLE_MANIFEST=\"${{toString ./{mantle_ncl_rel}}}\"\n    '';\n  }};\n}}\n"
    );
    write_file_atomic_text(&shim_path, &content, "flake-shim")?;
    assert!(shim_path.is_file());
    Ok(shim_path)
}

fn inspect_flake_lock_inputs(repo_dir: &Path) -> Vec<String> {
    let lock_path = repo_dir.join("flake.lock");
    let Ok(text) = read_bounded_utf8(&lock_path, "onboard-flake-lock") else {
        return Vec::new();
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let mut names = BTreeSet::new();
    if let Some(root_inputs) = json
        .get("nodes")
        .and_then(|n| n.get("root"))
        .and_then(|r| r.get("inputs"))
        .and_then(|i| i.as_object())
    {
        for key in root_inputs.keys() {
            names.insert(key.clone());
        }
    }
    names.into_iter().take(mantlepkgs_core::MAX_FLAKE_INPUTS).collect()
}

fn strip_nix_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;
    let mut span_start = 0;
    while i < len {
        match bytes[i] {
            b'#' => {
                out.push_str(&src[span_start..i]);
                out.push(' ');
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                span_start = i;
            }
            b'/' if i + 1 < len && bytes[i + 1] == b'*' => {
                out.push_str(&src[span_start..i]);
                out.push(' ');
                i += 2;
                while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                if i + 1 < len {
                    i += 2;
                } else {
                    i = len;
                }
                span_start = i;
            }
            b'"' => {
                i += 1;
                while i < len {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(len);
                        continue;
                    }
                    if bytes[i] == b'"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'\'' if i + 1 < len && bytes[i + 1] == b'\'' => {
                i += 2;
                while i < len {
                    if bytes[i] == b'\'' && i + 1 < len && bytes[i + 1] == b'\'' {
                        if i + 2 < len && matches!(bytes[i + 2], b'\'' | b'$' | b'\\') {
                            i += 3;
                            continue;
                        }
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            _ => {
                i += 1;
            }
        }
    }
    if span_start < len {
        out.push_str(&src[span_start..len]);
    }
    out
}

fn is_nix_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn contains_nix_output_attr(code: &str, attr: &str) -> bool {
    if attr.is_empty() {
        return false;
    }
    let bytes = code.as_bytes();
    for (start, _) in code.match_indices(attr) {
        let end = start + attr.len();
        let before_ok = start == 0 || !is_nix_ident_byte(bytes[start - 1]);
        let after_ok = end == bytes.len() || !is_nix_ident_byte(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

fn inspect_flake_nix_output_kinds(repo_dir: &Path) -> Vec<String> {
    let flake_path = repo_dir.join("flake.nix");
    let Ok(text) = read_bounded_utf8(&flake_path, "onboard-flake-nix") else {
        return Vec::new();
    };
    let stripped = strip_nix_comments(&text);
    let mut kinds = Vec::new();
    for kind in KNOWN_FLAKE_OUTPUT_KINDS {
        if contains_nix_output_attr(&stripped, kind) {
            kinds.push(String::from(*kind));
        }
    }
    kinds
}

fn detect_installed_shim_mode() -> (bool, Option<CompatMode>) {
    let Ok(home) = env::var("HOME") else {
        return (false, None);
    };
    let nix_shim = PathBuf::from(home).join(".local").join("bin").join("nix");
    if !nix_shim.is_file() || !file_contains_shim_marker(&nix_shim) {
        return (false, None);
    }
    let header = read_bounded_utf8(&nix_shim, "onboard-shim").unwrap_or_default();
    if header.contains("mode: strict") {
        (true, Some(CompatMode::Strict))
    } else {
        (true, Some(CompatMode::Hybrid))
    }
}

fn collect_repo_nix_facts(repo_dir: &Path) -> RepoNixFacts {
    assert!(!repo_dir.as_os_str().is_empty(), "repo_dir must not be empty");
    let canonical = fs::canonicalize(repo_dir).unwrap_or_else(|_| repo_dir.to_path_buf());
    let repo_name = canonical
        .file_name()
        .and_then(|n| n.to_str())
        .map_or_else(|| String::from("workspace"), String::from);
    let envrc_text = read_bounded_utf8(&canonical.join(".envrc"), "onboard-envrc").unwrap_or_default();
    let (compat_shims_installed, compat_mode) = detect_installed_shim_mode();
    let has_rust_cache_daemon = Path::new("/run/mantle-rust-cache/daemon.sock").exists();
    let has_eval_daemon = std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], 7782)),
        std::time::Duration::from_millis(60),
    )
    .is_ok();

    let facts = RepoNixFacts {
        repo_name,
        has_flake_nix: canonical.join("flake.nix").is_file(),
        has_flake_lock: canonical.join("flake.lock").is_file(),
        has_devenv_nix: canonical.join("devenv.nix").is_file(),
        has_shell_nix: canonical.join("shell.nix").is_file(),
        has_default_nix: canonical.join("default.nix").is_file(),
        has_envrc: canonical.join(".envrc").is_file(),
        has_dual_mantle_envrc: envrc_text.contains(MANTLE_DUAL_ENVRC_MARKER) || envrc_text.contains("mantle direnv"),
        has_cargo_toml: canonical.join("Cargo.toml").is_file(),
        has_mantle_ncl: canonical.join("mantle.ncl").is_file() || canonical.join("crunch.ncl").is_file(),
        has_devshell_lock: canonical.join(".mantle").join("devshell-lock").is_dir(),
        has_upstream_nix: find_upstream_binary_excluding_shims("nix").is_some(),
        compat_shims_installed,
        compat_mode,
        has_rust_cache_daemon,
        has_eval_daemon,
        flake_input_names: inspect_flake_lock_inputs(&canonical),
        flake_output_kinds: inspect_flake_nix_output_kinds(&canonical),
    };
    assert!(!facts.repo_name.is_empty());
    facts
}

fn print_rosetta_stone(is_json: bool) -> Result<(), RunError> {
    let entries = nix_command_rosetta_stone();
    if is_json {
        let encoded = serde_json::to_string_pretty(entries)
            .map_err(|err| RunError::Internal(format!("onboard rosetta json: {err}")))?;
        println!("{encoded}");
        return Ok(());
    }
    println!("Nix -> Mantle Command Rosetta Stone:");
    println!("  {:<12} {:<36} {:<44} MODE", "CATEGORY", "NIX", "MANTLE");
    println!("  {}", "-".repeat(108));
    for entry in entries {
        println!(
            "  {:<12} {:<36} {:<44} {}",
            entry.category, entry.nix_command, entry.mantle_command, entry.compat_mode
        );
    }
    assert!(!entries.is_empty());
    Ok(())
}

fn print_onramp_plan_human(plan: &NixOnrampPlan) {
    println!("Mantle Nix Onramp Report for '{}' (plan {}):", plan.repo_name, &plan.plan_digest_blake3[..12]);
    println!("  Current stage:       {}", plan.current_stage.label());
    println!("  Recommended next:    {}", plan.recommended_next_stage.label());
    println!("  Compat shim mode:    {}", plan.recommended_compat_mode.as_str());
    println!("  Native readiness:    {}%", plan.readiness_score_pct);
    if !plan.capabilities_ready.is_empty() {
        println!("  Ready natively today:");
        for cap in &plan.capabilities_ready {
            println!("    + {cap}");
        }
    }
    if !plan.hybrid_passthrough_items.is_empty() {
        println!("  Hybrid passthrough (stays seamlessly on upstream nix):");
        for item in &plan.hybrid_passthrough_items {
            println!("    ~ {item}");
        }
    }
    println!("  Next steps:");
    for (idx, step) in plan.migration_steps.iter().enumerate() {
        println!("    {}. [Stage {}] {}", idx + 1, step.stage.number(), step.title);
        println!("       $ {}", step.command);
    }
}

/// Execute `mantle onboard`.
pub(crate) fn run_nix_onramp_command(request: OnboardRequest<'_>) -> Result<NixOnrampPlan, RunError> {
    if request.show_rosetta {
        print_rosetta_stone(request.is_json)?;
    }
    let facts = collect_repo_nix_facts(request.dir);
    let plan = analyze_nix_onramp(&facts)
        .map_err(|err| RunError::Build(format!("onboard: analyze failed: {:?}", err.diagnostics)))?;

    if request.apply {
        let mode = match request.target_stage {
            Some(3) => CompatMode::Strict,
            _ => plan.recommended_compat_mode,
        };
        let home = env::var("HOME").map_err(|_| RunError::Build(String::from("onboard --apply: HOME not set")))?;
        let bin_dir = PathBuf::from(home).join(".local").join("bin");
        let mantle_bin =
            env::current_exe().map_err(|err| RunError::Internal(format!("onboard --apply: current_exe: {err}")))?;
        let _ = install_compat_shims_with_mode(&bin_dir, &mantle_bin, mode, request.force)?;
        if facts.has_flake_nix {
            let _ = write_dual_stack_envrc(request.dir, request.force)?;
        }
    }

    if !request.show_rosetta {
        if request.is_json {
            let encoded = serde_json::to_string_pretty(&plan)
                .map_err(|err| RunError::Internal(format!("onboard json: {err}")))?;
            println!("{encoded}");
        } else {
            print_onramp_plan_human(&plan);
        }
    }
    assert!(plan.readiness_score_pct <= 100);
    assert_eq!(plan.plan_digest_blake3.len(), 64);
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_and_uninstall_shims_respects_marker_and_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fake_mantle = dir.path().join("mantle-bin");
        fs::write(&fake_mantle, "#!/bin/sh\n").expect("write fake mantle");

        let installed =
            install_compat_shims_with_mode(dir.path(), &fake_mantle, CompatMode::Hybrid, false).expect("install");
        assert_eq!(installed.len(), COMPAT_SHIM_NAMES.len());
        let nix_shim = fs::read_to_string(dir.path().join("nix")).expect("read shim");
        assert!(nix_shim.contains(MANTLE_COMPAT_SHIM_MARKER));
        assert!(nix_shim.contains("MANTLE_COMPAT_MODE:=hybrid"));

        let removed = uninstall_compat_shims(dir.path()).expect("uninstall");
        assert_eq!(removed.len(), COMPAT_SHIM_NAMES.len());
        assert!(!dir.path().join("nix").exists());
    }

    #[test]
    fn dual_envrc_and_flake_shim_are_idempotent_and_refuse_clobber() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join(".envrc"), "use flake\n").expect("seed envrc");
        assert!(write_dual_stack_envrc(dir.path(), false).is_err());

        let envrc = write_dual_stack_envrc(dir.path(), true).expect("force write");
        let text = fs::read_to_string(&envrc).expect("read envrc");
        assert!(text.contains(MANTLE_DUAL_ENVRC_MARKER));
        assert!(text.contains("use flake"));
        // Re-running without --force succeeds because it has our marker!
        assert!(write_dual_stack_envrc(dir.path(), false).is_ok());

        let shim = write_flake_mantle_compat_shim(dir.path(), "mantle.ncl", false).expect("write shim");
        let shim_text = fs::read_to_string(&shim).expect("read shim");
        assert!(shim_text.contains(MANTLE_FLAKE_SHIM_MARKER));
        assert!(shim_text.contains("./mantle.ncl"));
    }

    #[test]
    fn streaming_aterm_drv_to_json_matches_derivation_parser() {
        let sample = br#"Derive([("out","/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo-1.0","","")],[("/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-dep.drv",["out","dev"])],["/nix/store/cccccccccccccccccccccccccccccccc-src"],"x86_64-linux","/bin/sh",["-c","echo \"hi\"\nline2"],[("builder","/bin/sh"),("name","demo-1.0"),("out","/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo-1.0"),("quoted","a\"b\\c\nd\te")])"#;
        let mut streamed = Vec::new();
        stream_aterm_drv_to_json(sample, &mut streamed).expect("stream aterm");
        let parsed_stream: serde_json::Value = serde_json::from_slice(&streamed).expect("valid json");
        let drv = nix_compat::derivation::Derivation::from_aterm_bytes(sample).expect("upstream parse");
        assert_eq!(parsed_stream["system"], drv.system);
        assert_eq!(parsed_stream["builder"], drv.builder);
        assert_eq!(parsed_stream["args"][1], "echo \"hi\"\nline2");
        assert_eq!(parsed_stream["env"]["quoted"], "a\"b\\c\nd\te");
        assert_eq!(parsed_stream["outputs"]["out"]["path"], "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo-1.0");
        assert_eq!(
            parsed_stream["inputDrvs"]["/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-dep.drv"],
            serde_json::json!(["out", "dev"])
        );
    }

    #[test]
    fn flake_output_detection_ignores_line_and_block_comments() {
        let dir = tempfile::tempdir().expect("tempdir");
        let flake = r#"
{
  description = "demo # not a comment /* also not */";
  # nixosConfigurations.commentedHost = {};
  /*
    nixosConfigurations.blockCommented = {};
    darwinConfigurations.blockCommented = {};
  */
  outputs = { self, nixpkgs }: {
    # apps.default = {};
    devShells.x86_64-linux.default = nixpkgs.legacyPackages.x86_64-linux.mkShell {};
    packages.x86_64-linux.default = nixpkgs.legacyPackages.x86_64-linux.hello; # homeConfigurations
    /* checks.x86_64-linux.lint = null; */
    my_overlays = {};
  };
}
"#;
        fs::write(dir.path().join("flake.nix"), flake).expect("write flake.nix");
        let kinds = inspect_flake_nix_output_kinds(dir.path());
        assert!(kinds.contains(&String::from("devShells")), "got {kinds:?}");
        assert!(kinds.contains(&String::from("packages")), "got {kinds:?}");
        assert!(
            !kinds.contains(&String::from("nixosConfigurations")),
            "commented nixosConfigurations leaked: {kinds:?}"
        );
        assert!(
            !kinds.contains(&String::from("darwinConfigurations")),
            "block-commented darwinConfigurations leaked: {kinds:?}"
        );
        assert!(
            !kinds.contains(&String::from("homeConfigurations")),
            "inline-commented homeConfigurations leaked: {kinds:?}"
        );
        assert!(!kinds.contains(&String::from("apps")), "commented apps leaked: {kinds:?}");
        assert!(!kinds.contains(&String::from("checks")), "block-commented checks leaked: {kinds:?}");
        assert!(!kinds.contains(&String::from("overlays")), "partial identifier my_overlays leaked: {kinds:?}");
    }
}
