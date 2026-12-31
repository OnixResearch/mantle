#![forbid(unsafe_code)]
//! Real compiler & subprocess E2E gates:
//! 1. Real `rustc` proc-macro `.so` RUNPATH invariance & code-change sensitivity.
//! 2. Real `rustc --error-format=json` live streaming stderr tee via
//!    `run_command_streaming_tee_with_config`.
//! 3. Real `mantle-gocache-prog` subprocess integration (live `GOCACHEPROG=... go build` when `go`
//!    is installed on `PATH`, or deterministic Go 1.24 wire transcript against the real binary when
//!    `go` is absent).

use std::env;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;

use crunch_rust_cache_core::gocache::GOCACHEPROG_HANDSHAKE_JSON;
use crunch_rust_cache_core::gocache::ProgResponse;
use crunch_rust_cache_core::gocache::compute_output_sha256;
use crunch_rust_cache_core::gocache::encode_go_id_b64;
use crunch_rust_cache_core::procmacro_id::ElfDylibIdPolicy;
use crunch_rust_cache_core::procmacro_id::ElfDylibIdentityKind;
use crunch_rustc_wrapper::procmacro_stream::StreamTeeConfig;
use crunch_rustc_wrapper::procmacro_stream::compute_procmacro_file_id;
use crunch_rustc_wrapper::procmacro_stream::run_command_streaming_tee_with_config;
use data_encoding::BASE64;

const MAX_PROCMACRO_SO_BYTES: u64 = 64 * 1024 * 1024;
const SHORT_RPATH: &str = "/mantle/store/short/lib";
const LONG_RPATH: &str = "/mantle/store/very-long-store-hash-prefix-0123456789abcdef0123456789/lib";

