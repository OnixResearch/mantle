#![forbid(unsafe_code)]
//! Integration tests for Ekacache Win #4:
//! - Proc-macro ELF64-LE `ElfDylibIdentity` canonical RUNPATH/RPATH/build-ID masking
//! - Live stderr streaming tee proving Cargo `--json=artifacts` pipelining delivery before child
//!   process exit, plus bounded capture truncation without blocking.

use std::fs;
use std::io::Write;
use std::process::Command;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use crunch_rust_cache_core::procmacro_id::ELF_MAGIC;
use crunch_rust_cache_core::procmacro_id::ELF64_DYN_BYTES;
use crunch_rust_cache_core::procmacro_id::ELF64_EHDR_BYTES;
use crunch_rust_cache_core::procmacro_id::ELF64_SHDR_BYTES;
use crunch_rust_cache_core::procmacro_id::ElfDylibIdPolicy;
use crunch_rust_cache_core::procmacro_id::ElfDylibIdentityKind;
use crunch_rust_cache_core::procmacro_id::compute_elf_dylib_id;
use crunch_rust_cache_core::procmacro_id::compute_elf_dylib_id_with_policy;
use crunch_rustc_wrapper::procmacro_stream::ProcMacroStreamError;
use crunch_rustc_wrapper::procmacro_stream::compute_procmacro_file_id;
use crunch_rustc_wrapper::procmacro_stream::run_command_streaming_tee;

const SHT_NULL: u32 = 0;
const SHT_PROGBITS: u32 = 1;
const SHT_STRTAB: u32 = 3;
const SHT_DYNAMIC: u32 = 6;
const SHT_NOTE: u32 = 7;

const DT_NULL: i64 = 0;
const DT_NEEDED: i64 = 1;
const DT_SONAME: i64 = 14;
const DT_RPATH: i64 = 15;
const DT_RUNPATH: i64 = 29;
const NT_GNU_BUILD_ID: u32 = 3;

struct SyntheticDylibConfig<'a> {
    needed: &'a [u8],
    soname: &'a [u8],
    runpath: &'a [u8],
    runpath_slot_len: usize,
    rpath: &'a [u8],
    rpath_slot_len: usize,
    text: &'a [u8],
    build_id: &'a [u8],
}

fn push_shdr(
    buf: &mut Vec<u8>,
    sh_name: u32,
    sh_type: u32,
    sh_offset: u64,
    sh_size: u64,
    sh_link: u32,
    sh_addralign: u64,
    sh_entsize: u64,
) {
    buf.extend_from_slice(&sh_name.to_le_bytes());
    buf.extend_from_slice(&sh_type.to_le_bytes());
    buf.extend_from_slice(&0u64.to_le_bytes()); // sh_flags
    buf.extend_from_slice(&0u64.to_le_bytes()); // sh_addr
    buf.extend_from_slice(&sh_offset.to_le_bytes());
    buf.extend_from_slice(&sh_size.to_le_bytes());
    buf.extend_from_slice(&sh_link.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes()); // sh_info
    buf.extend_from_slice(&sh_addralign.to_le_bytes());
    buf.extend_from_slice(&sh_entsize.to_le_bytes());
}

