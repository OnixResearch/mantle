#![forbid(unsafe_code)]

use std::fs;
use std::time::Instant;

use mantle_platform::canonical_tree::CANONICAL_TREE_DOMAIN;
use mantle_platform::canonical_tree::CanonicalMode;
use mantle_platform::canonical_tree::CanonicalTreeError;
use mantle_platform::canonical_tree::CanonicalTreeOptions;
use mantle_platform::canonical_tree::RawEntryContent;
use mantle_platform::canonical_tree::RawTreeEntry;
use mantle_platform::canonical_tree::RawTreeMetadata;
use mantle_platform::canonical_tree::admit_canonical_tree;
use mantle_platform::canonical_tree::admit_directory_tree;

const HOSTILE_PERMUTATIONS: usize = 500;

/// Deterministic Xorshift64* PRNG so every adversarial permutation seed is
/// reproducible across runs, architectures, and OSes with zero external crates.
struct PermutationRng {
    state: u64,
}

impl PermutationRng {
    const fn from_seed(seed: u64) -> Self {
        Self {
            state: if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed },
        }
    }

    fn next_word(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn range_u64(&mut self, upper_exclusive: u64) -> u64 {
        if upper_exclusive <= 1 {
            return 0;
        }
        self.next_word() % upper_exclusive
    }

    fn shuffle<T>(&mut self, slice: &mut [T]) {
        let len = slice.len();
        if len <= 1 {
            return;
        }
        for i in (1..len).rev() {
            let j = usize::try_from(self.range_u64((i + 1) as u64)).unwrap_or(0);
            slice.swap(i, j);
        }
    }
}

fn lf_to_crlf(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 32);
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' && (i == 0 || bytes[i - 1] != b'\r') {
            out.push(b'\r');
        }
        out.push(b);
    }
    out
}

fn build_realistic_source_tree() -> Vec<RawTreeEntry> {
    let files: &[(&str, &[u8], bool)] = &[
        (
            "Cargo.toml",
            b"[workspace]\nresolver = \"2\"\nmembers = [\n  \"crates/core\",\n  \"crates/cli\",\n]\n",
            false,
        ),
        (
            "Cargo.lock",
            b"# deterministic lockfile\nversion = 4\n\n[[package]]\nname = \"demo-core\"\nversion = \"0.1.0\"\n",
            false,
        ),
        (
            "README.md",
            b"# Cross-OS Determinism Fixture\n\nLinux, macOS, and Windows must hash identically.\n",
            false,
        ),
        (".gitignore", b"target/\n*.swp\n.DS_Store\n", false),
        (
            "config/defaults.ncl",
            b"{\n  schema = \"mantle.config.v1\",\n  hermetic = true,\n  workers = 8,\n}\n",
            false,
        ),
        ("config/schema.json", b"{\n  \"type\": \"object\",\n  \"additionalProperties\": false\n}\n", false),
        (
            "crates/core/Cargo.toml",
            b"[package]\nname = \"demo-core\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            false,
        ),
        ("crates/core/src/lib.rs", b"pub mod eval;\npub mod parser;\npub fn version() -> u32 { 1 }\n", false),
        ("crates/core/src/eval.rs", b"pub fn add(a: i64, b: i64) -> i64 { a.wrapping_add(b) }\n", false),
        ("crates/core/src/parser.rs", b"pub fn parse_ident(s: &str) -> bool { !s.is_empty() }\n", false),
        ("crates/core/src/types/mod.rs", b"pub struct Digest([u8; 32]);\n", false),
        (
            "crates/core/src/types/manifest.rs",
            b"pub const DOMAIN: &str = \"mantle.canonical-tree.v1\";\n",
            false,
        ),
        (
            "crates/cli/Cargo.toml",
            b"[package]\nname = \"demo-cli\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            false,
        ),
        ("crates/cli/src/main.rs", b"fn main() { println!(\"mantle deterministic\"); }\n", false),
        ("crates/cli/src/commands/build.rs", b"pub fn run_build() -> bool { true }\n", false),
        ("crates/cli/src/commands/verify.rs", b"pub fn run_verify() -> bool { true }\n", false),
        ("scripts/check.nu", b"#!/usr/bin/env nu\ndef main [] { print \"ok\" }\n", true),
        ("scripts/release.nu", b"#!/usr/bin/env nu\ndef main [--tag: string] { print $tag }\n", true),
        ("bin/runner", b"\x7FELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00", true),
        ("assets/fixture.bin", b"\x00\x01\x02\x03\r\n\x00\xFF\xFE\x7F\x80mantle-binary-blob\r\n", false),
        (
            "docs/caf\u{00E9}.md",
            b"# Precomposed NFC Unicode\nValid across Linux, macOS, and Windows.\n",
            false,
        ),
        ("docs/\u{65E5}\u{672C}\u{8A9E}.md", b"# NFC CJK Document\nDeterministic UTF-8 path.\n", false),
        ("docs/guide/getting-started.md", b"# Getting Started\n1. Admit tree\n2. Verify digest\n", false),
        ("docs/guide/security.txt", b"Zero ambient filesystem hazards.\n", false),
        ("tests/golden/expected.json", b"{\n  \"status\": \"pass\",\n  \"divergences\": 0\n}\n", false),
    ];

    let mut entries: Vec<RawTreeEntry> = files
        .iter()
        .map(|&(path, bytes, executable)| RawTreeEntry {
            path: path.to_string(),
            content: RawEntryContent::File {
                bytes: bytes.to_vec(),
                executable,
                normalize_crlf: false,
            },
            metadata: RawTreeMetadata::default(),
        })
        .collect();

    // Add valid tree-confined relative symlinks.
    let symlinks = [
        ("bin/current", "runner"),
        ("docs/latest.md", "../README.md"),
        ("crates/core/workspace.toml", "../../Cargo.toml"),
    ];
    for (path, target) in symlinks {
        entries.push(RawTreeEntry {
            path: path.to_string(),
            content: RawEntryContent::Symlink {
                target: target.to_string(),
            },
            metadata: RawTreeMetadata::default(),
        });
    }

    entries
}