fn find_on_path(binary: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn compile_real_procmacro(rustc: &Path, work_dir: &Path, source: &str, rpath: &str) -> PathBuf {
    let src_path = work_dir.join("lib.rs");
    let out_path = work_dir.join("libpm_gate.so");
    fs::write(&src_path, source).expect("write proc-macro lib.rs");

    let output = Command::new(rustc)
        .current_dir(work_dir)
        .arg("--crate-name")
        .arg("pm_gate")
        .arg("--crate-type")
        .arg("proc-macro")
        .arg("--edition")
        .arg("2021")
        .arg("-C")
        .arg("metadata=real-gate-v1")
        .arg("-C")
        .arg(format!("link-arg=-Wl,-rpath,{rpath}"))
        .arg(format!("--remap-path-prefix={}=/mantle/src", work_dir.display()))
        .arg("-o")
        .arg(&out_path)
        .arg(&src_path)
        .output()
        .expect("spawn real rustc for proc-macro");

    assert!(
        output.status.success(),
        "real rustc proc-macro compile failed (status={:?}):\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(out_path.is_file(), "expected rustc to emit {}", out_path.display());
    out_path
}

#[test]
fn real_rustc_procmacro_so_runpath_invariance_and_code_change_sensitivity() {
    let rustc = find_on_path("rustc").expect("real `rustc` must be available on PATH");

    let dir_a = tempfile::tempdir().expect("tempdir A");
    let dir_b = tempfile::tempdir().expect("tempdir B");
    let dir_c = tempfile::tempdir().expect("tempdir C");

    let src_identity = r#"extern crate proc_macro;
use proc_macro::TokenStream;

#[proc_macro]
pub fn identity(input: TokenStream) -> TokenStream {
    input
}
"#;
    let src_modified = r#"extern crate proc_macro;
use proc_macro::TokenStream;

#[proc_macro]
pub fn identity(_: TokenStream) -> TokenStream {
    TokenStream::new()
}
"#;

    let so_a = compile_real_procmacro(&rustc, dir_a.path(), src_identity, SHORT_RPATH);
    let so_b = compile_real_procmacro(&rustc, dir_b.path(), src_identity, LONG_RPATH);
    let so_c = compile_real_procmacro(&rustc, dir_c.path(), src_modified, SHORT_RPATH);

    let raw_a = fs::read(&so_a).expect("read build A .so");
    let raw_b = fs::read(&so_b).expect("read build B .so");
    let raw_hash_a = blake3::hash(&raw_a).to_hex().to_string();
    let raw_hash_b = blake3::hash(&raw_b).to_hex().to_string();

    assert_ne!(raw_a, raw_b, "real rustc .so bytes must differ between short and long rpaths");
    assert_ne!(raw_hash_a, raw_hash_b, "raw BLAKE3 digests must differ between short and long rpaths");

    let policy = ElfDylibIdPolicy::default();
    let id_a = compute_procmacro_file_id(&so_a, &policy, MAX_PROCMACRO_SO_BYTES).expect("canonical id A");
    let id_b = compute_procmacro_file_id(&so_b, &policy, MAX_PROCMACRO_SO_BYTES).expect("canonical id B");
    let id_c = compute_procmacro_file_id(&so_c, &policy, MAX_PROCMACRO_SO_BYTES).expect("canonical id C");

    println!(
        "real_rustc_procmacro proof:\n  build_a: bytes={} raw_blake3={} canonical={} masked_runpath={}\n  build_b: bytes={} raw_blake3={} canonical={} masked_runpath={}\n  build_c: canonical={} masked_runpath={}",
        raw_a.len(),
        raw_hash_a,
        id_a.digest_hex,
        id_a.masked_runpath_bytes,
        raw_b.len(),
        raw_hash_b,
        id_b.digest_hex,
        id_b.masked_runpath_bytes,
        id_c.digest_hex,
        id_c.masked_runpath_bytes,
    );

    assert_eq!(id_a.kind, ElfDylibIdentityKind::Elf64LeCanonical);
    assert_eq!(id_b.kind, ElfDylibIdentityKind::Elf64LeCanonical);
    assert_eq!(id_c.kind, ElfDylibIdentityKind::Elf64LeCanonical);
    assert!(id_a.masked_runpath_bytes > 0, "Build A must mask DT_RUNPATH");
    assert!(
        id_b.masked_runpath_bytes > id_a.masked_runpath_bytes,
        "Build B longer DT_RUNPATH must mask strictly more bytes ({} vs {})",
        id_b.masked_runpath_bytes,
        id_a.masked_runpath_bytes
    );
    assert_eq!(
        id_a.digest_hex, id_b.digest_hex,
        "canonical ElfDylibIdentity must be invariant across unpadded differing-length DT_RUNPATH"
    );
    assert_ne!(
        id_c.digest_hex, id_a.digest_hex,
        "changing proc-macro code body MUST change canonical ElfDylibIdentity"
    );
}

#[test]
fn real_rustc_live_json_stderr_streaming_tee() {
    let rustc = find_on_path("rustc").expect("real `rustc` must be available on PATH");
    let dir = tempfile::tempdir().expect("tempdir");
    let src_path = dir.path().join("warn_crate.rs");
    let out_path = dir.path().join("libwarn_crate.rlib");

    fs::write(
        &src_path,
        r#"fn unused_helper_alpha() -> usize {
    let unused_var_one = 1usize;
    let unused_var_two = 2usize;
    42
}

pub fn exported_fn() -> usize {
    let unused_local = 99usize;
    7
}
"#,
    )
    .expect("write warn_crate.rs");

    let mut cmd = Command::new(&rustc);
    cmd.current_dir(dir.path())
        .arg("--crate-name")
        .arg("warn_crate")
        .arg("--crate-type")
        .arg("lib")
        .arg("--edition")
        .arg("2021")
        .arg("--error-format=json")
        .arg("-o")
        .arg(&out_path)
        .arg(&src_path);

    let mut live_stdout = Vec::new();
    let mut live_stderr = Vec::new();
    let config = StreamTeeConfig {
        max_stdout_capture_bytes: 64 * 1024,
        max_stderr_capture_bytes: 64 * 1024,
        timeout: Some(Duration::from_secs(30)),
        preserve_complete_lines: true,
        ..StreamTeeConfig::default()
    };

    let output = run_command_streaming_tee_with_config(&mut cmd, &mut live_stdout, &mut live_stderr, config)
        .expect("run real rustc through streaming tee");

    assert!(output.status.success(), "warning-only rustc compile should succeed");
    assert!(!output.did_timeout);
    assert!(output.first_stderr_chunk_elapsed_ms.is_some());
    assert!(!live_stderr.is_empty(), "live stderr sink must receive JSON diagnostic lines");
    assert!(!output.stderr_captured.is_empty(), "stderr_captured must record JSON lines");
    assert_eq!(live_stderr, output.stderr_captured);

    let captured_text = String::from_utf8(output.stderr_captured.clone()).expect("valid utf-8 JSON stderr");
    let mut diagnostic_count = 0usize;
    for line in captured_text.lines() {
        assert!(!line.is_empty());
        let parsed: serde_json::Value =
            serde_json::from_str(line).unwrap_or_else(|err| panic!("invalid JSON diagnostic line `{line}`: {err}"));
        assert!(parsed.is_object(), "each rustc JSON diagnostic line must be a JSON object");
        if parsed.get("$message_type").and_then(serde_json::Value::as_str) == Some("diagnostic") {
            diagnostic_count += 1;
        }
    }
    assert!(diagnostic_count >= 2, "expected >= 2 real rustc JSON diagnostic lines, got {diagnostic_count}");

    // Also verify line-boundary-safe truncation preserves valid JSON per captured line
    // while streaming 100% of JSON lines to the live sink.
    let mut cmd_trunc = Command::new(&rustc);
    cmd_trunc
        .current_dir(dir.path())
        .arg("--crate-name")
        .arg("warn_crate")
        .arg("--crate-type")
        .arg("lib")
        .arg("--edition")
        .arg("2021")
        .arg("--error-format=json")
        .arg("-o")
        .arg(dir.path().join("libwarn_crate_trunc.rlib"))
        .arg(&src_path);

    let mut live_stdout_trunc = Vec::new();
    let mut live_stderr_trunc = Vec::new();
    let trunc_limit = (live_stderr.len() / 2).max(1);
    let trunc_output = run_command_streaming_tee_with_config(
        &mut cmd_trunc,
        &mut live_stdout_trunc,
        &mut live_stderr_trunc,
        StreamTeeConfig {
            max_stdout_capture_bytes: 64 * 1024,
            max_stderr_capture_bytes: trunc_limit,
            timeout: Some(Duration::from_secs(30)),
            preserve_complete_lines: true,
            ..StreamTeeConfig::default()
        },
    )
    .expect("run real rustc with bounded stderr capture");

    assert!(trunc_output.status.success());
    assert!(trunc_output.stderr_truncated);
    assert_eq!(live_stderr_trunc.len() as u64, trunc_output.stderr_total_bytes);
    let trunc_text = String::from_utf8(trunc_output.stderr_captured).expect("valid utf-8 truncated capture");
    for line in trunc_text.lines() {
        let parsed: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|err| panic!("truncated stderr_captured emitted broken JSON line `{line}`: {err}"));
        assert!(parsed.is_object());
    }
}

