//! Static source-tree portability auditor that detects un-`#[cfg(...)]`-gated
//! OS-specific imports, `libc` calls, and Linux-only paths in Rust crates.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::PlatformError;

/// A single un-gated OS-specific construct discovered by [`audit_crate_source_tree`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PortabilityViolation {
    pub file: PathBuf,
    pub line: usize,
    pub rule: &'static str,
    pub snippet: String,
}

/// Result of auditing a Rust source tree for un-gated OS dependencies.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PortabilityAuditReport {
    pub root_dir: PathBuf,
    pub files_scanned: usize,
    pub violations: Vec<PortabilityViolation>,
    pub passed: bool,
}

const AUDIT_RULES: &[(&str, &str)] = &[
    ("std_os_unix", concat!("std::os::", "unix")),
    ("std_os_linux", concat!("std::os::", "linux")),
    ("libc_direct", concat!("libc", "::")),
    ("procfs_path", concat!("\"/proc", "/")),
    ("dev_fuse_path", concat!("\"/dev/", "fuse\"")),
    ("linux_fuse_crate", concat!("fuse_", "backend_rs")),
];

/// Walks every `.rs` file under `src_dir` and flags any un-`#[cfg(...)]`-gated
/// usage of `std::os::unix`, `std::os::linux`, `libc::`, `"/proc/`, `"/dev/fuse"`,
/// or `fuse_backend_rs`.
///
/// Comments, `#[cfg(test)]`-gated test modules, and items or blocks gated by
/// `#[cfg(target_os = ...)]`, `#[cfg(unix)]`, `#[cfg(windows)]`, or inner
/// `#![cfg(...)]` attributes are ignored.
pub fn audit_crate_source_tree(src_dir: &Path) -> Result<PortabilityAuditReport, PlatformError> {
    if !src_dir.is_dir() {
        return Err(PlatformError::io(
            src_dir,
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "source directory does not exist or is not a directory",
            ),
        ));
    }

    let mut rust_files = Vec::new();
    collect_rust_files(src_dir, &mut rust_files)?;
    rust_files.sort();

    let mut violations = Vec::new();
    for file in &rust_files {
        let source = fs::read_to_string(file).map_err(|err| PlatformError::io(file, err))?;
        scan_rust_source(file, &source, &mut violations);
    }

    Ok(PortabilityAuditReport {
        root_dir: src_dir.to_path_buf(),
        files_scanned: rust_files.len(),
        passed: violations.is_empty(),
        violations,
    })
}

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), PlatformError> {
    let entries = fs::read_dir(dir).map_err(|err| PlatformError::io(dir, err))?;
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| PlatformError::io(dir, err))?;
        paths.push(entry.path());
    }
    paths.sort();

    for path in paths {
        if path.is_dir() {
            collect_rust_files(&path, out)?;
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
    Ok(())
}

fn scan_rust_source(file: &Path, source: &str, violations: &mut Vec<PortabilityViolation>) {
    let mut block_comment_depth: usize = 0;
    let mut brace_depth: usize = 0;
    let mut gated_scopes: Vec<usize> = Vec::new();
    let mut pending_cfg_gate = false;
    let mut file_gated = false;

    for (idx, raw_line) in source.lines().enumerate() {
        let code = strip_comments(raw_line, &mut block_comment_depth);
        let trimmed = code.trim();

        if trimmed.is_empty() {
            continue;
        }

        if is_inner_portability_cfg(trimmed) {
            file_gated = true;
            continue;
        }

        let line_has_cfg_gate = is_outer_portability_cfg(trimmed);
        if line_has_cfg_gate {
            pending_cfg_gate = true;
        }

        // Pure attribute lines (e.g. `#[cfg(unix)]`, `#[allow(dead_code)]`) do not
        // consume a pending `#[cfg(...)]` gate; they apply to the following item.
        if is_pure_attribute_line(trimmed) {
            continue;
        }

        let pre_depth = brace_depth;
        let (opens, closes) = count_braces_outside_literals(trimmed);
        let post_depth = pre_depth.saturating_add(opens).saturating_sub(closes);

        let is_gated = file_gated || pending_cfg_gate || !gated_scopes.is_empty();

        if !is_gated {
            for &(rule, needle) in AUDIT_RULES {
                if trimmed.contains(needle) {
                    violations.push(PortabilityViolation {
                        file: file.to_path_buf(),
                        line: idx + 1,
                        rule,
                        snippet: raw_line.trim().to_string(),
                    });
                }
            }
        }

        if pending_cfg_gate {
            if post_depth > pre_depth {
                gated_scopes.push(pre_depth);
                pending_cfg_gate = false;
            } else if trimmed.ends_with(';') || (opens > 0 && post_depth == pre_depth) {
                pending_cfg_gate = false;
            }
        }

        brace_depth = post_depth;
        while let Some(&scope_depth) = gated_scopes.last() {
            if brace_depth <= scope_depth {
                gated_scopes.pop();
            } else {
                break;
            }
        }
    }
}

fn is_inner_portability_cfg(trimmed: &str) -> bool {
    trimmed.starts_with("#![cfg(") && cfg_mentions_gate_keyword(trimmed)
}

fn is_outer_portability_cfg(trimmed: &str) -> bool {
    (trimmed.contains("#[cfg(") || trimmed.contains("#[cfg_attr("))
        && cfg_mentions_gate_keyword(trimmed)
}

fn cfg_mentions_gate_keyword(line: &str) -> bool {
    line.contains("target_os")
        || line.contains("unix")
        || line.contains("windows")
        || line.contains("test")
}

fn is_pure_attribute_line(trimmed: &str) -> bool {
    (trimmed.starts_with("#[") || trimmed.starts_with("#![")) && trimmed.ends_with(']')
}

fn strip_comments(line: &str, block_comment_depth: &mut usize) -> String {
    let bytes = line.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;

    while i < bytes.len() {
        if *block_comment_depth > 0 {
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                *block_comment_depth += 1;
                i += 2;
            } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                *block_comment_depth -= 1;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }

        if in_string {
            out.push(bytes[i]);
            if escaped {
                escaped = false;
            } else if bytes[i] == b'\\' {
                escaped = true;
            } else if bytes[i] == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            break;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            *block_comment_depth += 1;
            i += 2;
            continue;
        }
        if bytes[i] == b'"' {
            in_string = true;
        }
        out.push(bytes[i]);
        i += 1;
    }

    String::from_utf8(out).unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
}

