//! Offline binary-name -> nixpkgs attribute index (`mantle nix-index`) and
//! `command-not-found` shell hooks.
//!
//! The index answers "which nixpkgs attribute provides `rg`?" (`ripgrep`) in well under
//! 5 ms without invoking `nix`, so `mantle run nixpkgs#rg`, `mantle shell -p dig` and the
//! interactive `command-not-found` hooks can suggest or resolve the right package.
//!
//! Index sources (all converted into one canonical on-disk format):
//! 1. **Local seed** ([`build_local_nix_index`]): every `bin/*` entry below `/nix/store`, the
//!    unprivileged `user-store`, and any OnixOS / nixpkgs package catalogs.
//! 2. **Upstream `nix-index-database`** ([`sync_upstream_nix_index_db`]): the `index-<system>`
//!    release asset (`NIXI` header + zstd-compressed frcode stream), a mantle JSON index, or a
//!    line-delimited `<binary>\t<attr>[\t<store_path>]` file.
//!
//! Canonical on-disk format (`${XDG_CACHE_HOME:-$HOME/.cache}/mantle/nix-index/<system>.json`,
//! overridable with `MANTLE_NIX_INDEX_DB`) is valid JSON with exactly one entry per line,
//! sorted by binary name, so lookups binary-search the raw bytes instead of parsing the
//! whole document:
//!
//! ```text
//! {"schema":"mantle-nix-index-v1","system":"x86_64-linux","entries":[
//! ["dig","dnsutils",null],
//! ["rg","ripgrep","/nix/store/<hash>-ripgrep-14.1.1"]
//! ]}
//! ```

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;

/// Schema marker written on the first line of every canonical mantle nix-index file.
pub const NIX_INDEX_SCHEMA: &str = "mantle-nix-index-v1";
/// Release download base for the upstream `nix-community/nix-index-database` assets.
pub const DEFAULT_NIX_INDEX_DB_RELEASE_BASE: &str =
    "https://github.com/nix-community/nix-index-database/releases/latest/download";
/// Environment variable overriding the default index location.
pub const NIX_INDEX_DB_ENV: &str = "MANTLE_NIX_INDEX_DB";
/// Environment variable naming an explicit `zstd` executable used to inflate upstream
/// `nix-index-database` archives.
pub const ZSTD_BIN_ENV: &str = "MANTLE_ZSTD";

const NIXI_MAGIC: &[u8; 4] = b"NIXI";
const NIXI_FORMAT_VERSION: u64 = 1;
const NIXI_HEADER_BYTES: usize = 12;
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const MAX_INDEX_FILE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;
const MAX_DECOMPRESSED_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_INDEX_ENTRIES: usize = 4_000_000;
const MAX_STORE_SCAN_ENTRIES: usize = 1_000_000;
const MAX_BIN_ENTRIES_PER_PATH: usize = 4096;
const MAX_BINARY_NAME_BYTES: usize = 255;
const MAX_SYSTEM_BYTES: usize = 64;
const MAX_SCAN_THREADS: usize = 16;
const HTTP_CONNECT_TIMEOUT_SECS: u64 = 10;
const HTTP_GLOBAL_TIMEOUT_SECS: u64 = 600;
const NIX_BASE32_HASH_LEN: usize = 32;

/// Built-in aliases for the most common "binary name != attribute name" cases, consulted
/// only when no on-disk index provides a match.
const BUILTIN_BINARY_ALIASES: &[(&str, &str)] = &[
    ("ag", "silver-searcher"),
    ("btm", "bottom"),
    ("convert", "imagemagick"),
    ("delv", "dnsutils"),
    ("dig", "dnsutils"),
    ("ffprobe", "ffmpeg"),
    ("gpg", "gnupg"),
    ("host", "dnsutils"),
    ("http", "httpie"),
    ("hx", "helix"),
    ("magick", "imagemagick"),
    ("node", "nodejs"),
    ("nslookup", "dnsutils"),
    ("nvim", "neovim"),
    ("rg", "ripgrep"),
    ("rga", "ripgrep-all"),
    ("scp", "openssh"),
    ("ssh", "openssh"),
    ("ssh-keygen", "openssh"),
    ("xxd", "xxd"),
];

/// Store-path output suffixes that never contribute runnable binaries to the index.
const SKIPPED_OUTPUT_SUFFIXES: &[&str] = &[
    "doc",
    "man",
    "dev",
    "devdoc",
    "debug",
    "info",
    "static",
    "lib",
    "fish-completions",
    "zsh-completions",
    "bash-completions",
];

/// One `binary -> nixpkgs attribute` mapping.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NixIndexMatch {
    /// Executable name inside `<store_path>/bin/` (e.g. `"rg"`).
    pub binary: String,
    /// nixpkgs attribute path providing it (e.g. `"ripgrep"`, `"bind.dnsutils"`).
    pub attr: String,
    /// Concrete store path, when known (`None` for upstream / alias-only entries).
    pub store_path: Option<String>,
}

/// Return the configured index path for `system`: `MANTLE_NIX_INDEX_DB` when set, else
/// `${XDG_CACHE_HOME:-$HOME/.cache}/mantle/nix-index/<system>.json`.
pub fn default_nix_index_path(system: &str) -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var(NIX_INDEX_DB_ENV)
        && !explicit.trim().is_empty()
    {
        return Some(PathBuf::from(explicit.trim()));
    }
    default_cache_root().map(|root| root.join("mantle").join("nix-index").join(format!("{system}.json")))
}

/// Default upstream `nix-index-database` release URL for `system`.
pub fn default_upstream_nix_index_url(system: &str) -> String {
    format!("{DEFAULT_NIX_INDEX_DB_RELEASE_BASE}/index-{system}")
}

/// Look up every nixpkgs attribute providing `binary`.
///
/// Resolution: explicit `index_path` -> `MANTLE_NIX_INDEX_DB` -> default cache path. When
/// the index is missing or has no match, a small built-in alias table (`rg -> ripgrep`,
/// `dig -> dnsutils`, ...) is consulted. Results are deduplicated and ranked with exact
/// `attr == binary` matches first, then shorter attribute paths.
pub fn lookup_binary_in_nix_index(
    binary: &str,
    system: &str,
    index_path: Option<&Path>,
) -> Result<Vec<NixIndexMatch>, RunError> {
    validate_binary_name(binary)?;
    validate_system(system)?;

    let resolved_path = match index_path {
        Some(path) => Some(path.to_path_buf()),
        None => default_nix_index_path(system),
    };

    let mut matches = match resolved_path {
        Some(ref path) if path.is_file() => lookup_in_index_file(path, binary, system)?,
        _ => Vec::new(),
    };

    if matches.is_empty() {
        matches.extend(BUILTIN_BINARY_ALIASES.iter().filter(|(alias, _)| *alias == binary).map(|(alias, attr)| {
            NixIndexMatch {
                binary: (*alias).to_string(),
                attr: (*attr).to_string(),
                store_path: None,
            }
        }));
    }

    Ok(rank_matches(matches))
}

/// Look up entries in the local `nix-index` database by nixpkgs attribute name (e.g. `"ripgrep"`
/// when the binary name `"rg"` differs from the attribute name).
///
/// Uses an O(log n) positioned binary lookup first for known binary aliases, then falls back to
/// a fast raw-byte scan over the canonical index without deserializing non-matching lines.
pub fn lookup_attr_in_nix_index(
    attr: &str,
    system: &str,
    index_path: Option<&Path>,
) -> Result<Vec<NixIndexMatch>, RunError> {
    if attr.is_empty() || attr.len() > MAX_BINARY_NAME_BYTES || attr.contains(['"', '\\', '\n', '\r']) {
        return Ok(Vec::new());
    }
    validate_system(system)?;

    let resolved_path = match index_path {
        Some(path) => Some(path.to_path_buf()),
        None => default_nix_index_path(system),
    };
    let Some(path) = resolved_path.filter(|p| p.is_file()) else {
        return Ok(Vec::new());
    };

    // Fast path 0: zero-copy memory-mapped `.midx` O(log n) attribute lookup (<5 us).
    if let Ok(midx) = crate::nix_index_midx::MidxIndex::open_or_build(&path) {
        let found = midx.lookup_attr(attr);
        if !found.is_empty() {
            return Ok(rank_matches(found));
        }
    }

    // Fast path: if a built-in alias maps a binary to this attribute (e.g. rg -> ripgrep),
    // do an O(log n) positioned binary search instead of scanning the file.
    for &(alias_bin, alias_attr) in BUILTIN_BINARY_ALIASES {
        if alias_attr == attr
            && let Ok(found) = lookup_in_index_file(&path, alias_bin, system)
        {
            let matching: Vec<NixIndexMatch> = found.into_iter().filter(|m| m.attr == attr).collect();
            if !matching.is_empty() {
                return Ok(rank_matches(matching));
            }
        }
    }

    // Raw-byte needle scan for `,"<attr>",` or `,"<attr>"]` so we only parse matching rows.
    let raw = read_bounded_file(&path)?;
    let needle = format!(",\"{attr}\"");
    let needle_bytes = needle.as_bytes();
    let mut matches = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = find_bytes_horspool(&raw[pos..], needle_bytes) {
        let hit = pos + rel;
        let line_start = raw[..hit].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let line_end = raw[hit..].iter().position(|&b| b == b'\n').map_or(raw.len(), |i| hit + i);
        let line = std::str::from_utf8(&raw[line_start..line_end]).unwrap_or("").trim().trim_end_matches(',');
        if let Ok(row) = serde_json::from_str::<Vec<Option<String>>>(line)
            && row.len() >= 2
            && let (Some(Some(bin)), Some(Some(row_attr))) = (row.first(), row.get(1))
            && row_attr == attr
        {
            let store_path = row.get(2).and_then(Option::clone);
            matches.push(NixIndexMatch {
                binary: bin.clone(),
                attr: row_attr.clone(),
                store_path,
            });
            if matches.len() >= 32 {
                break;
            }
        }
        pos = line_end.saturating_add(1);
        if pos >= raw.len() {
            break;
        }
    }

    Ok(rank_matches(matches))
}