#[test]
fn real_mantle_gocache_prog_subprocess_integration() {
    let prog_bin = PathBuf::from(env!("CARGO_BIN_EXE_mantle-gocache-prog"));
    assert!(prog_bin.is_file(), "mantle-gocache-prog binary must exist at {}", prog_bin.display());

    let cache_dir = tempfile::tempdir().expect("tempdir for MANTLE_GOCACHE_DIR");

    if let Some(go_bin) = find_on_path("go") {
        let ws = tempfile::tempdir().expect("tempdir for real go build");
        fs::write(ws.path().join("go.mod"), "module example.com/realgate\n\ngo 1.24\n").expect("write go.mod");
        fs::write(
            ws.path().join("main.go"),
            "package main\nimport \"fmt\"\nfunc main() { fmt.Println(\"mantle-gocache-ok\") }\n",
        )
        .expect("write main.go");
        let bin_out = ws.path().join("realgate");

        let mut build_cmd = Command::new(&go_bin);
        build_cmd
            .current_dir(ws.path())
            .arg("build")
            .arg("-o")
            .arg(&bin_out)
            .arg(".")
            .env("GOCACHEPROG", &prog_bin)
            .env("MANTLE_GOCACHE_DIR", cache_dir.path())
            .env("GOCACHE", cache_dir.path())
            .env("GOPATH", ws.path().join(".gopath"))
            .env("HOME", ws.path());
        let output = build_cmd.output().expect("spawn real go build");
        assert!(
            output.status.success(),
            "real go build with GOCACHEPROG failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(bin_out.is_file(), "go build must emit binary");
        println!("ran real `go build` with GOCACHEPROG={}", prog_bin.display());
    } else {
        println!("go binary not on PATH; ran binary transcript");
    }

    // Always exercise the real `mantle-gocache-prog` subprocess directly with a
    // deterministic Go 1.24 JSON-lines protocol transcript as well.
    let action_id = [0x42_u8; 32];
    let payload = b"!<arch>\nreal-subprocess-go-object-payload-v1\x00\xfe";
    let output_id = compute_output_sha256(payload);
    let empty_action_id = [0x77_u8; 32];
    let empty_output_id = compute_output_sha256(b"");

    let action_b64 = encode_go_id_b64(&action_id).expect("encode action id");
    let output_b64 = encode_go_id_b64(&output_id).expect("encode output id");
    let payload_b64 = BASE64.encode(payload);
    let empty_action_b64 = encode_go_id_b64(&empty_action_id).expect("encode empty action id");
    let empty_output_b64 = encode_go_id_b64(&empty_output_id).expect("encode empty output id");

    let transcript = [
        format!(r#"{{"ID":1,"Command":"get","ActionID":"{action_b64}"}}"#),
        format!(
            r#"{{"ID":2,"Command":"put","ActionID":"{action_b64}","OutputID":"{output_b64}","BodySize":{}}}"#,
            payload.len()
        ),
        format!(r#""{payload_b64}""#),
        format!(
            r#"{{"ID":3,"Command":"put","ActionID":"{empty_action_b64}","OutputID":"{empty_output_b64}","BodySize":0}}"#
        ),
        format!(r#"{{"ID":4,"Command":"get","ActionID":"{action_b64}"}}"#),
        format!(r#"{{"ID":5,"Command":"get","ActionID":"{empty_action_b64}"}}"#),
        r#"{"ID":6,"Command":"close"}"#.to_string(),
    ]
    .join("\n")
        + "\n";

    let mut child = Command::new(&prog_bin)
        .env("MANTLE_GOCACHE_DIR", cache_dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mantle-gocache-prog");

    child
        .stdin
        .take()
        .expect("child stdin")
        .write_all(transcript.as_bytes())
        .expect("write Go 1.24 transcript");

    let output = child.wait_with_output().expect("wait for mantle-gocache-prog");
    assert!(
        output.status.success(),
        "mantle-gocache-prog failed (status={:?}): stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout_text = String::from_utf8(output.stdout).expect("valid utf-8 stdout");
    let lines: Vec<&str> = stdout_text.lines().collect();
    assert_eq!(lines.len(), 7, "expected handshake + 6 responses, got: {lines:?}");
    assert_eq!(lines[0], GOCACHEPROG_HANDSHAKE_JSON);

    let r1: ProgResponse = serde_json::from_str(lines[1]).expect("parse r1");
    assert_eq!(r1.id, Some(1));
    assert!(r1.miss);
    assert!(r1.err.is_none());

    let r2: ProgResponse = serde_json::from_str(lines[2]).expect("parse r2");
    assert_eq!(r2.id, Some(2));
    assert!(r2.err.is_none());
    let put_path = r2.disk_path.as_deref().expect("put DiskPath");
    assert_eq!(fs::read(put_path).expect("read put object"), payload);

    let r3: ProgResponse = serde_json::from_str(lines[3]).expect("parse r3");
    assert_eq!(r3.id, Some(3));
    assert!(r3.err.is_none());
    let empty_path = r3.disk_path.as_deref().expect("empty put DiskPath");
    assert_eq!(fs::read(empty_path).expect("read empty put object"), b"");

    let r4: ProgResponse = serde_json::from_str(lines[4]).expect("parse r4");
    assert_eq!(r4.id, Some(4));
    assert!(!r4.miss);
    assert_eq!(r4.output_id.as_deref(), Some(output_b64.as_str()));
    assert_eq!(r4.size, Some(payload.len() as i64));
    assert_eq!(fs::read(r4.disk_path.as_deref().expect("hit DiskPath")).expect("read hit"), payload);

    let r5: ProgResponse = serde_json::from_str(lines[5]).expect("parse r5");
    assert_eq!(r5.id, Some(5));
    assert!(!r5.miss);
    assert_eq!(r5.output_id.as_deref(), Some(empty_output_b64.as_str()));
    assert_eq!(r5.size, Some(0));

    let r6: ProgResponse = serde_json::from_str(lines[6]).expect("parse r6");
    assert_eq!(r6.id, Some(6));
    assert!(r6.err.is_none());
}