fn build_synthetic_elf64_le_dylib(cfg: &SyntheticDylibConfig<'_>) -> Vec<u8> {
    let mut shstrtab = vec![0u8];
    let name_shstrtab = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".shstrtab\0");
    let name_dynstr = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".dynstr\0");
    let name_dynamic = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".dynamic\0");
    let name_text = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".text\0");
    let name_note = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".note.gnu.build-id\0");

    let mut dynstr = vec![0u8];
    let off_needed = dynstr.len() as u64;
    dynstr.extend_from_slice(cfg.needed);
    dynstr.push(0);

    let off_runpath = dynstr.len() as u64;
    assert!(cfg.runpath.len() < cfg.runpath_slot_len);
    dynstr.extend_from_slice(cfg.runpath);
    dynstr.resize(off_runpath as usize + cfg.runpath_slot_len, 0);

    let off_rpath = dynstr.len() as u64;
    assert!(cfg.rpath.len() < cfg.rpath_slot_len);
    dynstr.extend_from_slice(cfg.rpath);
    dynstr.resize(off_rpath as usize + cfg.rpath_slot_len, 0);

    let off_soname = dynstr.len() as u64;
    dynstr.extend_from_slice(cfg.soname);
    dynstr.push(0);

    let mut dynamic = Vec::new();
    for (tag, val) in [
        (DT_NEEDED, off_needed),
        (DT_SONAME, off_soname),
        (DT_RPATH, off_rpath),
        (DT_RUNPATH, off_runpath),
        (DT_NULL, 0u64),
    ] {
        dynamic.extend_from_slice(&tag.to_le_bytes());
        dynamic.extend_from_slice(&val.to_le_bytes());
    }

    let note_name = b"GNU\0";
    let mut note = Vec::new();
    note.extend_from_slice(&(note_name.len() as u32).to_le_bytes());
    note.extend_from_slice(&(cfg.build_id.len() as u32).to_le_bytes());
    note.extend_from_slice(&NT_GNU_BUILD_ID.to_le_bytes());
    note.extend_from_slice(note_name);
    note.extend_from_slice(cfg.build_id);
    while !note.len().is_multiple_of(4) {
        note.push(0);
    }

    let mut elf = vec![0u8; ELF64_EHDR_BYTES];
    let shstrtab_off = elf.len() as u64;
    elf.extend_from_slice(&shstrtab);
    let dynstr_off = elf.len() as u64;
    elf.extend_from_slice(&dynstr);
    while !elf.len().is_multiple_of(8) {
        elf.push(0);
    }
    let dynamic_off = elf.len() as u64;
    elf.extend_from_slice(&dynamic);
    let text_off = elf.len() as u64;
    elf.extend_from_slice(cfg.text);
    while !elf.len().is_multiple_of(4) {
        elf.push(0);
    }
    let note_off = elf.len() as u64;
    elf.extend_from_slice(&note);
    while !elf.len().is_multiple_of(8) {
        elf.push(0);
    }

    let shoff = elf.len() as u64;
    push_shdr(&mut elf, 0, SHT_NULL, 0, 0, 0, 0, 0);
    push_shdr(&mut elf, name_shstrtab, SHT_STRTAB, shstrtab_off, shstrtab.len() as u64, 0, 1, 0);
    push_shdr(&mut elf, name_dynstr, SHT_STRTAB, dynstr_off, dynstr.len() as u64, 0, 1, 0);
    push_shdr(
        &mut elf,
        name_dynamic,
        SHT_DYNAMIC,
        dynamic_off,
        dynamic.len() as u64,
        2, // sh_link -> .dynstr
        8,
        ELF64_DYN_BYTES as u64,
    );
    push_shdr(&mut elf, name_text, SHT_PROGBITS, text_off, cfg.text.len() as u64, 0, 16, 0);
    push_shdr(&mut elf, name_note, SHT_NOTE, note_off, note.len() as u64, 0, 4, 0);

    elf[0..4].copy_from_slice(&ELF_MAGIC);
    elf[4] = 2; // ELFCLASS64
    elf[5] = 1; // ELFDATA2LSB
    elf[6] = 1; // EV_CURRENT
    elf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
    elf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
    elf[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
    elf[40..48].copy_from_slice(&shoff.to_le_bytes());
    elf[52..54].copy_from_slice(&(ELF64_EHDR_BYTES as u16).to_le_bytes());
    elf[58..60].copy_from_slice(&(ELF64_SHDR_BYTES as u16).to_le_bytes());
    elf[60..62].copy_from_slice(&6u16.to_le_bytes()); // e_shnum
    elf[62..64].copy_from_slice(&1u16.to_le_bytes()); // e_shstrndx
    elf
}