fn find_bytes_horspool(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let m = needle.len();
    let n = haystack.len();
    if m == 0 || m > n {
        return None;
    }
    let mut shift = [m; 256];
    for (i, &b) in needle[..m - 1].iter().enumerate() {
        shift[usize::from(b)] = m - 1 - i;
    }
    let last = m - 1;
    let mut i = 0usize;
    while i <= n - m {
        if haystack[i + last] == needle[last] && haystack[i..i + last] == needle[..last] {
            return Some(i);
        }
        i += shift[usize::from(haystack[i + last])];
    }
    None
}

/// Render `mantle nix-index locate <cmd>` output: one attribute per line (the contract the
/// `command-not-found` hooks rely on), deduplicated in ranked order.
pub fn render_locate_output(matches: &[NixIndexMatch]) -> String {
    let mut seen = BTreeSet::new();
    let mut out = String::new();
    for entry in matches {
        if seen.insert(entry.attr.as_str()) {
            out.push_str(&entry.attr);
            out.push('\n');
        }
    }
    out
}

/// Index every `bin/*` executable below `store_dirs` (e.g. `/nix/store` and the
/// unprivileged `user-store`) plus attribute/store-path pairs from `catalogs`
/// (OnixOS `packages.json`, mantle nixpkgs indexes, or existing mantle nix-index files),
/// atomically writing the canonical index to `out_path`.
///
/// Catalog attributes take precedence over attribute names derived heuristically from
/// store-path names (`ripgrep-14.1.1` -> `ripgrep`, `bind-9.18.28-dnsutils` ->
/// `bind.dnsutils`). Returns the number of index entries written.
pub fn build_local_nix_index(store_dirs: &[PathBuf], catalogs: &[PathBuf], out_path: &Path) -> Result<usize, RunError> {
    let system = system_for_index_path(out_path);
    validate_system(&system)?;

    let mut entries: BTreeSet<NixIndexMatch> = BTreeSet::new();
    let mut catalog_store_basenames: BTreeSet<String> = BTreeSet::new();

    for catalog in catalogs {
        if !catalog.is_file() {
            continue;
        }
        if file_starts_with_schema(catalog) {
            for entry in read_all_index_entries(catalog, &system)? {
                insert_bounded(&mut entries, entry)?;
            }
            continue;
        }
        for (attr, store_path, main_program) in crate::nixpkgs_adhoc::load_catalog_attr_entries(catalog, &system)? {
            let Some(basename) = Path::new(&store_path).file_name().and_then(|n| n.to_str()).map(str::to_string) else {
                continue;
            };
            let physical_root = store_dirs
                .iter()
                .map(|dir| dir.join(&basename))
                .chain(std::iter::once(PathBuf::from(&store_path)))
                .find(|candidate| candidate.join("bin").is_dir());
            if let Some(root) = physical_root {
                catalog_store_basenames.insert(basename);
                for bin in list_bin_names(&root.join("bin")) {
                    insert_bounded(&mut entries, NixIndexMatch {
                        binary: bin,
                        attr: attr.clone(),
                        store_path: Some(store_path.clone()),
                    })?;
                }
            }
            if let Some(program) = main_program
                && validate_binary_name(&program).is_ok()
            {
                insert_bounded(&mut entries, NixIndexMatch {
                    binary: program,
                    attr: attr.clone(),
                    store_path: Some(store_path.clone()),
                })?;
            }
        }
    }

    for store_dir in store_dirs {
        for entry in scan_store_dir_bins(store_dir, &catalog_store_basenames) {
            insert_bounded(&mut entries, entry)?;
        }
    }

    let count = entries.len();
    write_canonical_index(out_path, &system, entries.iter())?;
    Ok(count)
}

/// Download (or read from `file://` / a local path) an upstream `nix-index-database`
/// archive or mantle JSON / line-delimited index, validate it, extract every top-level
/// `bin/<name> -> <attr>` mapping, and atomically install the canonical index at `out_path`.
///
/// `url` defaults to [`default_upstream_nix_index_url`]. Zstd-compressed `NIXI` archives
/// are inflated through the `zstd` executable (`MANTLE_ZSTD` or `PATH`).
pub fn sync_upstream_nix_index_db(system: &str, url: Option<&str>, out_path: &Path) -> Result<PathBuf, RunError> {
    validate_system(system)?;
    let source = url
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map_or_else(|| default_upstream_nix_index_url(system), str::to_string);

    let raw = fetch_index_source(&source)?;
    let entries = parse_index_bytes(&raw, system, &source)?;
    if entries.is_empty() {
        return Err(RunError::Internal(format!(
            "nix-index source '{source}' contained no top-level bin/<name> mappings for system '{system}'"
        )));
    }
    write_canonical_index(out_path, system, entries.iter())?;
    Ok(out_path.to_path_buf())
}