fn synthesize_hostile_permutation(base: &[RawTreeEntry], seed: u64) -> Vec<RawTreeEntry> {
    const XATTR_KEYS: &[&str] = &[
        "com.apple.quarantine",
        "com.apple.FinderInfo",
        "com.apple.metadata:_kMDItemUserTags",
        "security.selinux",
        "user.xdg.origin.url",
        "user.ntfs.zone_identifier",
        "system.posix_acl_access",
    ];
    const SIMULATED_OS_MODES_REGULAR: &[u32] = &[
        0o100_644, // Linux default
        0o100_664, // Linux group-writable
        0o100_600, // macOS restrictive
        0o100_666, // Windows / FAT / CIFS
        0o100_444, // Read-only checkout
    ];
    const SIMULATED_OS_MODES_EXEC: &[u32] = &[
        0o100_755, // Linux default exec
        0o100_775, // Linux group exec
        0o100_700, // macOS user exec
        0o100_777, // Windows / WSL mount
        0o100_555, // Read-only store exec
    ];

    let mut rng = PermutationRng::from_seed(seed ^ 0xD1CA_9041_CA17_EE01);
    let mut permuted = base.to_vec();
    rng.shuffle(&mut permuted);

    // 1970-01-01T00:00:00Z through 2099-12-31T23:59:59Z
    const MAX_EPOCH_2099: u64 = 4_102_444_800;

    for entry in &mut permuted {
        let mtime_secs = i64::try_from(rng.range_u64(MAX_EPOCH_2099)).unwrap_or(0);
        let mtime_nanos = u32::try_from(rng.range_u64(1_000_000_000)).unwrap_or(0);
        let ctime_secs = i64::try_from(rng.range_u64(MAX_EPOCH_2099)).unwrap_or(0);
        let ctime_nanos = u32::try_from(rng.range_u64(1_000_000_000)).unwrap_or(0);
        let uid = u32::try_from(rng.range_u64(65_536)).unwrap_or(0);
        let gid = u32::try_from(rng.range_u64(65_536)).unwrap_or(0);

        let xattr_count = usize::try_from(rng.range_u64(5)).unwrap_or(0);
        let mut xattrs = Vec::with_capacity(xattr_count);
        for _ in 0..xattr_count {
            let key_idx = usize::try_from(rng.range_u64(XATTR_KEYS.len() as u64)).unwrap_or(0);
            let payload_len = usize::try_from(4 + rng.range_u64(20)).unwrap_or(4);
            let mut payload = Vec::with_capacity(payload_len);
            for _ in 0..payload_len {
                payload.push((rng.next_word() & 0xFF) as u8);
            }
            xattrs.push((XATTR_KEYS[key_idx].to_string(), payload));
        }

        let raw_mode = match &mut entry.content {
            RawEntryContent::File { bytes, executable, .. } => {
                // Simulate Windows CRLF checkout on half of text manifest files.
                let is_manifest = entry.path.ends_with(".toml")
                    || entry.path.ends_with(".lock")
                    || entry.path.ends_with(".md")
                    || entry.path.ends_with(".ncl")
                    || entry.path.ends_with(".json")
                    || entry.path.ends_with(".txt")
                    || entry.path == ".gitignore";
                if is_manifest && (rng.next_word() & 1) == 1 {
                    *bytes = lf_to_crlf(bytes);
                }
                let table = if *executable {
                    SIMULATED_OS_MODES_EXEC
                } else {
                    SIMULATED_OS_MODES_REGULAR
                };
                let idx = usize::try_from(rng.range_u64(table.len() as u64)).unwrap_or(0);
                table[idx]
            }
            RawEntryContent::Symlink { .. } => 0o120_777,
        };

        entry.metadata = RawTreeMetadata {
            mtime_secs,
            mtime_nanos,
            ctime_secs,
            ctime_nanos,
            uid,
            gid,
            raw_mode,
            xattrs,
        };
    }

    permuted
}