fn count_braces_outside_literals(code: &str) -> (usize, usize) {
    let bytes = code.as_bytes();
    let mut opens = 0usize;
    let mut closes = 0usize;
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        // Skip single-character literals like `'{'` or `'}'` without confusing
        // Rust lifetime tokens such as `'a`.
        if b == b'\'' {
            if i + 2 < bytes.len() && bytes[i + 2] == b'\'' && bytes[i + 1] != b'\\' {
                i += 3;
                continue;
            }
            if i + 3 < bytes.len() && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' {
                i += 4;
                continue;
            }
        }

        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }

        if b == b'{' {
            opens += 1;
        } else if b == b'}' {
            closes += 1;
        }
        i += 1;
    }

    (opens, closes)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn flags_ungated_os_leaks_and_allows_cfg_gated_code() {
        let temp = tempfile::tempdir().unwrap();
        let bad_file = temp.path().join("leaky.rs");
        fs::write(
            &bad_file,
            r#"
// Comments mentioning libc::getpid() and std::os::unix must be ignored.
pub fn leaky_fn() {
    let _ = libc::getpid();
    let _p = "/proc/self/status";
}

#[cfg(target_os = "linux")]
pub fn properly_gated_linux() {
    use std::os::linux::fs::MetadataExt;
    let _ = libc::getpid();
    let _fuse = "/dev/fuse";
}

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[cfg(test)]
mod tests {
    #[test]
    fn test_only_proc() {
        let _ = "/proc/self/exe";
    }
}
"#,
        )
        .unwrap();

        let report = audit_crate_source_tree(temp.path()).unwrap();
        assert_eq!(report.files_scanned, 1);
        assert!(!report.passed);
        assert_eq!(report.violations.len(), 2);
        assert_eq!(report.violations[0].rule, "libc_direct");
        assert_eq!(report.violations[1].rule, "procfs_path");

        let clean_dir = tempfile::tempdir().unwrap();
        fs::write(
            clean_dir.path().join("clean.rs"),
            r#"
#[cfg(target_os = "linux")]
pub fn linux_only() {
    let _ = libc::getpid();
}
"#,
        )
        .unwrap();
        let clean_report = audit_crate_source_tree(clean_dir.path()).unwrap();
        assert_eq!(clean_report.files_scanned, 1);
        assert!(clean_report.passed);
        assert!(clean_report.violations.is_empty());
    }

    #[test]
    fn live_audit_core_crates_have_zero_ungated_os_leaks() {
        let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let workspace_crates = crate_dir.parent().expect("crates/ parent directory");

        for crate_name in ["mantle-platform", "mantle-dice", "mantle-iroh-mesh"] {
            let src_dir = workspace_crates.join(crate_name).join("src");
            let report = audit_crate_source_tree(&src_dir).unwrap();
            assert!(
                report.files_scanned > 0,
                "expected at least one .rs file in {}",
                src_dir.display()
            );
            assert!(
                report.passed,
                "portability violations in {}: {:#?}",
                crate_name, report.violations
            );
        }
    }
}