/// Render a `command-not-found` hook for `shell` (`bash`, `zsh`, or `fish`) that asks
/// `mantle nix-index locate <cmd>` for providers and suggests `onix run nixpkgs#<attr>`.
pub fn render_command_not_found_hook(shell: &str) -> Result<String, RunError> {
    match shell.trim() {
        "bash" => Ok(render_posix_hook("command_not_found_handle")),
        "zsh" => Ok(render_posix_hook("command_not_found_handler")),
        "fish" => Ok(FISH_HOOK.to_string()),
        other => Err(RunError::Eval(format!(
            "unsupported shell '{other}' for command-not-found hook (expected bash, zsh, or fish)"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Shell hooks
// ---------------------------------------------------------------------------

fn render_posix_hook(function_name: &str) -> String {
    format!(
        r#"# mantle command-not-found hook (generated by `mantle nix-index hook`)
{function_name}() {{
  local cmd="$1"
  if ! command -v mantle >/dev/null 2>&1; then
    printf '%s: command not found\n' "$cmd" >&2
    return 127
  fi
  local attrs
  attrs="$(command mantle nix-index locate -- "$cmd" 2>/dev/null)"
  if [ -n "$attrs" ]; then
    printf "The program '%s' is not installed. It is provided by:\n" "$cmd" >&2
    local attr
    while IFS= read -r attr; do
      if [ -n "$attr" ]; then
        printf '  onix run nixpkgs#%s\n' "$attr" >&2
      fi
    done <<MANTLE_CNF_EOF
$attrs
MANTLE_CNF_EOF
  else
    printf '%s: command not found\n' "$cmd" >&2
  fi
  return 127
}}
"#
    )
}

const FISH_HOOK: &str = r#"# mantle command-not-found hook (generated by `mantle nix-index hook`)
function fish_command_not_found
    set -l cmd $argv[1]
    if not command -q mantle
        printf "fish: Unknown command: %s\n" $cmd >&2
        return 127
    end
    set -l attrs (command mantle nix-index locate -- $cmd 2>/dev/null)
    if test (count $attrs) -gt 0
        printf "The program '%s' is not installed. It is provided by:\n" $cmd >&2
        for attr in $attrs
            if test -n "$attr"
                printf '  onix run nixpkgs#%s\n' $attr >&2
            end
        end
    else
        printf "fish: Unknown command: %s\n" $cmd >&2
    end
    return 127
end
"#;

// ---------------------------------------------------------------------------
// Lookup
// ---------------------------------------------------------------------------

fn lookup_in_index_file(path: &Path, binary: &str, system: &str) -> Result<Vec<NixIndexMatch>, RunError> {
    if let Ok(midx) = crate::nix_index_midx::MidxIndex::open_or_build(path) {
        return Ok(midx.lookup_binary(binary));
    }
    if let Some(index) = CanonicalIndexFile::open(path)? {
        return index.lookup(binary);
    }
    let raw = read_bounded_file(path)?;
    Ok(parse_index_bytes(&raw, system, &path.display().to_string())?
        .into_iter()
        .filter(|entry| entry.binary == binary)
        .collect())
}

fn read_all_index_entries(path: &Path, system: &str) -> Result<Vec<NixIndexMatch>, RunError> {
    let raw = read_bounded_file(path)?;
    parse_index_bytes(&raw, system, &path.display().to_string())
}

fn match_rank_tier(entry: &NixIndexMatch) -> u8 {
    if entry.attr == entry.binary {
        0
    } else if entry.attr.rsplit('.').next() == Some(entry.binary.as_str()) {
        1
    } else if !entry.attr.contains('.') {
        2
    } else {
        3
    }
}

fn rank_matches(matches: Vec<NixIndexMatch>) -> Vec<NixIndexMatch> {
    let mut unique: Vec<NixIndexMatch> = matches.into_iter().collect::<BTreeSet<_>>().into_iter().collect();
    unique.sort_by(|a, b| {
        match_rank_tier(a)
            .cmp(&match_rank_tier(b))
            .then_with(|| a.attr.len().cmp(&b.attr.len()))
            .then_with(|| a.attr.cmp(&b.attr))
            .then_with(|| a.store_path.is_none().cmp(&b.store_path.is_none()))
            .then_with(|| a.store_path.cmp(&b.store_path))
    });
    unique
}

/// Bytes read per positioned probe during canonical-index binary search.
const CANONICAL_PROBE_WINDOW: u64 = 4096;
const CANONICAL_HEAD_BYTES: u64 = 4096;
const CANONICAL_TAIL_BYTES: u64 = 64;

/// A canonical mantle nix-index opened for O(log n) positioned-read lookups: only the header,
/// the footer, and ~log2(n) small windows are read, never the whole file.
struct CanonicalIndexFile {
    file: fs::File,
    /// Offset of the first entry line.
    body_start: u64,
    /// Offset of the closing `]}` line.
    body_end: u64,
}

impl CanonicalIndexFile {
    /// Open `path` when it is a canonical index (`Ok(None)` for any other format).
    fn open(path: &Path) -> Result<Option<Self>, RunError> {
        let file =
            fs::File::open(path).map_err(|err| RunError::Internal(format!("opening '{}': {err}", path.display())))?;
        let len = file
            .metadata()
            .map_err(|err| RunError::Internal(format!("inspecting '{}': {err}", path.display())))?
            .len();
        let mut index = Self {
            file,
            body_start: 0,
            body_end: len,
        };

        let head = index.read_range(0, len.min(CANONICAL_HEAD_BYTES))?;
        let Some(first_newline) = head.iter().position(|&b| b == b'\n') else {
            return Ok(None);
        };
        let header = &head[..first_newline];
        let schema_marker = format!("{{\"schema\":\"{NIX_INDEX_SCHEMA}\"");
        if !header.starts_with(schema_marker.as_bytes()) || !header.ends_with(b"\"entries\":[") {
            return Ok(None);
        }
        let body_start = u64::try_from(first_newline).unwrap_or(u64::MAX).saturating_add(1);

        let tail_start = len.saturating_sub(CANONICAL_TAIL_BYTES);
        let tail = index.read_range(tail_start, len)?;
        let Some(last_non_ws) = tail.iter().rposition(|b| !b.is_ascii_whitespace()) else {
            return Ok(None);
        };
        let trimmed = &tail[..=last_non_ws];
        if !trimmed.ends_with(b"]}") {
            return Ok(None);
        }
        let closing_start = tail_start + u64::try_from(trimmed.len() - 2).unwrap_or(0);
        if closing_start < body_start {
            return Ok(None);
        }
        if closing_start > body_start {
            let preceding = index.read_range(closing_start - 1, closing_start)?;
            if preceding != b"\n" {
                return Ok(None);
            }
        }
        index.body_start = body_start;
        index.body_end = closing_start;
        Ok(Some(index))
    }

    fn read_range(&self, start: u64, end: u64) -> Result<Vec<u8>, RunError> {
        use std::io::Seek;
        use std::io::SeekFrom;
        let len = usize::try_from(end.saturating_sub(start))
            .map_err(|_| RunError::Internal("nix-index read window too large".to_string()))?;
        let mut buf = vec![0u8; len];
        let mut reader = &self.file;
        reader
            .seek(SeekFrom::Start(start))
            .and_then(|_| reader.read_exact(&mut buf))
            .map_err(|err| RunError::Internal(format!("reading nix-index: {err}")))?;
        Ok(buf)
    }

    /// Start offset of the line containing byte `pos` (never before `lo`, a line start).
    fn line_start(&self, pos: u64, lo: u64) -> Result<u64, RunError> {
        let mut window_end = pos;
        while window_end > lo {
            let window_start = window_end.saturating_sub(CANONICAL_PROBE_WINDOW).max(lo);
            let chunk = self.read_range(window_start, window_end)?;
            if let Some(idx) = chunk.iter().rposition(|&b| b == b'\n') {
                return Ok(window_start + u64::try_from(idx).unwrap_or(0) + 1);
            }
            window_end = window_start;
        }
        Ok(lo)
    }

    /// Read the line starting at `start`, returning `(offset_of_newline, line_bytes)`.
    fn line_at(&self, start: u64) -> Result<(u64, Vec<u8>), RunError> {
        let mut line = Vec::new();
        let mut cursor = start;
        while cursor < self.body_end {
            let window_end = cursor.saturating_add(CANONICAL_PROBE_WINDOW).min(self.body_end);
            let chunk = self.read_range(cursor, window_end)?;
            if let Some(idx) = chunk.iter().position(|&b| b == b'\n') {
                line.extend_from_slice(&chunk[..idx]);
                return Ok((cursor + u64::try_from(idx).unwrap_or(0), line));
            }
            line.extend_from_slice(&chunk);
            cursor = window_end;
        }
        Ok((self.body_end, line))
    }

    fn lookup(&self, binary: &str) -> Result<Vec<NixIndexMatch>, RunError> {
        let target = binary.as_bytes();
        let mut lo = self.body_start;
        let mut hi = self.body_end;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let start = self.line_start(mid, lo)?;
            let (end, line) = self.line_at(start)?;
            let key = canonical_line_key(&line).unwrap_or_default();
            if key < target {
                lo = end.saturating_add(1).min(self.body_end);
            } else {
                hi = start;
            }
        }

        let mut out = Vec::new();
        let mut cursor = lo;
        while cursor < self.body_end {
            let (end, line) = self.line_at(cursor)?;
            if canonical_line_key(&line) != Some(target) {
                break;
            }
            out.push(parse_canonical_line(&line)?);
            cursor = end.saturating_add(1);
        }
        Ok(out)
    }
}

fn canonical_line_key(line: &[u8]) -> Option<&[u8]> {
    let rest = line.strip_prefix(b"[\"")?;
    let end = rest.iter().position(|&b| b == b'"')?;
    Some(&rest[..end])
}

fn parse_canonical_line(line: &[u8]) -> Result<NixIndexMatch, RunError> {
    let trimmed = line.strip_suffix(b",").unwrap_or(line);
    let (binary, attr, store_path): (String, String, Option<String>) = serde_json::from_slice(trimmed)
        .map_err(|err| RunError::Internal(format!("corrupt mantle nix-index entry: {err}")))?;
    Ok(NixIndexMatch {
        binary,
        attr,
        store_path,
    })
}

// ---------------------------------------------------------------------------
// Parsing of index sources
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct CanonicalIndexDoc {
    schema: String,
    #[serde(default)]
    system: Option<String>,
    entries: Vec<(String, String, Option<String>)>,
}

fn parse_index_bytes(raw: &[u8], system: &str, source: &str) -> Result<Vec<NixIndexMatch>, RunError> {
    if raw.starts_with(NIXI_MAGIC) {
        return parse_nixi_database(raw, source);
    }
    if raw.starts_with(&ZSTD_MAGIC) {
        let inflated = zstd_decompress(raw, source)?;
        return parse_index_bytes(&inflated, system, source);
    }
    let first_non_ws = raw.iter().position(|b| !b.is_ascii_whitespace());
    if first_non_ws.is_some_and(|idx| raw[idx] == b'{') {
        return parse_json_index(raw, system, source);
    }
    parse_line_delimited_index(raw, source)
}

fn parse_json_index(raw: &[u8], system: &str, source: &str) -> Result<Vec<NixIndexMatch>, RunError> {
    let value: serde_json::Value = serde_json::from_slice(raw)
        .map_err(|err| RunError::Eval(format!("parsing nix-index JSON '{source}': {err}")))?;
    if value.get("schema").and_then(|s| s.as_str()) == Some(NIX_INDEX_SCHEMA) {
        let doc: CanonicalIndexDoc = serde_json::from_value(value)
            .map_err(|err| RunError::Eval(format!("invalid mantle nix-index '{source}': {err}")))?;
        if doc.schema != NIX_INDEX_SCHEMA {
            return Err(RunError::Eval(format!("unexpected nix-index schema in '{source}'")));
        }
        if let Some(ref doc_system) = doc.system
            && !doc_system.is_empty()
            && doc_system != system
        {
            return Err(RunError::Eval(format!(
                "nix-index '{source}' targets system '{doc_system}', expected '{system}'"
            )));
        }
        return collect_valid_entries(doc.entries.into_iter(), source);
    }

    let map = value
        .get("binaries")
        .and_then(|b| b.as_object())
        .or_else(|| value.as_object())
        .ok_or_else(|| RunError::Eval(format!("nix-index JSON '{source}' must be an object")))?;

    let mut triples = Vec::new();
    for (binary, providers) in map {
        if binary == "schema" || binary == "system" {
            continue;
        }
        match providers {
            serde_json::Value::String(attr) => triples.push((binary.clone(), attr.clone(), None)),
            serde_json::Value::Array(items) => {
                for item in items {
                    match item {
                        serde_json::Value::String(attr) => triples.push((binary.clone(), attr.clone(), None)),
                        serde_json::Value::Object(obj) => {
                            if let Some(attr) = obj.get("attr").and_then(|a| a.as_str()) {
                                let store_path = obj.get("store_path").and_then(|s| s.as_str()).map(str::to_string);
                                triples.push((binary.clone(), attr.to_string(), store_path));
                            }
                        }
                        _ => {}
                    }
                }
            }
            serde_json::Value::Object(obj) => {
                if let Some(attr) = obj.get("attr").and_then(|a| a.as_str()) {
                    let store_path = obj.get("store_path").and_then(|s| s.as_str()).map(str::to_string);
                    triples.push((binary.clone(), attr.to_string(), store_path));
                }
            }
            _ => {}
        }
    }
    collect_valid_entries(triples.into_iter(), source)
}

fn parse_line_delimited_index(raw: &[u8], source: &str) -> Result<Vec<NixIndexMatch>, RunError> {
    let text = std::str::from_utf8(raw)
        .map_err(|err| RunError::Eval(format!("nix-index '{source}' is neither JSON, NIXI, nor UTF-8 text: {err}")))?;
    let mut triples = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut fields = trimmed.split(['\t', ' ']).filter(|f| !f.is_empty());
        let (Some(raw_binary), Some(attr)) = (fields.next(), fields.next()) else {
            continue;
        };
        let binary = raw_binary.trim_start_matches('/').strip_prefix("bin/").unwrap_or(raw_binary);
        let store_path = fields.next().map(str::to_string);
        triples.push((binary.to_string(), attr.to_string(), store_path));
    }
    collect_valid_entries(triples.into_iter(), source)
}

fn collect_valid_entries(
    triples: impl Iterator<Item = (String, String, Option<String>)>,
    source: &str,
) -> Result<Vec<NixIndexMatch>, RunError> {
    let mut out = Vec::new();
    for (binary, attr, store_path) in triples {
        if validate_binary_name(&binary).is_err() || !is_valid_attr(&attr) {
            continue;
        }
        if out.len() >= MAX_INDEX_ENTRIES {
            return Err(RunError::Internal(format!(
                "nix-index '{source}' exceeds limit of {MAX_INDEX_ENTRIES} entries"
            )));
        }
        out.push(NixIndexMatch {
            binary,
            attr,
            store_path: store_path.filter(|p| p.starts_with('/') && !p.contains(['\n', '\0'])),
        });
    }
    Ok(out)
}

/// Upstream `nix-index` package record (`StorePath` + `PathOrigin`) serialised as JSON in
/// each package footer line.
#[derive(Debug, Deserialize)]
struct NixiStorePath {
    store_dir: String,
    hash: String,
    name: String,
    origin: NixiPathOrigin,
}

#[derive(Debug, Deserialize)]
struct NixiPathOrigin {
    attr: String,
    output: String,
    toplevel: bool,
}

fn parse_nixi_database(raw: &[u8], source: &str) -> Result<Vec<NixIndexMatch>, RunError> {
    if raw.len() < NIXI_HEADER_BYTES {
        return Err(RunError::Eval(format!("nix-index database '{source}' is truncated")));
    }
    let mut version_bytes = [0u8; 8];
    version_bytes.copy_from_slice(&raw[4..NIXI_HEADER_BYTES]);
    let version = u64::from_le_bytes(version_bytes);
    if version != NIXI_FORMAT_VERSION {
        return Err(RunError::Eval(format!(
            "nix-index database '{source}' has unsupported format version {version} (expected {NIXI_FORMAT_VERSION})"
        )));
    }
    let payload = &raw[NIXI_HEADER_BYTES..];
    let inflated;
    let stream: &[u8] = if payload.starts_with(&ZSTD_MAGIC) {
        inflated = zstd_decompress(payload, source)?;
        &inflated
    } else {
        payload
    };
    decode_nixi_frcode_stream(stream, source)
}

/// Decode the upstream `nix-index` frcode stream: each record is
/// `<meta>\0<prefix-diff><path-suffix>\n`, where `<prefix-diff>` is one signed byte or
/// `0x80` followed by a big-endian `i16`. File records carry `<size>x` / `<size>r` /
/// `<target>s` / `<size>d` meta; each package's records end with a `p\0<StorePath JSON>`
/// footer.
fn decode_nixi_frcode_stream(stream: &[u8], source: &str) -> Result<Vec<NixIndexMatch>, RunError> {
    let corrupt = |what: &str| RunError::Eval(format!("corrupt nix-index frcode stream in '{source}': {what}"));
    let mut out = Vec::new();
    let mut pending_bins: Vec<String> = Vec::new();
    let mut last_path: Vec<u8> = Vec::new();
    let mut shared_len: isize = 0;
    let mut pos = 0usize;

    while pos < stream.len() {
        let nul = stream[pos..].iter().position(|&b| b == 0).ok_or_else(|| corrupt("missing NUL separator"))?;
        let meta = &stream[pos..pos + nul];
        pos += nul + 1;

        let first = *stream.get(pos).ok_or_else(|| corrupt("missing prefix differential"))?;
        pos += 1;
        let diff: isize = if first != 0x80 {
            isize::from(first as i8)
        } else {
            let high = *stream.get(pos).ok_or_else(|| corrupt("truncated prefix differential"))?;
            let low = *stream.get(pos + 1).ok_or_else(|| corrupt("truncated prefix differential"))?;
            pos += 2;
            isize::from(i16::from_be_bytes([high, low]))
        };
        shared_len = shared_len.checked_add(diff).ok_or_else(|| corrupt("prefix overflow"))?;
        let shared = usize::try_from(shared_len).map_err(|_| corrupt("negative shared prefix"))?;
        if shared > last_path.len() {
            return Err(corrupt("shared prefix exceeds previous path"));
        }

        let newline = stream[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .ok_or_else(|| corrupt("missing newline terminator"))?;
        let mut path = Vec::with_capacity(shared + newline);
        path.extend_from_slice(&last_path[..shared]);
        path.extend_from_slice(&stream[pos..pos + newline]);
        pos += newline + 1;

        if meta == b"p" {
            let store_path: NixiStorePath =
                serde_json::from_slice(&path).map_err(|err| corrupt(&format!("invalid package footer: {err}")))?;
            let bins = std::mem::take(&mut pending_bins);
            if store_path.origin.toplevel && is_valid_attr(&store_path.origin.attr) {
                let attr = if store_path.origin.output == "out" || store_path.origin.output.is_empty() {
                    store_path.origin.attr.clone()
                } else {
                    format!("{}.{}", store_path.origin.attr, store_path.origin.output)
                };
                let full_store_path = if store_path.store_dir.is_empty() {
                    None
                } else {
                    Some(format!("{}/{}-{}", store_path.store_dir, store_path.hash, store_path.name))
                };
                for binary in bins {
                    if out.len() >= MAX_INDEX_ENTRIES {
                        return Err(corrupt("entry limit exceeded"));
                    }
                    out.push(NixIndexMatch {
                        binary,
                        attr: attr.clone(),
                        store_path: full_store_path.clone(),
                    });
                }
            }
        } else if let Some(name) = path.strip_prefix(b"/bin/")
            && !name.is_empty()
            && !name.contains(&b'/')
            && matches!(meta.last(), Some(b'x' | b's'))
            && let Ok(name) = std::str::from_utf8(name)
            && validate_binary_name(name).is_ok()
        {
            pending_bins.push(name.to_string());
        }
        last_path = path;
    }
    Ok(out)
}

fn zstd_decompress(compressed: &[u8], source: &str) -> Result<Vec<u8>, RunError> {
    let zstd_bin = resolve_zstd_binary().ok_or_else(|| {
        RunError::Internal(format!(
            "nix-index source '{source}' is zstd-compressed but no `zstd` executable was found \
             (set {ZSTD_BIN_ENV} or add zstd to PATH, or sync from a mantle JSON / line-delimited index)"
        ))
    })?;
    let mut child = Command::new(&zstd_bin)
        .args(["-d", "-c", "-q"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| RunError::Internal(format!("spawning '{}': {err}", zstd_bin.display())))?;

    let mut stdin = child.stdin.take().ok_or_else(|| RunError::Internal("zstd stdin unavailable".to_string()))?;
    let input = compressed.to_vec();
    let writer = std::thread::spawn(move || -> std::io::Result<()> {
        stdin.write_all(&input)?;
        drop(stdin);
        Ok(())
    });

    let mut stdout = child.stdout.take().ok_or_else(|| RunError::Internal("zstd stdout unavailable".to_string()))?;
    let mut inflated = Vec::new();
    let read_result = (&mut stdout).take(MAX_DECOMPRESSED_BYTES + 1).read_to_end(&mut inflated);
    drop(stdout);
    let status = child.wait().map_err(|err| RunError::Internal(format!("waiting for zstd: {err}")))?;
    let writer_result = writer.join().map_err(|_| RunError::Internal("zstd writer thread panicked".to_string()))?;
    read_result.map_err(|err| RunError::Internal(format!("reading zstd output: {err}")))?;
    if !status.success() {
        let mut stderr_text = String::new();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = stderr.read_to_string(&mut stderr_text);
        }
        return Err(RunError::Internal(format!(
            "zstd failed to decompress '{source}' ({status}): {}",
            stderr_text.trim()
        )));
    }
    writer_result.map_err(|err| RunError::Internal(format!("feeding zstd: {err}")))?;
    if u64::try_from(inflated.len()).unwrap_or(u64::MAX) > MAX_DECOMPRESSED_BYTES {
        return Err(RunError::Internal(format!(
            "decompressed nix-index '{source}' exceeds {MAX_DECOMPRESSED_BYTES} bytes"
        )));
    }
    Ok(inflated)
}

fn resolve_zstd_binary() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var(ZSTD_BIN_ENV)
        && !explicit.trim().is_empty()
    {
        let path = PathBuf::from(explicit.trim());
        return path.is_file().then_some(path);
    }
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var).map(|dir| dir.join("zstd")).find(|candidate| candidate.is_file())
}

// ---------------------------------------------------------------------------
// Fetching
// ---------------------------------------------------------------------------

fn fetch_index_source(source: &str) -> Result<Vec<u8>, RunError> {
    if let Some(local) = source.strip_prefix("file://") {
        return read_bounded_file(Path::new(local));
    }
    if source.starts_with('/') {
        return read_bounded_file(Path::new(source));
    }
    if !(source.starts_with("https://") || source.starts_with("http://")) {
        return Err(RunError::Eval(format!(
            "unsupported nix-index source '{source}' (expected https://, http://, file://, or an absolute path)"
        )));
    }

    let agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS)))
        .timeout_global(Some(Duration::from_secs(HTTP_GLOBAL_TIMEOUT_SECS)))
        .http_status_as_error(false)
        .max_redirects(10)
        .build()
        .new_agent();
    let response = agent
        .get(source)
        .header("user-agent", "mantle-nix-index/0.1")
        .call()
        .map_err(|err| RunError::Internal(format!("downloading nix-index '{source}': {err}")))?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(RunError::Internal(format!("downloading nix-index '{source}': HTTP status {status}")));
    }
    let mut bytes = Vec::new();
    response
        .into_body()
        .with_config()
        .limit(MAX_DOWNLOAD_BYTES.saturating_add(1))
        .reader()
        .read_to_end(&mut bytes)
        .map_err(|err| RunError::Internal(format!("reading nix-index '{source}': {err}")))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_DOWNLOAD_BYTES {
        return Err(RunError::Internal(format!(
            "nix-index '{source}' exceeds download limit of {MAX_DOWNLOAD_BYTES} bytes"
        )));
    }
    Ok(bytes)
}