fn simple_file(path: &str) -> RawTreeEntry {
    RawTreeEntry {
        path: path.to_string(),
        content: RawEntryContent::File {
            bytes: b"fixture".to_vec(),
            executable: false,
            normalize_crlf: false,
        },
        metadata: RawTreeMetadata::default(),
    }
}

fn simple_symlink(path: &str, target: &str) -> RawTreeEntry {
    RawTreeEntry {
        path: path.to_string(),
        content: RawEntryContent::Symlink {
            target: target.to_string(),
        },
        metadata: RawTreeMetadata::default(),
    }
}

#[test]
fn cross_os_500_permutation_invariance_and_hazard_battery() {
    let start = Instant::now();
    let opts = CanonicalTreeOptions::with_text_manifest_crlf_normalization();

    // 1. Baseline canonical witness.
    let base_tree = build_realistic_source_tree();
    let baseline = admit_canonical_tree(&base_tree, opts).expect("baseline tree must admit");
    assert_eq!(baseline.domain(), CANONICAL_TREE_DOMAIN);
    assert_eq!(baseline.entry_count(), base_tree.len());
    assert_eq!(baseline.digest_hex().len(), 64);

    // Verify strict UTF-8 lexical ordering of admitted entries.
    for pair in baseline.entries().windows(2) {
        assert!(
            pair[0].path.as_bytes() < pair[1].path.as_bytes(),
            "entries must be strictly UTF-8 lexically sorted: {:?} vs {:?}",
            pair[0].path,
            pair[1].path
        );
    }

    // Verify canonical mode normalization values.
    assert!(
        baseline
            .entries()
            .iter()
            .any(|e| e.mode == CanonicalMode::Executable && e.mode.mode_octal() == 0o755)
    );
    assert!(baseline.entries().iter().any(|e| e.mode == CanonicalMode::Regular && e.mode.mode_octal() == 0o644));
    assert!(baseline.entries().iter().any(|e| e.mode == CanonicalMode::Symlink));

    // 2. 500-Permutation Adversarial Invariance Proof.
    let mut divergences = 0usize;
    let mut total_xattrs_stripped = 0usize;
    let mut total_crlf_files_normalized = 0usize;

    for seed in 0..HOSTILE_PERMUTATIONS {
        let hostile = synthesize_hostile_permutation(&base_tree, (seed as u64) + 1);
        let witness = admit_canonical_tree(&hostile, opts)
            .unwrap_or_else(|err| panic!("hostile permutation seed {seed} failed: {err}"));

        total_xattrs_stripped += witness.stripped_xattr_count();
        total_crlf_files_normalized += witness.crlf_normalized_files();

        if witness.digest() != baseline.digest()
            || witness.canonical_bytes() != baseline.canonical_bytes()
            || witness.entries() != baseline.entries()
        {
            divergences += 1;
        }
    }

    assert_eq!(
        divergences, 0,
        "all {HOSTILE_PERMUTATIONS} hostile permutations must yield the exact same 32-byte digest"
    );
    assert!(total_xattrs_stripped > 0, "hostile permutations must exercise xattr stripping");
    assert!(total_crlf_files_normalized > 0, "hostile permutations must exercise CRLF->LF normalization");

    // 3. Adversarial Cross-OS Hazard Rejection Battery (100% fail-closed).
    let case_collision_cases: Vec<(&str, Vec<RawTreeEntry>)> = vec![
        ("direct_file_case_collision", vec![simple_file("src/Foo.rs"), simple_file("src/foo.rs")]),
        ("nested_dir_case_collision", vec![simple_file("Src/a.rs"), simple_file("src/b.rs")]),
        ("deep_nested_dir_case_collision", vec![
            simple_file("crates/Core/src/a.rs"),
            simple_file("crates/core/src/b.rs"),
        ]),
        ("unicode_nfc_case_collision", vec![
            simple_file("docs/\u{00C9}tat.md"),
            simple_file("docs/\u{00E9}tat.md"),
        ]),
    ];

    let windows_reserved_cases: Vec<&str> = vec![
        "CON",
        "PRN",
        "AUX",
        "NUL",
        "nul.txt",
        "src/COM1.rs",
        "src/com9.tar.gz",
        "src/LPT1.log",
        "src/lpt9",
        "dir/Aux .txt",
    ];

    let trailing_dot_space_cases: Vec<&str> =
        vec!["README.md.", "src/lib.rs ", "dir /file.rs", "dir./file.rs", "a/b/c.."];

    let windows_illegal_and_control_cases: Vec<&str> = vec![
        "src/a:b.rs",
        "src/a<b.rs",
        "src/a>b.rs",
        "src/a\"b.rs",
        "src/a|b.rs",
        "src/a?b.rs",
        "src/a*b.rs",
        "src/bad\x00name.rs",
        "src/bell\x07.rs",
        "src/del\x7F.rs",
    ];

    let nfd_unicode_cases: Vec<&str> = vec![
        "docs/cafe\u{0301}.md",
        "src/u\u{0308}ber.rs",
        "docs/espan\u{0303}a.md",
        "docs/fac\u{0327}ade.md",
        "docs/\u{1112}\u{1161}\u{11AB}.txt",
        "docs/\u{304B}\u{3099}.txt",
    ];

    let path_traversal_and_separator_cases: Vec<&str> = vec![
        "",
        ".",
        "..",
        "./src/lib.rs",
        "src/../secret.rs",
        "/etc/passwd",
        "src/lib.rs/",
        "src//lib.rs",
        "src\\lib.rs",
        "C:/Windows/win.ini",
    ];

    let symlink_escape_cases: Vec<(&str, &str)> = vec![
        ("bin/tool", "/etc/passwd"),
        ("bin/tool", "/usr/bin/env"),
        ("bin/tool", "C:/Windows/System32/cmd.exe"),
        ("bin/tool", "..\\secret"),
        ("top_link", "../outside"),
        ("src/sub/link", "../../../outside"),
        ("bin/empty", ""),
        ("bin/trailing", "../src/"),
    ];

    let duplicate_and_type_conflict_cases: Vec<(&str, Vec<RawTreeEntry>)> = vec![
        ("exact_duplicate_path", vec![simple_file("src/lib.rs"), simple_file("src/lib.rs")]),
        ("file_vs_dir_conflict", vec![simple_file("src/utils"), simple_file("src/utils/mod.rs")]),
        ("case_file_vs_dir_conflict", vec![simple_file("src/Utils"), simple_file("src/utils/mod.rs")]),
    ];

    let mut hazards_tested = 0usize;
    let mut hazards_rejected = 0usize;

    for (label, tree) in &case_collision_cases {
        hazards_tested += 1;
        let res = admit_canonical_tree(tree, opts);
        assert!(
            matches!(res, Err(CanonicalTreeError::CaseCollision { .. })),
            "expected CaseCollision for {label}, got {res:?}"
        );
        hazards_rejected += 1;
    }

    for bad in &windows_reserved_cases {
        hazards_tested += 1;
        let res = admit_canonical_tree(&[simple_file(bad)], opts);
        assert!(
            matches!(res, Err(CanonicalTreeError::WindowsReservedDeviceName { .. })),
            "expected WindowsReservedDeviceName for {bad:?}, got {res:?}"
        );
        hazards_rejected += 1;
    }

    for bad in &trailing_dot_space_cases {
        hazards_tested += 1;
        let res = admit_canonical_tree(&[simple_file(bad)], opts);
        assert!(
            matches!(res, Err(CanonicalTreeError::TrailingDotOrSpace { .. })),
            "expected TrailingDotOrSpace for {bad:?}, got {res:?}"
        );
        hazards_rejected += 1;
    }

    for bad in &windows_illegal_and_control_cases {
        hazards_tested += 1;
        let res = admit_canonical_tree(&[simple_file(bad)], opts);
        assert!(
            matches!(
                res,
                Err(CanonicalTreeError::WindowsIllegalChar { .. } | CanonicalTreeError::ControlCharacter { .. })
            ),
            "expected WindowsIllegalChar/ControlCharacter for {bad:?}, got {res:?}"
        );
        hazards_rejected += 1;
    }

    for bad in &nfd_unicode_cases {
        hazards_tested += 1;
        let res = admit_canonical_tree(&[simple_file(bad)], opts);
        assert!(
            matches!(res, Err(CanonicalTreeError::DecomposedUnicode { .. })),
            "expected DecomposedUnicode for {bad:?}, got {res:?}"
        );
        hazards_rejected += 1;
    }

    for bad in &path_traversal_and_separator_cases {
        hazards_tested += 1;
        let res = admit_canonical_tree(&[simple_file(bad)], opts);
        assert!(res.is_err(), "expected traversal/separator rejection for {bad:?}, got {res:?}");
        hazards_rejected += 1;
    }

    for &(link_path, target) in &symlink_escape_cases {
        hazards_tested += 1;
        let res = admit_canonical_tree(&[simple_symlink(link_path, target)], opts);
        assert!(
            matches!(
                res,
                Err(CanonicalTreeError::SymlinkEscape { .. } | CanonicalTreeError::InvalidSymlinkTarget { .. })
            ),
            "expected SymlinkEscape/InvalidSymlinkTarget for {link_path:?} -> {target:?}, got {res:?}"
        );
        hazards_rejected += 1;
    }

    for (label, tree) in &duplicate_and_type_conflict_cases {
        hazards_tested += 1;
        let res = admit_canonical_tree(tree, opts);
        assert!(
            matches!(res, Err(CanonicalTreeError::DuplicatePath { .. } | CanonicalTreeError::PathTypeConflict { .. })),
            "expected DuplicatePath/PathTypeConflict for {label}, got {res:?}"
        );
        hazards_rejected += 1;
    }

    assert_eq!(hazards_tested, hazards_rejected);

    // 4. Real temp-dir filesystem ingest determinism & fail-closed rejection proof.
    let dir_a = tempfile::tempdir().expect("tempdir A");
    let dir_b = tempfile::tempdir().expect("tempdir B");

    let disk_files: &[(&str, &[u8])] = &[
        ("Cargo.toml", b"[package]\nname = \"live-fs\"\n"),
        ("src/lib.rs", b"pub fn live() -> u32 { 42 }\n"),
        ("src/nested/mod.rs", b"pub const OK: bool = true;\n"),
        ("scripts/run.nu", b"#!/usr/bin/env nu\nprint \"run\"\n"),
        ("docs/caf\u{00E9}.md", b"# Live NFC\n"),
    ];

    // Write dir_a in forward order with LF line endings.
    for &(rel, bytes) in disk_files {
        let p = dir_a.path().join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("create parent A");
        }
        fs::write(&p, bytes).expect("write A");
    }

    // Write dir_b in reverse order with Windows CRLF on manifests.
    for &(rel, bytes) in disk_files.iter().rev() {
        let p = dir_b.path().join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("create parent B");
        }
        let payload = if rel.ends_with(".toml") || rel.ends_with(".md") {
            lf_to_crlf(bytes)
        } else {
            bytes.to_vec()
        };
        fs::write(&p, payload).expect("write B");
    }

    let witness_a = admit_directory_tree(dir_a.path(), opts).expect("admit tempdir A");
    let witness_b = admit_directory_tree(dir_b.path(), opts).expect("admit tempdir B");
    assert_eq!(witness_a.digest(), witness_b.digest());
    assert_eq!(witness_a.canonical_bytes(), witness_b.canonical_bytes());

    // Hostile live temp-dir trees must be rejected fail-closed even on Linux.
    let mut tempdir_fs_hazards_rejected = 0usize;

    let bad_dir_reserved = tempfile::tempdir().expect("tempdir reserved");
    fs::write(bad_dir_reserved.path().join("nul.txt"), b"win-hazard").expect("write nul.txt");
    assert!(matches!(
        admit_directory_tree(bad_dir_reserved.path(), opts),
        Err(CanonicalTreeError::WindowsReservedDeviceName { .. })
    ));
    tempdir_fs_hazards_rejected += 1;

    let bad_dir_case = tempfile::tempdir().expect("tempdir case");
    fs::create_dir_all(bad_dir_case.path().join("Src")).expect("mkdir Src");
    fs::create_dir_all(bad_dir_case.path().join("src")).expect("mkdir src");
    fs::write(bad_dir_case.path().join("Src/a.rs"), b"a").expect("write Src/a.rs");
    fs::write(bad_dir_case.path().join("src/b.rs"), b"b").expect("write src/b.rs");
    assert!(matches!(
        admit_directory_tree(bad_dir_case.path(), opts),
        Err(CanonicalTreeError::CaseCollision { .. })
    ));
    tempdir_fs_hazards_rejected += 1;

    let bad_dir_nfd = tempfile::tempdir().expect("tempdir nfd");
    fs::write(bad_dir_nfd.path().join("cafe\u{0301}.md"), b"decomposed-nfd").expect("write NFD");
    assert!(matches!(
        admit_directory_tree(bad_dir_nfd.path(), opts),
        Err(CanonicalTreeError::DecomposedUnicode { .. })
    ));
    tempdir_fs_hazards_rejected += 1;

    let elapsed_ms = (start.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0;

    let telemetry = serde_json::json!({
        "domain": CANONICAL_TREE_DOMAIN,
        "permutations_tested": HOSTILE_PERMUTATIONS,
        "divergences": divergences,
        "baseline_digest_hex": baseline.digest_hex(),
        "entries_per_tree": baseline.entry_count(),
        "total_xattrs_stripped": total_xattrs_stripped,
        "total_crlf_files_normalized": total_crlf_files_normalized,
        "hazards_tested": hazards_tested,
        "hazards_rejected": hazards_rejected,
        "hazard_rejection_rate_pct": 100.0,
        "hazard_categories": {
            "case_collisions": case_collision_cases.len(),
            "windows_reserved_devices": windows_reserved_cases.len(),
            "trailing_dot_or_space": trailing_dot_space_cases.len(),
            "windows_illegal_and_control": windows_illegal_and_control_cases.len(),
            "nfd_decomposed_unicode": nfd_unicode_cases.len(),
            "path_traversal_and_separators": path_traversal_and_separator_cases.len(),
            "symlink_escapes": symlink_escape_cases.len(),
            "duplicate_and_type_conflicts": duplicate_and_type_conflict_cases.len(),
        },
        "tempdir_fs_ingest_verified": true,
        "tempdir_fs_digest_hex": witness_a.digest_hex(),
        "tempdir_fs_hazards_rejected": tempdir_fs_hazards_rejected,
        "elapsed_ms": elapsed_ms,
    });

    println!("DUEL_7_JSON:{telemetry}");
}