#[test]
fn elf_dylib_id_is_runpath_rpath_and_build_id_invariant_across_lengths_and_sensitive_to_code_and_needed() {
    let base_elf = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        needed: b"libc.so.6",
        soname: b"libserde_derive-1234abcd.so",
        runpath: b"/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-serde/lib",
        runpath_slot_len: 80,
        rpath: b"/mantle/store/rpath-1111/lib",
        rpath_slot_len: 64,
        text: b"\x55\x48\x89\xe5\x48\x83\xec\x10\xc9\xc3",
        build_id: &[0x1a; 20],
    });
    let same_len_runpath = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        needed: b"libc.so.6",
        soname: b"libserde_derive-1234abcd.so",
        runpath: b"/mantle/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-serde/lib",
        runpath_slot_len: 80,
        rpath: b"/mantle/store/rpath-2222/lib",
        rpath_slot_len: 64,
        text: b"\x55\x48\x89\xe5\x48\x83\xec\x10\xc9\xc3",
        build_id: &[0x2b; 20],
    });
    let shorter_padded_runpath = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        needed: b"libc.so.6",
        soname: b"libserde_derive-1234abcd.so",
        runpath: b"/mantle/store/bb/lib",
        runpath_slot_len: 80,
        rpath: b"/mantle/store/short/lib",
        rpath_slot_len: 64,
        text: b"\x55\x48\x89\xe5\x48\x83\xec\x10\xc9\xc3",
        build_id: &[0x3c; 20],
    });
    let mutated_text = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        needed: b"libc.so.6",
        soname: b"libserde_derive-1234abcd.so",
        runpath: b"/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-serde/lib",
        runpath_slot_len: 80,
        rpath: b"/mantle/store/rpath-1111/lib",
        rpath_slot_len: 64,
        text: b"\x55\x48\x89\xe5\x48\x83\xec\x10\xc9\x90", // 1-byte change in .text
        build_id: &[0x1a; 20],
    });
    let mutated_needed = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        needed: b"libm.so.6", // DT_NEEDED changed
        soname: b"libserde_derive-1234abcd.so",
        runpath: b"/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-serde/lib",
        runpath_slot_len: 80,
        rpath: b"/mantle/store/rpath-1111/lib",
        rpath_slot_len: 64,
        text: b"\x55\x48\x89\xe5\x48\x83\xec\x10\xc9\xc3",
        build_id: &[0x1a; 20],
    });
    let mutated_soname = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        needed: b"libc.so.6",
        soname: b"libserde_derive-9999ffff.so",
        runpath: b"/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-serde/lib",
        runpath_slot_len: 80,
        rpath: b"/mantle/store/rpath-1111/lib",
        rpath_slot_len: 64,
        text: b"\x55\x48\x89\xe5\x48\x83\xec\x10\xc9\xc3",
        build_id: &[0x1a; 20],
    });

    assert_ne!(base_elf, same_len_runpath);
    assert_ne!(base_elf, shorter_padded_runpath);

    let id_base = compute_elf_dylib_id(&base_elf);
    let id_same_len = compute_elf_dylib_id(&same_len_runpath);
    let id_shorter = compute_elf_dylib_id(&shorter_padded_runpath);

    assert_eq!(id_base.kind, ElfDylibIdentityKind::Elf64LeCanonical);
    assert!(id_base.masked_runpath_bytes > 0);
    assert!(id_base.masked_rpath_bytes > 0);
    assert_eq!(id_base.masked_build_id_bytes, 20);
    assert_eq!(id_base.digest_hex, id_same_len.digest_hex);
    assert_eq!(id_base.digest_hex, id_shorter.digest_hex);
    assert_eq!(id_base, id_same_len);
    assert_eq!(id_base, id_shorter);

    let id_text = compute_elf_dylib_id(&mutated_text);
    let id_needed = compute_elf_dylib_id(&mutated_needed);
    let id_soname = compute_elf_dylib_id(&mutated_soname);
    assert_ne!(id_base.digest_hex, id_text.digest_hex);
    assert_ne!(id_base.digest_hex, id_needed.digest_hex);
    assert_ne!(id_base.digest_hex, id_soname.digest_hex);

    // Policy toggle: when strip_gnu_build_id == false, differing build IDs change digest.
    let keep_build_id = ElfDylibIdPolicy {
        strip_gnu_build_id: false,
        ..ElfDylibIdPolicy::default()
    };
    let id_keep_base = compute_elf_dylib_id_with_policy(&base_elf, &keep_build_id);
    let id_keep_other = compute_elf_dylib_id_with_policy(&same_len_runpath, &keep_build_id);
    assert_eq!(id_keep_base.masked_build_id_bytes, 0);
    assert_ne!(id_keep_base.digest_hex, id_keep_other.digest_hex);

    // Exercise file wrapper API end-to-end with bounded read check.
    let dir = tempfile::tempdir().expect("tempdir");
    let path_a = dir.path().join("libserde_derive-a.so");
    let path_b = dir.path().join("libserde_derive-b.so");
    fs::write(&path_a, &base_elf).expect("write a");
    fs::write(&path_b, &shorter_padded_runpath).expect("write b");

    let file_id_a = compute_procmacro_file_id(&path_a, &ElfDylibIdPolicy::default(), 1024 * 1024).expect("file id a");
    let file_id_b = compute_procmacro_file_id(&path_b, &ElfDylibIdPolicy::default(), 1024 * 1024).expect("file id b");
    assert_eq!(file_id_a, id_base);
    assert_eq!(file_id_a, file_id_b);

    let bound_err = compute_procmacro_file_id(&path_a, &ElfDylibIdPolicy::default(), 16).unwrap_err();
    assert!(matches!(bound_err, ProcMacroStreamError::FileTooLarge { .. }));
}