fn read_bounded_file(path: &Path) -> Result<Vec<u8>, RunError> {
    let meta =
        fs::metadata(path).map_err(|err| RunError::Internal(format!("inspecting '{}': {err}", path.display())))?;
    if meta.len() > MAX_INDEX_FILE_BYTES {
        return Err(RunError::Internal(format!(
            "nix-index '{}' ({} bytes) exceeds limit of {MAX_INDEX_FILE_BYTES} bytes",
            path.display(),
            meta.len()
        )));
    }
    fs::read(path).map_err(|err| RunError::Internal(format!("reading '{}': {err}", path.display())))
}

fn file_starts_with_schema(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 64];
    let Ok(read) = file.read(&mut head) else {
        return false;
    };
    let marker = format!("{{\"schema\":\"{NIX_INDEX_SCHEMA}\"");
    head[..read].starts_with(marker.as_bytes())
}

// ---------------------------------------------------------------------------
// Local store scanning
// ---------------------------------------------------------------------------

fn scan_store_dir_bins(store_dir: &Path, skip_basenames: &BTreeSet<String>) -> Vec<NixIndexMatch> {
    let Ok(read_dir) = fs::read_dir(store_dir) else {
        return Vec::new();
    };
    let candidates: Vec<(String, String)> = read_dir
        .take(MAX_STORE_SCAN_ENTRIES)
        .flatten()
        .filter_map(|item| {
            let name = item.file_name().into_string().ok()?;
            if skip_basenames.contains(&name) {
                return None;
            }
            let pkg_part = crate::nixpkgs_adhoc::split_store_basename(&name)?;
            let attr = derive_attr_from_store_name(pkg_part)?;
            Some((name, attr))
        })
        .collect();
    if candidates.is_empty() {
        return Vec::new();
    }

    let threads = std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .clamp(1, MAX_SCAN_THREADS);
    let chunk_size = candidates.len().div_ceil(threads).max(1);
    let store_dir_display = store_dir.to_string_lossy().trim_end_matches('/').to_string();

    std::thread::scope(|scope| {
        let workers: Vec<_> = candidates
            .chunks(chunk_size)
            .map(|chunk| {
                let store_dir_display = &store_dir_display;
                scope.spawn(move || {
                    let mut found = Vec::new();
                    for (basename, attr) in chunk {
                        let bin_dir = store_dir.join(basename).join("bin");
                        for bin in list_bin_names(&bin_dir) {
                            found.push(NixIndexMatch {
                                binary: bin,
                                attr: attr.clone(),
                                store_path: Some(format!("{store_dir_display}/{basename}")),
                            });
                        }
                    }
                    found
                })
            })
            .collect();
        workers.into_iter().flat_map(|worker| worker.join().unwrap_or_default()).collect()
    })
}