#[test]
fn canonical_digest_is_sensitive_to_every_semantic_mutation() {
    let opts = CanonicalTreeOptions::strict();
    let base = vec![
        RawTreeEntry {
            path: "src/lib.rs".to_string(),
            content: RawEntryContent::File {
                bytes: b"pub fn x() -> u32 { 1 }\n".to_vec(),
                executable: false,
                normalize_crlf: false,
            },
            metadata: RawTreeMetadata::default(),
        },
        RawTreeEntry {
            path: "bin/link".to_string(),
            content: RawEntryContent::Symlink {
                target: "../src/lib.rs".to_string(),
            },
            metadata: RawTreeMetadata::default(),
        },
    ];
    let w_base = admit_canonical_tree(&base, opts).expect("base");

    // 1. Flip executable bit -> digest must change.
    let mut exec_changed = base.clone();
    if let RawEntryContent::File { executable, .. } = &mut exec_changed[0].content {
        *executable = true;
    }
    let w_exec = admit_canonical_tree(&exec_changed, opts).expect("exec changed");
    assert_ne!(w_base.digest(), w_exec.digest());

    // 2. Flip one content byte -> digest must change.
    let mut content_changed = base.clone();
    if let RawEntryContent::File { bytes, .. } = &mut content_changed[0].content {
        bytes[0] = b'P';
    }
    let w_content = admit_canonical_tree(&content_changed, opts).expect("content changed");
    assert_ne!(w_base.digest(), w_content.digest());

    // 3. Change symlink target -> digest must change.
    let mut link_changed = base.clone();
    link_changed[1].content = RawEntryContent::Symlink {
        target: "./../src/lib.rs".to_string(),
    };
    let w_link = admit_canonical_tree(&link_changed, opts).expect("link changed");
    assert_ne!(w_base.digest(), w_link.digest());
}