#[test]
fn elf_dylib_id_falls_back_cleanly_on_truncated_corrupt_and_non_elf_bytes() {
    let valid = build_synthetic_elf64_le_dylib(&SyntheticDylibConfig {
        needed: b"libc.so.6",
        soname: b"libfoo.so",
        runpath: b"/mantle/store/aaaa/lib",
        runpath_slot_len: 48,
        rpath: b"/mantle/store/rpath/lib",
        rpath_slot_len: 40,
        text: b"\xc3",
        build_id: &[0x55; 20],
    });

    let mut bad_shnum = valid.clone();
    bad_shnum[60..62].copy_from_slice(&500u16.to_le_bytes());

    let mut bad_e_ehsize = valid.clone();
    bad_e_ehsize[52..54].copy_from_slice(&32u16.to_le_bytes());

    let mut big_endian = valid.clone();
    big_endian[5] = 2; // ELFDATA2MSB

    let corrupt_inputs: &[&[u8]] = &[
        b"",
        b"\x7fEL",
        b"\x7fELF\x02\x01\x01",
        b"plain text file instead of shared object",
        &valid[..64],
        &valid[..valid.len() / 2],
        &valid[..valid.len() - 1],
        &bad_shnum,
        &bad_e_ehsize,
        &big_endian,
    ];

    for input in corrupt_inputs {
        let expected_raw = blake3::hash(input).to_hex().to_string();
        let identity = compute_elf_dylib_id(input);
        assert_eq!(identity.kind, ElfDylibIdentityKind::RawFallback(expected_raw.clone()));
        assert_eq!(identity.digest_hex, expected_raw);
        assert_eq!(identity.masked_runpath_bytes, 0);
        assert_eq!(identity.masked_rpath_bytes, 0);
        assert_eq!(identity.masked_build_id_bytes, 0);
    }
}

struct ObservedStderrState {
    bytes: Vec<u8>,
    flush_count: usize,
    artifact_seen_at: Option<Instant>,
    needle: Vec<u8>,
}

struct LiveArtifactObserverSink {
    state: Arc<Mutex<ObservedStderrState>>,
}

impl Write for LiveArtifactObserverSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut guard = self.state.lock().expect("lock observer");
        guard.bytes.extend_from_slice(buf);
        if guard.artifact_seen_at.is_none()
            && guard.bytes.windows(guard.needle.len()).any(|window| window == guard.needle.as_slice())
        {
            guard.artifact_seen_at = Some(Instant::now());
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let mut guard = self.state.lock().expect("lock observer");
        guard.flush_count += 1;
        Ok(())
    }
}

