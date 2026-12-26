#![forbid(unsafe_code)]

//! Workspace-wide portability boundary audit for Mantle's `crates/*-core` crates
//! and `mantle-platform` portable abstractions (Cross-OS Determinism Duel #12).
//!
//! Scans every `crates/*-core/src/**/*.rs` production file (excluding comments
//! and `#[cfg(test)]` blocks) for host-OS leaks (`std::os::unix`,
//! `std::os::windows`, `std::os::macos`, `std::os::linux`, `libc::`, `/Users/`,
//! `C:\Users\`), locks exact zero-headroom ceilings, verifies `mantle-platform`
//! exports portable abstractions, and emits a `DUEL_12_JSON:` telemetry line.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use mantle_platform::BinaryFormat;
use mantle_platform::BuildRouteDecision;
use mantle_platform::HostPlatformProfile;
use mantle_platform::ServiceManagerKind;
use mantle_platform::TargetArch;
use mantle_platform::TargetOs;
use mantle_platform::audit_crate_source_tree;
use mantle_platform::detect_host_platform_profile;
use mantle_platform::inspect_binary_header;
use mantle_platform::paths::detect_case_collisions;
use mantle_platform::paths::normalize_portable_rel_path;
use mantle_platform::render_service_manifest;
use mantle_platform::route_build_execution;
use serde::Serialize;

/// Minimum expected number of `crates/*-core` crates in the workspace.
const MIN_PORTABLE_CORE_CRATES: usize = 42;

/// Minimum expected number of `.rs` files under `crates/*-core/src/`.
const MIN_PORTABLE_CORE_FILES: usize = 287;

/// Zero-headroom ceiling on host-OS leaks in `crates/*-core/src/**/*.rs` production code.
const MAX_HOST_OS_LEAKS: usize = 0;

/// Portable leak-scanner modules whose production deny-list tables legitimately contain
/// bare prefix strings (such as `"/Users/"` or `"C:\\Users\\"`) solely to detect and
/// reject host-path leaks in external artifacts or manifests. Even inside these files,
/// any OS-specific API import (`std::os::*`, `libc::`) or concrete host path containing
/// a username after the prefix is still rejected fail-closed.
const DOCUMENTED_LEAK_SCANNER_FILES: &[&str] = &[
    "crunch-rust-cache-core/src/repro_diff.rs",
    "crunch-wasm-component-core/src/unikernel_npkg_seam.rs",
];

const OS_API_LEAK_RULES: &[(&str, &str)] = &[
    ("std_os_unix", concat!("std::os::", "unix")),
    ("std_os_windows", concat!("std::os::", "windows")),
    ("std_os_macos", concat!("std::os::", "macos")),
    ("std_os_linux", concat!("std::os::", "linux")),
    ("libc_direct", concat!("libc", "::")),
];

const USER_PATH_LEAK_RULES: &[(&str, &str)] = &[
    ("macos_users_path", concat!("/Users", "/")),
    ("windows_users_path_escaped", concat!("C:\\\\", "Users\\\\")),
    ("windows_users_path_raw", concat!("C:\\", "Users\\")),
];

#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
struct HostOsLeak {
    crate_name: String,
    rel_file: String,
    line: usize,
    rule: &'static str,
    snippet: String,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
struct DocumentedScannerRef {
    rel_file: String,
    line: usize,
    rule: &'static str,
}

#[derive(Debug, Clone, Serialize)]
struct BoundaryAuditSummary {
    portable_core_crates_scanned: usize,
    portable_core_files_scanned: usize,
    host_os_leak_count: usize,
    clean_core_crates_count: usize,
    documented_leak_detector_prefix_refs: usize,
    mantle_platform_files_scanned: usize,
    mantle_platform_violations: usize,
    platform_abstractions_verified: bool,
    negative_detector_patterns_caught: usize,
    leaks: Vec<HostOsLeak>,
    core_crate_names: Vec<String>,
}

fn workspace_crates_dir() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir.parent().expect("mantle-platform must reside under crates/").to_path_buf()
}