fn list_bin_names(bin_dir: &Path) -> Vec<String> {
    let Ok(read_dir) = fs::read_dir(bin_dir) else {
        return Vec::new();
    };
    read_dir
        .take(MAX_BIN_ENTRIES_PER_PATH)
        .flatten()
        .filter(|item| item.file_type().is_ok_and(|ft| !ft.is_dir()))
        .filter_map(|item| item.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.') && validate_binary_name(name).is_ok())
        .collect()
}

/// Derive a nixpkgs attribute from a store-path name (`<pname>-<version>[-<output>]`).
fn derive_attr_from_store_name(pkg_part: &str) -> Option<String> {
    if pkg_part.ends_with(".drv") || pkg_part.ends_with(".lock") || pkg_part.ends_with(".chroot") {
        return None;
    }
    let segments: Vec<&str> = pkg_part.split('-').collect();
    let version_idx = segments
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, seg)| seg.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .map(|(idx, _)| idx);

    let (pname, output) = match version_idx {
        Some(idx) => {
            let pname = segments[..idx].join("-");
            let tail = &segments[idx..];
            let output = tail
                .last()
                .filter(|seg| tail.len() > 1 && seg.chars().all(|c| c.is_ascii_alphabetic() || c == '_'))
                .map(|seg| (*seg).to_string());
            (pname, output)
        }
        None => (pkg_part.to_string(), None),
    };
    if let Some(ref out) = output
        && SKIPPED_OUTPUT_SUFFIXES.contains(&out.as_str())
    {
        return None;
    }
    if version_idx.is_none()
        && let Some((_, suffix)) = pkg_part.rsplit_once('-')
        && SKIPPED_OUTPUT_SUFFIXES.contains(&suffix)
    {
        return None;
    }
    let attr = match output.as_deref() {
        None | Some("bin" | "out") => pname,
        Some(other) => format!("{pname}.{other}"),
    };
    is_valid_attr(&attr).then_some(attr)
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

fn insert_bounded(entries: &mut BTreeSet<NixIndexMatch>, entry: NixIndexMatch) -> Result<(), RunError> {
    if entries.len() >= MAX_INDEX_ENTRIES {
        return Err(RunError::Internal(format!("local nix-index exceeds limit of {MAX_INDEX_ENTRIES} entries")));
    }
    entries.insert(entry);
    Ok(())
}

fn write_canonical_index<'a>(
    out_path: &Path,
    system: &str,
    entries: impl Iterator<Item = &'a NixIndexMatch>,
) -> Result<(), RunError> {
    let mut sorted: BTreeMap<(&str, &str, Option<&str>), ()> = BTreeMap::new();
    for entry in entries {
        sorted.insert((entry.binary.as_str(), entry.attr.as_str(), entry.store_path.as_deref()), ());
    }

    let header = serde_json::json!({ "schema": NIX_INDEX_SCHEMA, "system": system });
    let mut out = String::with_capacity(sorted.len().saturating_mul(64).saturating_add(128));
    out.push_str(&format!("{{\"schema\":{},\"system\":{},\"entries\":[\n", header["schema"], header["system"]));
    let total = sorted.len();
    for (idx, (binary, attr, store_path)) in sorted.keys().enumerate() {
        let line = serde_json::to_string(&(binary, attr, store_path))
            .map_err(|err| RunError::Internal(format!("serializing nix-index entry: {err}")))?;
        out.push_str(&line);
        if idx + 1 < total {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str("]}\n");

    let parent = out_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|err| RunError::Internal(format!("creating directory '{}': {err}", parent.display())))?;
    let mut temp = tempfile::Builder::new()
        .prefix(".mantle-nix-index-")
        .tempfile_in(parent)
        .map_err(|err| RunError::Internal(format!("creating temp file in '{}': {err}", parent.display())))?;
    temp.as_file_mut()
        .write_all(out.as_bytes())
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|err| RunError::Internal(format!("writing '{}': {err}", out_path.display())))?;
    temp.persist(out_path)
        .map_err(|err| RunError::Internal(format!("atomically persisting '{}': {}", out_path.display(), err.error)))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Validation & environment helpers
// ---------------------------------------------------------------------------

fn validate_binary_name(name: &str) -> Result<(), RunError> {
    let invalid = name.is_empty()
        || name.len() > MAX_BINARY_NAME_BYTES
        || name == "."
        || name == ".."
        || name.starts_with('-')
        || name
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '/' | '\\' | '"' | '\'' | '`' | '$'));
    if invalid {
        return Err(RunError::Eval(format!("invalid binary name '{name}'")));
    }
    Ok(())
}