#[test]
fn live_stderr_streaming_delivers_cargo_artifact_json_before_child_exits() {
    let artifact_json =
        r#"{"$message_type":"artifact","emit":"metadata","artifact":"target/debug/deps/libdemo.rmeta"}"#;
    let final_line = r#"{"$message_type":"artifact","emit":"link","artifact":"target/debug/deps/libdemo.rlib"}"#;
    let expected_stderr = format!("{artifact_json}\n{final_line}\n");

    let observer_state = Arc::new(Mutex::new(ObservedStderrState {
        bytes: Vec::new(),
        flush_count: 0,
        artifact_seen_at: None,
        needle: format!("{artifact_json}\n").into_bytes(),
    }));

    let mut stdout_sink = Vec::new();
    let mut stderr_sink = LiveArtifactObserverSink {
        state: Arc::clone(&observer_state),
    };

    let script = format!("printf '%s\\n' '{artifact_json}' >&2; sleep 0.25; printf '%s\\n' '{final_line}' >&2");
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(script);

    let output = run_command_streaming_tee(&mut cmd, &mut stdout_sink, &mut stderr_sink, 64 * 1024)
        .expect("streaming execution");
    let finished_at = Instant::now();

    assert!(output.status.success());
    assert_eq!(output.stderr_captured, expected_stderr.as_bytes());
    assert_eq!(output.stderr_total_bytes, expected_stderr.len() as u64);
    assert!(!output.stderr_truncated);
    assert!(stdout_sink.is_empty());

    let guard = observer_state.lock().expect("lock observer");
    assert_eq!(guard.bytes, expected_stderr.as_bytes());
    assert!(guard.flush_count >= 1, "live stderr sink must be flushed per chunk");

    let artifact_seen_at = guard.artifact_seen_at.expect("live stderr sink must observe artifact JSON line");
    let lead_time_before_exit = finished_at.saturating_duration_since(artifact_seen_at);
    assert!(
        lead_time_before_exit >= Duration::from_millis(120),
        "expected Cargo artifact JSON to arrive well before child exit (250ms sleep), observed lead time {lead_time_before_exit:?}",
    );
    let first_chunk_ms =
        output.first_stderr_chunk_elapsed_ms.expect("first_stderr_chunk_elapsed_ms should be recorded");
    assert!(
        first_chunk_ms < 220,
        "expected first stderr chunk before 250ms sleep finished, got {first_chunk_ms}ms",
    );
}

#[test]
fn bounded_capture_truncates_cleanly_while_streaming_all_bytes_to_live_sink() {
    // Emit 32 KiB (64 iterations * 512 bytes) to stderr — > 8 KiB chunk size
    // and far larger than max_capture_bytes (1024).
    let max_capture_bytes = 1_024usize;
    let expected_total_bytes = 32_768u64;

    let script = concat!(
        "s='0123456789abcdef0123456789abcdef';",
        "s=\"$s$s$s$s\";",
        "s=\"$s$s$s$s\";",
        "i=0;",
        "while [ $i -lt 64 ]; do printf '%s' \"$s\" >&2; i=$((i + 1)); done"
    );
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(script);

    let mut stdout_sink = Vec::new();
    let mut stderr_sink = Vec::new();
    let output = run_command_streaming_tee(&mut cmd, &mut stdout_sink, &mut stderr_sink, max_capture_bytes)
        .expect("streaming truncation run");

    assert!(output.status.success());
    assert_eq!(stderr_sink.len() as u64, expected_total_bytes);
    assert_eq!(output.stderr_total_bytes, expected_total_bytes);
    assert_eq!(output.stderr_captured.len(), max_capture_bytes);
    assert_eq!(output.stderr_captured.as_slice(), &stderr_sink[..max_capture_bytes]);
    assert!(output.stderr_truncated);
    assert!(!output.stdout_truncated);
    assert_eq!(output.stdout_total_bytes, 0);
    assert!(output.first_stderr_chunk_elapsed_ms.is_some());
}