fn collect_sorted_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("failed to read directory {}: {err}", dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    entries.sort();

    for path in entries {
        if path.is_dir() {
            collect_sorted_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn is_bare_prefix_detector_occurrence(code: &str, needle: &str) -> bool {
    let mut search_from = 0;
    let mut found_any = false;
    while let Some(rel_idx) = code[search_from..].find(needle) {
        found_any = true;
        let abs_start = search_from + rel_idx;
        let abs_end = abs_start + needle.len();
        let preceded_by_quote = abs_start > 0 && code.as_bytes()[abs_start - 1] == b'"';
        let followed_by_quote = abs_end < code.len() && code.as_bytes()[abs_end] == b'"';
        if !(preceded_by_quote && followed_by_quote) {
            return false;
        }
        search_from = abs_end;
    }
    found_any
}

fn scan_production_source(
    crate_name: &str,
    rel_file: &str,
    source: &str,
    leaks: &mut Vec<HostOsLeak>,
    scanner_refs: &mut Vec<DocumentedScannerRef>,
) {
    let is_documented_scanner = DOCUMENTED_LEAK_SCANNER_FILES.contains(&rel_file);
    let mut block_comment_depth: usize = 0;
    let mut brace_depth: usize = 0;
    let mut test_scopes: Vec<usize> = Vec::new();
    let mut pending_cfg_test = false;

    for (idx, raw_line) in source.lines().enumerate() {
        let code = strip_comments(raw_line, &mut block_comment_depth);
        let trimmed = code.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Inner `#![cfg(test)]` marks the entire file as test-only.
        if trimmed.starts_with("#![cfg(") && trimmed.contains("test") {
            break;
        }

        if is_cfg_test_attribute(trimmed) {
            pending_cfg_test = true;
        }

        if is_pure_attribute_line(trimmed) {
            continue;
        }

        let pre_depth = brace_depth;
        let (opens, closes) = count_braces_outside_literals(trimmed);
        let post_depth = pre_depth.saturating_add(opens).saturating_sub(closes);

        let in_test_code = pending_cfg_test || !test_scopes.is_empty();
        if !in_test_code {
            for &(rule, needle) in OS_API_LEAK_RULES {
                if trimmed.contains(needle) {
                    leaks.push(HostOsLeak {
                        crate_name: crate_name.to_string(),
                        rel_file: rel_file.to_string(),
                        line: idx + 1,
                        rule,
                        snippet: raw_line.trim().to_string(),
                    });
                }
            }

            for &(rule, needle) in USER_PATH_LEAK_RULES {
                if trimmed.contains(needle) {
                    if is_documented_scanner && is_bare_prefix_detector_occurrence(trimmed, needle) {
                        scanner_refs.push(DocumentedScannerRef {
                            rel_file: rel_file.to_string(),
                            line: idx + 1,
                            rule,
                        });
                    } else {
                        leaks.push(HostOsLeak {
                            crate_name: crate_name.to_string(),
                            rel_file: rel_file.to_string(),
                            line: idx + 1,
                            rule,
                            snippet: raw_line.trim().to_string(),
                        });
                    }
                }
            }
        }

        if pending_cfg_test {
            if post_depth > pre_depth {
                test_scopes.push(pre_depth);
                pending_cfg_test = false;
            } else if trimmed.ends_with(';') || (opens > 0 && post_depth == pre_depth) {
                pending_cfg_test = false;
            }
        }

        brace_depth = post_depth;
        while let Some(&scope_depth) = test_scopes.last() {
            if brace_depth <= scope_depth {
                test_scopes.pop();
            } else {
                break;
            }
        }
    }
}

fn is_cfg_test_attribute(trimmed: &str) -> bool {
    if !trimmed.contains("#[cfg(") {
        return false;
    }
    trimmed.contains("cfg(test)")
        || trimmed.contains("cfg(all(test")
        || trimmed.contains("cfg(any(test")
        || trimmed.contains(", test)")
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

fn verify_mantle_platform_abstractions() -> bool {
    // 1. BinaryFormat header inspection across ELF64, Mach-O64, PE64, WASM, and shebang scripts.
    let mut elf = [0u8; 20];
    elf[0..4].copy_from_slice(b"\x7fELF");
    elf[4] = 2;
    elf[5] = 1;
    elf[18..20].copy_from_slice(&0x3Eu16.to_le_bytes());
    let elf_summary = inspect_binary_header(&elf);
    assert_eq!(elf_summary.format, BinaryFormat::Elf64);
    assert_eq!(elf_summary.arch_hint.as_deref(), Some("x86_64"));

    let mut macho = [0u8; 16];
    macho[0..4].copy_from_slice(&0xFEED_FACFu32.to_le_bytes());
    let macho_summary = inspect_binary_header(&macho);
    assert_eq!(macho_summary.format, BinaryFormat::MachO64);

    let wasm_summary = inspect_binary_header(b"\0asm\x01\x00\x00\x00");
    assert_eq!(wasm_summary.format, BinaryFormat::Wasm);

    let script_summary = inspect_binary_header(b"#!/usr/bin/env nu\n");
    assert_eq!(script_summary.format, BinaryFormat::Script);

    // 2. Portable relative path normalization & cross-OS case-collision detection.
    assert_eq!(normalize_portable_rel_path(r"src\lib\main.rs").expect("valid portable rel path"), "src/lib/main.rs");
    assert!(normalize_portable_rel_path("../escape.rs").is_err());
    assert!(normalize_portable_rel_path("dir/NUL.txt").is_err());
    assert!(normalize_portable_rel_path("/etc/passwd").is_err());

    let collisions = detect_case_collisions(&["src/Foo.rs".to_string(), "src/foo.rs".to_string()]);
    assert_eq!(collisions.len(), 1);

    // 3. Cross-OS platform profile, service rendering, and remote build routing traits.
    let host_profile = detect_host_platform_profile();
    assert!(!host_profile.os.as_str().is_empty());
    assert!(!host_profile.arch.as_str().is_empty());

    let linux_profile = HostPlatformProfile::for_target(TargetOs::Linux, TargetArch::X86_64);
    let darwin_profile = HostPlatformProfile::for_target(TargetOs::MacOs, TargetArch::Aarch64);
    let windows_profile = HostPlatformProfile::for_target(TargetOs::Windows, TargetArch::X86_64);
    assert!(linux_profile.case_sensitive_fs);
    assert!(!darwin_profile.case_sensitive_fs);
    assert!(!windows_profile.case_sensitive_fs);

    let plist =
        render_service_manifest(ServiceManagerKind::LaunchdUser, "mantle-daemon", "/opt/mantle/bin/mantle", &[]);
    assert!(plist.contains("mantle-daemon"));
    let systemd = render_service_manifest(ServiceManagerKind::SystemdUser, "mantle-daemon", "/usr/bin/mantle", &[]);
    assert!(systemd.contains("ExecStart="));
    let win_svc = render_service_manifest(ServiceManagerKind::WindowsService, "mantle-daemon", "mantle.exe", &[]);
    assert!(win_svc.contains("sc.exe"));

    assert_eq!(
        route_build_execution(&darwin_profile, TargetOs::Linux, TargetArch::X86_64, true),
        BuildRouteDecision::RemoteIrohLinuxPeer
    );
    assert_eq!(
        route_build_execution(&windows_profile, TargetOs::Linux, TargetArch::X86_64, false),
        BuildRouteDecision::BlockedNoLinuxPeer
    );
    assert_eq!(
        route_build_execution(&linux_profile, TargetOs::Linux, TargetArch::X86_64, false),
        BuildRouteDecision::LocalNative
    );

    true
}

fn run_negative_leak_battery() -> usize {
    let synthetic_leaky = format!(
        concat!(
            "// Comments mentioning {u} {w} {m} {l} {c} {mac} {win} must be ignored.\n",
            "/* Block comment {u} {c} must be ignored. */\n",
            "pub fn leaky_production_code() {{\n",
            "    let _a = \"{u}\";\n",
            "    let _b = \"{w}\";\n",
            "    let _c = \"{m}\";\n",
            "    let _d = \"{l}\";\n",
            "    let _e = {c}getpid();\n",
            "    let _f = \"{mac}alice/repo\";\n",
            "    let _g = \"{win}bob\\\\repo\";\n",
            "}}\n",
            "#[cfg(test)]\n",
            "mod tests {{\n",
            "    fn ignored_in_tests() {{\n",
            "        let _ = \"{u} {mac}alice {win}bob\";\n",
            "    }}\n",
            "}}\n",
        ),
        u = concat!("std::os::", "unix"),
        w = concat!("std::os::", "windows"),
        m = concat!("std::os::", "macos"),
        l = concat!("std::os::", "linux"),
        c = concat!("libc", "::"),
        mac = concat!("/Users", "/"),
        win = concat!("C:\\\\", "Users\\\\"),
    );

    let mut leaks = Vec::new();
    let mut scanner_refs = Vec::new();
    scan_production_source(
        "synthetic-core",
        "synthetic-core/src/leaky.rs",
        &synthetic_leaky,
        &mut leaks,
        &mut scanner_refs,
    );

    let expected_rules = [
        "std_os_unix",
        "std_os_windows",
        "std_os_macos",
        "std_os_linux",
        "libc_direct",
        "macos_users_path",
        "windows_users_path_escaped",
    ];
    for rule in expected_rules {
        assert!(
            leaks.iter().any(|leak| leak.rule == rule),
            "negative leak detector failed to catch synthetic pattern '{rule}'; got: {leaks:#?}"
        );
    }
    assert_eq!(
        leaks.len(),
        expected_rules.len(),
        "expected exactly 7 synthetic leaks (test block ignored): {leaks:#?}"
    );
    assert!(scanner_refs.is_empty());
    expected_rules.len()
}

#[test]
fn negative_leak_scanner_catches_all_seven_host_os_patterns() {
    let caught = run_negative_leak_battery();
    assert_eq!(caught, 7);
}

#[test]
fn workspace_core_crates_portability_boundary_audit() {
    let crates_dir = workspace_crates_dir();
    let mut core_crates: Vec<(String, PathBuf)> = fs::read_dir(&crates_dir)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", crates_dir.display()))
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if !path.is_dir() {
                return None;
            }
            let name = path.file_name()?.to_str()?.to_string();
            if !name.ends_with("-core") {
                return None;
            }
            let src_dir = path.join("src");
            src_dir.is_dir().then_some((name, src_dir))
        })
        .collect();
    core_crates.sort_by(|a, b| a.0.cmp(&b.0));

    let mut total_files_scanned: usize = 0;
    let mut all_leaks: Vec<HostOsLeak> = Vec::new();
    let mut all_scanner_refs: Vec<DocumentedScannerRef> = Vec::new();
    let mut leaks_per_crate: BTreeMap<String, usize> = BTreeMap::new();

    for (crate_name, src_dir) in &core_crates {
        let mut rs_files = Vec::new();
        collect_sorted_rs_files(src_dir, &mut rs_files);
        total_files_scanned += rs_files.len();

        let before = all_leaks.len();
        for file in &rs_files {
            let rel_path = file.strip_prefix(&crates_dir).unwrap_or(file).to_string_lossy().replace('\\', "/");
            let source =
                fs::read_to_string(file).unwrap_or_else(|err| panic!("failed to read {}: {err}", file.display()));
            scan_production_source(crate_name, &rel_path, &source, &mut all_leaks, &mut all_scanner_refs);
        }
        let crate_leaks = all_leaks.len() - before;
        leaks_per_crate.insert(crate_name.clone(), crate_leaks);
    }

    let clean_core_crates_count = leaks_per_crate.values().filter(|&&count| count == 0).count();

    let platform_src_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let platform_report =
        audit_crate_source_tree(&platform_src_dir).expect("mantle-platform source tree audit must succeed");

    let platform_abstractions_verified = verify_mantle_platform_abstractions();
    let negative_detector_patterns_caught = run_negative_leak_battery();

    let summary = BoundaryAuditSummary {
        portable_core_crates_scanned: core_crates.len(),
        portable_core_files_scanned: total_files_scanned,
        host_os_leak_count: all_leaks.len(),
        clean_core_crates_count,
        documented_leak_detector_prefix_refs: all_scanner_refs.len(),
        mantle_platform_files_scanned: platform_report.files_scanned,
        mantle_platform_violations: platform_report.violations.len(),
        platform_abstractions_verified,
        negative_detector_patterns_caught,
        leaks: all_leaks.clone(),
        core_crate_names: core_crates.iter().map(|(name, _)| name.clone()).collect(),
    };

    let json = serde_json::to_string(&summary).expect("serialize DUEL_12_JSON");
    println!("DUEL_12_JSON:{json}");

    assert!(
        summary.portable_core_crates_scanned >= MIN_PORTABLE_CORE_CRATES,
        "expected >= {MIN_PORTABLE_CORE_CRATES} *-core crates, found {}",
        summary.portable_core_crates_scanned
    );
    assert!(
        summary.portable_core_files_scanned >= MIN_PORTABLE_CORE_FILES,
        "expected >= {MIN_PORTABLE_CORE_FILES} *-core .rs files, found {}",
        summary.portable_core_files_scanned
    );
    assert_eq!(
        summary.host_os_leak_count, MAX_HOST_OS_LEAKS,
        "host-OS leaks found in portable *-core production code (zero-headroom ceiling = {MAX_HOST_OS_LEAKS}): {:#?}",
        all_leaks
    );
    assert_eq!(
        summary.clean_core_crates_count, summary.portable_core_crates_scanned,
        "every scanned *-core crate must be 100% free of host-OS leaks"
    );
    assert!(
        platform_report.passed,
        "mantle-platform/src has portability violations: {:#?}",
        platform_report.violations
    );
    assert!(summary.platform_abstractions_verified);
    assert_eq!(summary.negative_detector_patterns_caught, 7);
}
