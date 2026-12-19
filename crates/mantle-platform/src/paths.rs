//! Portable relative path normalization and cross-OS case-collision detection.

use std::collections::{BTreeMap, BTreeSet};

use crate::PlatformError;

const WINDOWS_RESERVED_DEVICES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Normalizes a relative path into a canonical POSIX-slash form that is safe
/// across Linux, macOS, and Windows filesystems.
///
/// Rejects:
/// - empty paths (or paths that collapse to empty such as `"."`)
/// - NUL bytes (`\0`)
/// - absolute paths (`/...`, `\...`, UNC `\\server\share`)
/// - Windows drive prefixes (`C:/...`, `D:\...`, `C:foo`)
/// - parent directory traversal (`..`)
/// - Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`,
///   `LPT1`..`LPT9`, case-insensitively, including with extensions like `NUL.txt`)
pub fn normalize_portable_rel_path(raw: &str) -> Result<String, PlatformError> {
    if raw.is_empty() {
        return Err(PlatformError::invalid_path(raw, "path must not be empty"));
    }
    if raw.contains('\0') {
        return Err(PlatformError::invalid_path(
            raw,
            "path must not contain NUL bytes",
        ));
    }

    let replaced = raw.replace('\\', "/");

    if replaced.starts_with('/') {
        return Err(PlatformError::invalid_path(
            raw,
            "absolute or UNC paths are not allowed",
        ));
    }

    let bytes = replaced.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(PlatformError::invalid_path(
            raw,
            "Windows drive prefixes are not allowed",
        ));
    }

    let mut components = Vec::new();
    for segment in replaced.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(PlatformError::invalid_path(
                raw,
                "parent directory traversal ('..') is not allowed",
            ));
        }
        if segment.contains(':') {
            return Err(PlatformError::invalid_path(
                raw,
                "colons are not allowed in portable path segments",
            ));
        }
        if is_windows_reserved_device_name(segment) {
            return Err(PlatformError::invalid_path(
                raw,
                format!("segment '{segment}' is a Windows reserved device name"),
            ));
        }
        components.push(segment);
    }

    if components.is_empty() {
        return Err(PlatformError::invalid_path(
            raw,
            "path resolves to empty after collapsing '.' segments",
        ));
    }

    Ok(components.join("/"))
}

fn is_windows_reserved_device_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment).trim_end();
    let upper = stem.to_ascii_uppercase();
    WINDOWS_RESERVED_DEVICES.contains(&upper.as_str())
}

/// Deterministically detects any case-insensitive path collisions (for example
/// `src/Foo.rs` vs `src/foo.rs`) so trees remain consistent across
/// case-sensitive Linux filesystems and case-insensitive macOS/Windows volumes.
///
/// Duplicate identical spellings are ignored; distinct spellings that fold to
/// the same lowercase slash-normalized key are emitted as sorted `(a, b)` pairs.
#[must_use]
pub fn detect_case_collisions(paths: &[String]) -> Vec<(String, String)> {
    let mut folded: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for path in paths {
        let key = path.replace('\\', "/").to_lowercase();
        folded.entry(key).or_default().insert(path.clone());
    }

    let mut collisions = Vec::new();
    for variants in folded.into_values() {
        if variants.len() > 1 {
            let mut iter = variants.into_iter();
            if let Some(first) = iter.next() {
                for other in iter {
                    collisions.push((first.clone(), other));
                }
            }
        }
    }
    collisions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_valid_paths_and_collapses_dots() {
        assert_eq!(
            normalize_portable_rel_path(r"src\platform\.\traits.rs").unwrap(),
            "src/platform/traits.rs"
        );
        assert_eq!(
            normalize_portable_rel_path("./crates//mantle-platform/./Cargo.toml").unwrap(),
            "crates/mantle-platform/Cargo.toml"
        );
        assert_eq!(
            normalize_portable_rel_path("src/console.rs").unwrap(),
            "src/console.rs"
        );
    }

    #[test]
    fn rejects_unsafe_and_non_portable_paths() {
        let bad_cases = [
            "",
            ".",
            "./.",
            "/etc/passwd",
            r"\Windows\System32",
            r"\\server\share\file.txt",
            "C:/Users/alice/file.txt",
            r"D:\work\repo",
            "c:relative.txt",
            "src/../secret.txt",
            "..",
            "src/file\0name.rs",
            "CON",
            "con.txt",
            "src/NUL.tar.gz",
            "dir/aux",
            "dir/PRN.log",
            "dir/com1.bin",
            "dir/LPT9.txt",
            "dir/stream:ads",
        ];

        for raw in bad_cases {
            assert!(
                normalize_portable_rel_path(raw).is_err(),
                "expected error for {raw:?}"
            );
        }
    }

    #[test]
    fn detects_case_collisions_deterministically() {
        let paths = vec![
            "src/foo.rs".to_string(),
            "src/lib.rs".to_string(),
            "src/Foo.rs".to_string(),
            "src/lib.rs".to_string(),
            "README.md".to_string(),
            "readme.MD".to_string(),
        ];

        let collisions = detect_case_collisions(&paths);
        assert_eq!(
            collisions,
            vec![
                ("README.md".to_string(), "readme.MD".to_string()),
                ("src/Foo.rs".to_string(), "src/foo.rs".to_string()),
            ]
        );
    }
}