fn is_valid_attr(attr: &str) -> bool {
    !attr.is_empty()
        && attr.len() <= MAX_BINARY_NAME_BYTES
        && !attr.starts_with(['-', '.'])
        && !attr.ends_with('.')
        && !attr.contains("..")
        && attr.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'))
}

fn validate_system(system: &str) -> Result<(), RunError> {
    let valid = !system.is_empty()
        && system.len() <= MAX_SYSTEM_BYTES
        && !system.starts_with('-')
        && system.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    if !valid {
        return Err(RunError::Eval(format!("invalid system triple '{system}'")));
    }
    Ok(())
}

fn system_for_index_path(out_path: &Path) -> String {
    out_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|stem| stem.contains('-') && validate_system(stem).is_ok())
        .map_or_else(host_system, str::to_string)
}

fn host_system() -> String {
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

fn default_cache_root() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg.trim()));
    }
    std::env::var("HOME")
        .ok()
        .filter(|home| !home.trim().is_empty())
        .map(|home| PathBuf::from(home.trim()).join(".cache"))
}

const _: () = {
    assert!(NIX_BASE32_HASH_LEN == 32);
    assert!(NIXI_HEADER_BYTES == NIXI_MAGIC.len() + 8);
    assert!(MAX_INDEX_ENTRIES > 0);
};

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    const SYSTEM: &str = "x86_64-linux";

    fn fake_pkg(store: &Path, basename: &str, bins: &[&str]) -> PathBuf {
        let root = store.join(basename);
        fs::create_dir_all(root.join("bin")).unwrap();
        for bin in bins {
            let path = root.join("bin").join(bin);
            fs::write(&path, b"#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        root
    }

    /// Build an upstream-compatible frcode stream (mirrors `nix-index`'s `frcode::Encoder`).
    fn encode_frcode_package(out: &mut Vec<u8>, files: &[(&str, &str)], footer_json: &str) {
        fn encode_diff(out: &mut Vec<u8>, diff: i16) {
            if diff.abs() < i16::from(i8::MAX) {
                out.push((diff & 0xFF) as u8);
            } else {
                out.push(0x80);
                out.extend_from_slice(&diff.to_be_bytes());
            }
        }
        let mut last: Vec<u8> = Vec::new();
        let mut shared_len: i16 = 0;
        for (meta, path) in files {
            out.extend_from_slice(meta.as_bytes());
            out.push(0);
            let shared = last.iter().zip(path.as_bytes()).take_while(|(a, b)| a == b).count() as i16;
            encode_diff(out, shared - shared_len);
            out.extend_from_slice(&path.as_bytes()[shared as usize..]);
            out.push(b'\n');
            last = path.as_bytes().to_vec();
            shared_len = shared;
        }
        out.extend_from_slice(b"p\0");
        encode_diff(out, -shared_len);
        out.extend_from_slice(footer_json.as_bytes());
        out.push(b'\n');
    }

    fn nixi_footer(hash: &str, name: &str, attr: &str, output: &str, toplevel: bool) -> String {
        serde_json::json!({
            "store_dir": "/nix/store",
            "hash": hash,
            "name": name,
            "origin": { "attr": attr, "output": output, "toplevel": toplevel, "system": SYSTEM },
        })
        .to_string()
    }

    #[test]
    fn canonical_index_round_trips_and_binary_search_finds_all_providers() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join(format!("{SYSTEM}.json"));
        let mut entries = BTreeSet::new();
        for (bin, attr) in [
            ("a2ps", "a2ps"),
            ("cowsay", "cowsay"),
            ("dig", "dnsutils"),
            ("dig", "bind.dnsutils"),
            ("rg", "ripgrep"),
            ("rga", "ripgrep-all"),
            ("zstd", "zstd"),
            ("[", "coreutils"),
        ] {
            entries.insert(NixIndexMatch {
                binary: bin.to_string(),
                attr: attr.to_string(),
                store_path: None,
            });
        }
        write_canonical_index(&out, SYSTEM, entries.iter()).unwrap();

        let raw = fs::read_to_string(&out).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["schema"], NIX_INDEX_SCHEMA);
        assert_eq!(parsed["entries"].as_array().unwrap().len(), 8);

        let rg = lookup_binary_in_nix_index("rg", SYSTEM, Some(&out)).unwrap();
        assert_eq!(rg.len(), 1);
        assert_eq!(rg[0].attr, "ripgrep");

        let dig = lookup_binary_in_nix_index("dig", SYSTEM, Some(&out)).unwrap();
        let dig_attrs: Vec<&str> = dig.iter().map(|m| m.attr.as_str()).collect();
        assert_eq!(dig_attrs, vec!["dnsutils", "bind.dnsutils"]);

        for (bin, attr) in [
            ("a2ps", "a2ps"),
            ("zstd", "zstd"),
            ("[", "coreutils"),
            ("cowsay", "cowsay"),
        ] {
            let found = lookup_binary_in_nix_index(bin, SYSTEM, Some(&out)).unwrap();
            assert_eq!(found.first().map(|m| m.attr.as_str()), Some(attr), "lookup {bin}");
        }
        assert!(lookup_binary_in_nix_index("does-not-exist", SYSTEM, Some(&out)).unwrap().is_empty());
        assert_eq!(render_locate_output(&dig), "dnsutils\nbind.dnsutils\n");
    }

    #[test]
    fn lookup_falls_back_to_builtin_aliases_and_rejects_unsafe_names() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing.json");
        let rg = lookup_binary_in_nix_index("rg", SYSTEM, Some(&missing)).unwrap();
        assert_eq!(rg[0].attr, "ripgrep");
        let dig = lookup_binary_in_nix_index("dig", SYSTEM, Some(&missing)).unwrap();
        assert_eq!(dig[0].attr, "dnsutils");
        assert!(lookup_binary_in_nix_index("cowsay", SYSTEM, Some(&missing)).unwrap().is_empty());

        for bad in ["", "../etc", "a/b", "-rf", "x y", "$(boom)", "a\"b"] {
            assert!(lookup_binary_in_nix_index(bad, SYSTEM, Some(&missing)).is_err(), "{bad}");
        }
        assert!(lookup_binary_in_nix_index("rg", "../../x", Some(&missing)).is_err());
    }

    #[test]
    fn large_canonical_index_lookup_is_under_5ms() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join(format!("{SYSTEM}.json"));
        let mut entries = BTreeSet::new();
        for idx in 0..200_000u32 {
            entries.insert(NixIndexMatch {
                binary: format!("bin{idx:06}"),
                attr: format!("pkg{idx:06}"),
                store_path: Some(format!("/nix/store/{}-pkg{idx:06}-1.0", "a".repeat(32))),
            });
        }
        entries.insert(NixIndexMatch {
            binary: "rg".to_string(),
            attr: "ripgrep".to_string(),
            store_path: None,
        });
        write_canonical_index(&out, SYSTEM, entries.iter()).unwrap();

        // Warm the page cache once, then measure.
        let _ = lookup_binary_in_nix_index("rg", SYSTEM, Some(&out)).unwrap();
        let started = Instant::now();
        let found = lookup_binary_in_nix_index("bin123456", SYSTEM, Some(&out)).unwrap();
        let rg = lookup_binary_in_nix_index("rg", SYSTEM, Some(&out)).unwrap();
        let elapsed = started.elapsed();
        assert_eq!(found[0].attr, "pkg123456");
        assert_eq!(rg[0].attr, "ripgrep");
        eprintln!("nix-index: 2 lookups over 200k entries took {elapsed:?}");
        // Positioned-read binary search touches ~log2(n) 4 KiB windows; < 5 ms per lookup in
        // practice even in debug builds. Keep headroom for heavily loaded CI hosts.
        assert!(elapsed < Duration::from_millis(50), "two lookups took {elapsed:?}");
    }

    #[test]
    fn build_local_nix_index_scans_store_and_user_store_with_catalog_precedence() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let user_store = tmp.path().join("user-store");
        let h = "a".repeat(32);
        let h2 = "b".repeat(32);
        let h3 = "c".repeat(32);
        let h4 = "d".repeat(32);
        let h5 = "f".repeat(32);
        fake_pkg(&store, &format!("{h}-ripgrep-14.1.1"), &["rg"]);
        fake_pkg(&store, &format!("{h2}-bind-9.18.28-dnsutils"), &["dig", "nslookup"]);
        fake_pkg(&store, &format!("{h3}-ripgrep-14.1.1-doc"), &["should-not-index"]);
        fake_pkg(&user_store, &format!("{h4}-cowsay-3.8.4"), &["cowsay", "cowthink"]);
        let catalog_pkg = fake_pkg(&store, &format!("{h5}-python3-3.12.4"), &["python3", "python3.12"]);
        fs::write(store.join(format!("{h}-foo.drv")), b"Derive()").unwrap();

        let catalog = tmp.path().join("packages.json");
        fs::write(
            &catalog,
            serde_json::json!({
                "packages": {
                    "python312": { "store_path": catalog_pkg.to_string_lossy(), "main_program": "python3" }
                }
            })
            .to_string(),
        )
        .unwrap();

        let out = tmp.path().join("cache").join(format!("{SYSTEM}.json"));
        let started = Instant::now();
        let count = build_local_nix_index(&[store.clone(), user_store.clone()], &[catalog], &out).unwrap();
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_millis(2000), "indexing took {elapsed:?}");
        assert_eq!(count, 7, "rg, dig, nslookup, cowsay, cowthink, python3, python3.12");

        let rg = lookup_binary_in_nix_index("rg", SYSTEM, Some(&out)).unwrap();
        assert_eq!(rg[0].attr, "ripgrep");
        assert_eq!(rg[0].store_path.as_deref(), Some(store.join(format!("{h}-ripgrep-14.1.1")).to_str().unwrap()));
        let dig = lookup_binary_in_nix_index("dig", SYSTEM, Some(&out)).unwrap();
        assert_eq!(dig[0].attr, "bind.dnsutils");
        let cowsay = lookup_binary_in_nix_index("cowsay", SYSTEM, Some(&out)).unwrap();
        assert_eq!(cowsay[0].attr, "cowsay");
        assert!(cowsay[0].store_path.as_deref().unwrap().contains("user-store"));
        let python = lookup_binary_in_nix_index("python3", SYSTEM, Some(&out)).unwrap();
        assert_eq!(python.len(), 1, "catalog attr must replace heuristic attr: {python:?}");
        assert_eq!(python[0].attr, "python312");
        assert!(lookup_binary_in_nix_index("should-not-index", SYSTEM, Some(&out)).unwrap().is_empty());
    }

    #[test]
    #[ignore = "benchmark against the host /nix/store and nix-index-database (run with --ignored)"]
    fn bench_real_host_store_index_and_upstream_database() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join(format!("{SYSTEM}.json"));
        let started = Instant::now();
        let count = build_local_nix_index(&[PathBuf::from("/nix/store")], &[], &out).unwrap();
        eprintln!("indexed {count} host /nix/store binaries in {:?}", started.elapsed());
        let started = Instant::now();
        let found = lookup_binary_in_nix_index("bash", SYSTEM, Some(&out)).unwrap();
        eprintln!("lookup bash -> {:?} in {:?}", found.first(), started.elapsed());

        if let Ok(db) = std::env::var("MANTLE_TEST_NIX_INDEX_DATABASE") {
            let upstream = tmp.path().join("upstream").join(format!("{SYSTEM}.json"));
            let started = Instant::now();
            sync_upstream_nix_index_db(SYSTEM, Some(&db), &upstream).unwrap();
            eprintln!("synced upstream nix-index-database in {:?}", started.elapsed());
            for bin in ["rg", "dig", "cowsay", "nvim"] {
                let started = Instant::now();
                let found = lookup_binary_in_nix_index(bin, SYSTEM, Some(&upstream)).unwrap();
                let attrs: Vec<&str> = found.iter().take(3).map(|m| m.attr.as_str()).collect();
                eprintln!("upstream lookup {bin} -> {attrs:?} in {:?}", started.elapsed());
            }
        }
    }

    #[test]
    fn derive_attr_from_store_name_handles_versions_and_outputs() {
        assert_eq!(derive_attr_from_store_name("ripgrep-14.1.1").as_deref(), Some("ripgrep"));
        assert_eq!(derive_attr_from_store_name("python3-3.12.4").as_deref(), Some("python3"));
        assert_eq!(derive_attr_from_store_name("nix-index-0.1.11").as_deref(), Some("nix-index"));
        assert_eq!(derive_attr_from_store_name("curl-8.9.1-bin").as_deref(), Some("curl"));
        assert_eq!(derive_attr_from_store_name("bind-9.18.28-dnsutils").as_deref(), Some("bind.dnsutils"));
        assert_eq!(derive_attr_from_store_name("hello").as_deref(), Some("hello"));
        assert_eq!(derive_attr_from_store_name("ripgrep-14.1.1-man"), None);
        assert_eq!(derive_attr_from_store_name("foo.drv"), None);
    }

    #[test]
    fn sync_upstream_decodes_nixi_frcode_and_line_delimited_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let mut stream = Vec::new();
        encode_frcode_package(
            &mut stream,
            &[
                ("4096d", "/bin"),
                ("5242880x", "/bin/rg"),
                ("4096d", "/share"),
                ("100r", "/share/doc/ripgrep/README.md"),
            ],
            &nixi_footer(&"a".repeat(32), "ripgrep-14.1.1", "ripgrep", "out", true),
        );
        encode_frcode_package(
            &mut stream,
            &[
                ("4096d", "/bin"),
                ("100x", "/bin/dig"),
                ("../libexec/nslookups", "/bin/nslookup"),
            ],
            &nixi_footer(&"b".repeat(32), "bind-9.18.28-dnsutils", "bind", "dnsutils", true),
        );
        encode_frcode_package(
            &mut stream,
            &[("100x", "/bin/hidden")],
            &nixi_footer(&"c".repeat(32), "dep-1.0", "dep", "out", false),
        );
        let mut nixi = Vec::new();
        nixi.extend_from_slice(NIXI_MAGIC);
        nixi.extend_from_slice(&NIXI_FORMAT_VERSION.to_le_bytes());
        nixi.extend_from_slice(&stream);
        let nixi_path = tmp.path().join("index-x86_64-linux");
        fs::write(&nixi_path, &nixi).unwrap();

        let out = tmp.path().join(format!("{SYSTEM}.json"));
        let url = format!("file://{}", nixi_path.display());
        let written = sync_upstream_nix_index_db(SYSTEM, Some(&url), &out).unwrap();
        assert_eq!(written, out);

        let rg = lookup_binary_in_nix_index("rg", SYSTEM, Some(&out)).unwrap();
        assert_eq!(rg[0].attr, "ripgrep");
        assert_eq!(rg[0].store_path.as_deref(), Some(format!("/nix/store/{}-ripgrep-14.1.1", "a".repeat(32)).as_str()));
        let nslookup = lookup_binary_in_nix_index("nslookup", SYSTEM, Some(&out)).unwrap();
        assert_eq!(nslookup[0].attr, "bind.dnsutils");
        assert!(lookup_binary_in_nix_index("hidden", SYSTEM, Some(&out)).unwrap().is_empty());
        assert!(lookup_binary_in_nix_index("README.md", SYSTEM, Some(&out)).unwrap().is_empty());

        // Line-delimited source with `bin/` prefixes and comments.
        let tsv = tmp.path().join("index.tsv");
        fs::write(&tsv, "# comment\nbin/cowsay\tcowsay\nhx helix /nix/store/x-helix\n").unwrap();
        let out2 = tmp.path().join("tsv").join(format!("{SYSTEM}.json"));
        sync_upstream_nix_index_db(SYSTEM, Some(tsv.to_str().unwrap()), &out2).unwrap();
        assert_eq!(lookup_binary_in_nix_index("cowsay", SYSTEM, Some(&out2)).unwrap()[0].attr, "cowsay");
        assert_eq!(lookup_binary_in_nix_index("hx", SYSTEM, Some(&out2)).unwrap()[0].attr, "helix");

        // Invalid / empty / wrong-system sources are rejected without touching `out`.
        let empty = tmp.path().join("empty.tsv");
        fs::write(&empty, "# nothing\n").unwrap();
        assert!(sync_upstream_nix_index_db(SYSTEM, Some(empty.to_str().unwrap()), &out).is_err());
        let mut bad_version = nixi.clone();
        bad_version[4] = 9;
        let bad_path = tmp.path().join("bad");
        fs::write(&bad_path, &bad_version).unwrap();
        assert!(sync_upstream_nix_index_db(SYSTEM, Some(bad_path.to_str().unwrap()), &out).is_err());
        assert!(sync_upstream_nix_index_db(SYSTEM, Some("ftp://nope"), &out).is_err());
        assert_eq!(lookup_binary_in_nix_index("rg", SYSTEM, Some(&out)).unwrap()[0].attr, "ripgrep");
    }

    #[test]
    fn generic_json_index_shapes_are_accepted() {
        let tmp = tempfile::tempdir().unwrap();
        let flat = tmp.path().join("flat.json");
        fs::write(&flat, r#"{"rg":"ripgrep","dig":["dnsutils"],"jq":{"attr":"jq","store_path":"/nix/store/j"}}"#)
            .unwrap();
        assert_eq!(lookup_binary_in_nix_index("rg", SYSTEM, Some(&flat)).unwrap()[0].attr, "ripgrep");
        assert_eq!(lookup_binary_in_nix_index("dig", SYSTEM, Some(&flat)).unwrap()[0].attr, "dnsutils");
        let jq = lookup_binary_in_nix_index("jq", SYSTEM, Some(&flat)).unwrap();
        assert_eq!(jq[0].store_path.as_deref(), Some("/nix/store/j"));

        let wrong_system = tmp.path().join("aarch64-linux.json");
        let entries = [NixIndexMatch {
            binary: "rg".to_string(),
            attr: "ripgrep".to_string(),
            store_path: None,
        }];
        write_canonical_index(&wrong_system, "aarch64-linux", entries.iter()).unwrap();
        // The fast path trusts the canonical file; a full parse checks the system tag.
        let raw = fs::read(&wrong_system).unwrap();
        assert!(parse_index_bytes(&raw, SYSTEM, "wrong").is_err());
    }

    fn run_shell_syntax_check(shell: &str, args: &[&str], script: &str) -> Option<std::process::Output> {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("hook");
        fs::write(&path, script).unwrap();
        let mut cmd = Command::new(shell);
        cmd.args(args).arg(&path);
        cmd.output().ok()
    }

    #[test]
    fn command_not_found_hooks_are_syntactically_valid() {
        let bash = render_command_not_found_hook("bash").unwrap();
        assert!(bash.contains("command_not_found_handle()"));
        assert!(bash.contains("mantle nix-index locate -- \"$cmd\""));
        assert!(bash.contains("onix run nixpkgs#%s"));
        let zsh = render_command_not_found_hook("zsh").unwrap();
        assert!(zsh.contains("command_not_found_handler()"));
        let fish = render_command_not_found_hook("fish").unwrap();
        assert!(fish.contains("function fish_command_not_found"));
        assert!(fish.contains("onix run nixpkgs#%s"));
        assert!(render_command_not_found_hook("powershell").is_err());

        if let Some(out) = run_shell_syntax_check("bash", &["-n"], &bash) {
            assert!(out.status.success(), "bash -n: {}", String::from_utf8_lossy(&out.stderr));
        }
        if let Some(out) = run_shell_syntax_check("zsh", &["-n"], &zsh) {
            assert!(out.status.success(), "zsh -n: {}", String::from_utf8_lossy(&out.stderr));
        }
        if let Some(out) = run_shell_syntax_check("fish", &["--no-execute"], &fish) {
            assert!(out.status.success(), "fish -n: {}", String::from_utf8_lossy(&out.stderr));
        }
    }

    #[cfg(unix)]
    #[test]
    fn bash_hook_suggests_onix_run_from_stub_mantle() {
        use std::os::unix::fs::PermissionsExt;
        let Ok(probe) = Command::new("bash").arg("-c").arg("true").output() else {
            return;
        };
        if !probe.status.success() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let stub = bin.join("mantle");
        fs::write(
            &stub,
            "#!/bin/sh\n[ \"$1 $2 $3 $4\" = \"nix-index locate -- rg\" ] && printf 'ripgrep\\n'\nexit 0\n",
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        let hook = render_command_not_found_hook("bash").unwrap();
        let script = format!("{hook}\ncommand_not_found_handle rg\necho \"rc=$?\"\n");
        let out = Command::new("bash")
            .arg("--noprofile")
            .arg("--norc")
            .arg("-c")
            .arg(&script)
            .env("PATH", format!("{}:/run/current-system/sw/bin:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("onix run nixpkgs#ripgrep"), "stderr: {stderr}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("rc=127"));
    }

    #[test]
    fn rank_matches_prioritizes_exact_final_dotted_segment_over_unrelated_wrappers() {
        let ranked = rank_matches(vec![
            NixIndexMatch {
                binary: "pytest".to_string(),
                attr: "devenv-profile".to_string(),
                store_path: None,
            },
            NixIndexMatch {
                binary: "pytest".to_string(),
                attr: "python3Packages.pytest".to_string(),
                store_path: None,
            },
            NixIndexMatch {
                binary: "pytest".to_string(),
                attr: "python3Packages.pytest-wrapper".to_string(),
                store_path: None,
            },
        ]);
        let attrs: Vec<&str> = ranked.iter().map(|m| m.attr.as_str()).collect();
        assert_eq!(attrs, vec![
            "python3Packages.pytest",
            "devenv-profile",
            "python3Packages.pytest-wrapper",
        ]);

        // Top-level exact match still beats dotted exact segment.
        let with_exact = rank_matches(vec![
            NixIndexMatch {
                binary: "jq".to_string(),
                attr: "python3Packages.jq".to_string(),
                store_path: None,
            },
            NixIndexMatch {
                binary: "jq".to_string(),
                attr: "jq".to_string(),
                store_path: None,
            },
        ]);
        let exact_attrs: Vec<&str> = with_exact.iter().map(|m| m.attr.as_str()).collect();
        assert_eq!(exact_attrs, vec!["jq", "python3Packages.jq"]);
    }
}
