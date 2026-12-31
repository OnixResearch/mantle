//! Integration tests for Go 1.24+ `GOCACHEPROG` JSON-lines protocol support
//! in `crunch-rustc-wrapper::gocache`.

use std::fs;
use std::io::Cursor;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use crunch_rust_cache_core::gocache::GOCACHEPROG_HANDSHAKE_JSON;
use crunch_rust_cache_core::gocache::MAX_GOCACHE_ID_BYTES;
use crunch_rust_cache_core::gocache::ProgResponse;
use crunch_rust_cache_core::gocache::encode_go_id_b64;
use crunch_rustc_wrapper::gocache::DiskGoCacheBackend;
use crunch_rustc_wrapper::gocache::FailOpenGoCacheBackend;
use crunch_rustc_wrapper::gocache::GoCacheActionEntry;
use crunch_rustc_wrapper::gocache::GoCacheBackend;
use crunch_rustc_wrapper::gocache::GoCacheError;
use crunch_rustc_wrapper::gocache::GoCacheHit;
use crunch_rustc_wrapper::gocache::GoCacheOutputEntry;
use crunch_rustc_wrapper::gocache::GoCacheSessionConfig;
use crunch_rustc_wrapper::gocache::GoCacheSessionStats;
use crunch_rustc_wrapper::gocache::run_gocache_prog_session;
use data_encoding::BASE64;

fn parse_output_lines(output: &[u8]) -> Vec<String> {
    String::from_utf8(output.to_vec())
        .expect("valid utf-8 stdout")
        .lines()
        .map(ToOwned::to_owned)
        .collect()
}

fn parse_response(line: &str) -> ProgResponse {
    serde_json::from_str(line).unwrap_or_else(|err| panic!("failed to parse ProgResponse `{line}`: {err}"))
}

fn join_lines(lines: &[String]) -> Vec<u8> {
    let mut joined = lines.join("\n");
    joined.push('\n');
    joined.into_bytes()
}

#[test]
fn full_go124_transcript_handshake_get_put_empty_hit_close() {
    let temp = tempfile::tempdir().unwrap();
    let backend = DiskGoCacheBackend::new(temp.path());

    let action_main = [0x11_u8; 32];
    let output_main = [0x22_u8; 32];
    let payload_main = b"!<arch>\n__.PKGDEF compiled go object payload\x00\xff\x01";

    let action_empty = [0x33_u8; 32];
    let output_empty = [0x44_u8; 32];

    let action_main_b64 = encode_go_id_b64(&action_main).unwrap();
    let output_main_b64 = encode_go_id_b64(&output_main).unwrap();
    let payload_main_b64 = BASE64.encode(payload_main);

    let action_empty_b64 = encode_go_id_b64(&action_empty).unwrap();
    let output_empty_b64 = encode_go_id_b64(&output_empty).unwrap();
    let payload_len = payload_main.len();

    // Exact Go 1.24 GOCACHEPROG framing:
    // 1. get (miss)
    // 2. put with BodySize > 0 followed by 2nd JSON base64 string line
    // 3. put with BodySize == 0 (no 2nd line)
    // 4. get (hit on non-empty object)
    // 5. get (hit on 0-byte object)
    // 6. close
    let transcript = join_lines(&[
        format!(r#"{{"ID":1,"Command":"get","ActionID":"{action_main_b64}"}}"#),
        format!(
            r#"{{"ID":2,"Command":"put","ActionID":"{action_main_b64}","OutputID":"{output_main_b64}","BodySize":{payload_len}}}"#
        ),
        format!(r#""{payload_main_b64}""#),
        format!(
            r#"{{"ID":3,"Command":"put","ActionID":"{action_empty_b64}","OutputID":"{output_empty_b64}","BodySize":0}}"#
        ),
        format!(r#"{{"ID":4,"Command":"get","ActionID":"{action_main_b64}"}}"#),
        format!(r#"{{"ID":5,"Command":"get","ActionID":"{action_empty_b64}"}}"#),
        r#"{"ID":6,"Command":"close"}"#.to_string(),
    ]);

    let mut out = Vec::new();
    let stats = run_gocache_prog_session(Cursor::new(transcript), &mut out, &backend, &GoCacheSessionConfig::default())
        .unwrap();

    let lines = parse_output_lines(&out);
    assert_eq!(lines.len(), 7, "expected handshake + 6 responses, got: {lines:?}");

    // 0: Exact handshake line.
    assert_eq!(lines[0], GOCACHEPROG_HANDSHAKE_JSON);

    // 1: Initial get -> miss.
    let r1 = parse_response(&lines[1]);
    assert_eq!(r1.id, 1);
    assert!(r1.miss);
    assert!(r1.err.is_none());
    assert!(r1.disk_path.is_none());

    // 2: Put non-empty object -> DiskPath with exact bytes and 0o600 permissions.
    let r2 = parse_response(&lines[2]);
    assert_eq!(r2.id, 2);
    assert!(r2.err.is_none());
    assert!(!r2.miss);
    let put_path = r2.disk_path.as_deref().expect("put must return DiskPath");
    assert_eq!(fs::read(put_path).unwrap(), payload_main);
    #[cfg(unix)]
    {
        let mode = fs::metadata(put_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // 3: Put 0-byte empty object -> DiskPath with 0 bytes.
    let r3 = parse_response(&lines[3]);
    assert_eq!(r3.id, 3);
    assert!(r3.err.is_none());
    let empty_path = r3.disk_path.as_deref().expect("empty put must return DiskPath");
    assert_eq!(fs::read(empty_path).unwrap(), b"");

    // 4: Get hit on non-empty object -> OutputID, Size, RFC3339 Time, DiskPath.
    let r4 = parse_response(&lines[4]);
    assert_eq!(r4.id, 4);
    assert!(!r4.miss);
    assert!(r4.err.is_none());
    assert_eq!(r4.output_id.as_deref(), Some(output_main_b64.as_str()));
    assert_eq!(r4.size, Some(payload_main.len() as i64));
    assert!(r4.time.as_deref().is_some_and(|ts| ts.ends_with('Z') && ts.contains('T')));
    let hit_path = r4.disk_path.as_deref().expect("hit must return DiskPath");
    assert_eq!(fs::read(hit_path).unwrap(), payload_main);

    // 5: Get hit on 0-byte object.
    let r5 = parse_response(&lines[5]);
    assert_eq!(r5.id, 5);
    assert!(!r5.miss);
    assert!(r5.err.is_none());
    assert_eq!(r5.output_id.as_deref(), Some(output_empty_b64.as_str()));
    assert_eq!(r5.size, Some(0));
    let empty_hit_path = r5.disk_path.as_deref().expect("empty hit must return DiskPath");
    assert_eq!(fs::read(empty_hit_path).unwrap(), b"");

    // 6: Close ack.
    let r6 = parse_response(&lines[6]);
    assert_eq!(r6.id, 6);
    assert!(r6.err.is_none());
    assert!(!r6.miss);

    assert_eq!(stats, GoCacheSessionStats {
        gets: 3,
        hits: 2,
        misses: 1,
        puts: 2,
        put_bytes: payload_main.len() as u64,
        hit_bytes: payload_main.len() as u64,
        corrupt_misses: 0,
    });
}

#[test]
fn corrupt_on_disk_output_triggers_safe_miss_and_self_heals_on_put() {
    let temp = tempfile::tempdir().unwrap();
    let backend = DiskGoCacheBackend::new(temp.path());

    let action_id = [0x55_u8; 32];
    let output_id = [0x66_u8; 32];
    let original = b"verified-compiled-archive-v1";
    let healed = b"rebuilt-compiled-archive-v2!";

    let initial_hit = backend.put_action_and_output(&action_id, &output_id, original).unwrap();

    // Poison the on-disk output file with same byte length so only BLAKE3 catches it.
    let mut poisoned = original.to_vec();
    poisoned[0] ^= 0xff;
    fs::write(&initial_hit.disk_path, &poisoned).unwrap();

    let action_b64 = encode_go_id_b64(&action_id).unwrap();
    let output_b64 = encode_go_id_b64(&output_id).unwrap();
    let healed_b64 = BASE64.encode(healed);
    let healed_len = healed.len();

    let transcript = join_lines(&[
        format!(r#"{{"ID":1,"Command":"get","ActionID":"{action_b64}"}}"#),
        format!(
            r#"{{"ID":2,"Command":"put","ActionID":"{action_b64}","OutputID":"{output_b64}","BodySize":{healed_len}}}"#
        ),
        format!(r#""{healed_b64}""#),
        format!(r#"{{"ID":3,"Command":"get","ActionID":"{action_b64}"}}"#),
        r#"{"ID":4,"Command":"close"}"#.to_string(),
    ]);

    let mut out = Vec::new();
    let stats = run_gocache_prog_session(Cursor::new(transcript), &mut out, &backend, &GoCacheSessionConfig::default())
        .unwrap();

    let lines = parse_output_lines(&out);
    assert_eq!(lines.len(), 5);

    // 1: Poisoned file MUST return Miss: true with Err: None (never fail go build!).
    let r1 = parse_response(&lines[1]);
    assert_eq!(r1.id, 1);
    assert!(r1.miss, "corrupt entry must become a safe miss");
    assert!(r1.err.is_none(), "corrupt entry must not return a fatal error");
    assert!(r1.disk_path.is_none());

    // 2: Rebuild put heals the entry atomically.
    let r2 = parse_response(&lines[2]);
    assert_eq!(r2.id, 2);
    assert!(r2.err.is_none());
    let healed_path = r2.disk_path.as_deref().unwrap();
    assert_eq!(fs::read(healed_path).unwrap(), healed);

    // 3: Subsequent get succeeds with healed bytes.
    let r3 = parse_response(&lines[3]);
    assert_eq!(r3.id, 3);
    assert!(!r3.miss);
    assert!(r3.err.is_none());
    assert_eq!(r3.size, Some(healed.len() as i64));
    assert_eq!(fs::read(r3.disk_path.as_deref().unwrap()).unwrap(), healed);

    assert_eq!(stats.gets, 2);
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.corrupt_misses, 1);
    assert_eq!(stats.puts, 1);
    assert_eq!(stats.put_bytes, healed.len() as u64);
    assert_eq!(stats.hit_bytes, healed.len() as u64);
}

struct FailingUpstreamBackend;

impl GoCacheBackend for FailingUpstreamBackend {
    fn get_action(&self, _action_id: &[u8]) -> Result<Option<GoCacheActionEntry>, GoCacheError> {
        Err(GoCacheError::Backend("upstream daemon socket refused connection".to_string()))
    }

    fn get_output(
        &self,
        _output_id: &[u8],
        _expected_size: u64,
        _expected_blake3_hex: &str,
    ) -> Result<Option<GoCacheOutputEntry>, GoCacheError> {
        Err(GoCacheError::Backend("upstream daemon socket refused connection".to_string()))
    }

    fn put_action_and_output(
        &self,
        _action_id: &[u8],
        _output_id: &[u8],
        _body: &[u8],
    ) -> Result<GoCacheHit, GoCacheError> {
        Err(GoCacheError::Backend("upstream daemon socket refused connection".to_string()))
    }
}

#[test]
fn fail_open_backend_serves_local_disk_path_on_put_and_clean_miss_on_get() {
    let fallback_dir = tempfile::tempdir().unwrap();
    let backend = FailOpenGoCacheBackend::with_fallback_dir(FailingUpstreamBackend, fallback_dir.path());

    let action_id = [0x77_u8; 32];
    let output_id = [0x88_u8; 32];
    let body = b"go-compile-artifact-when-daemon-down";

    let action_b64 = encode_go_id_b64(&action_id).unwrap();
    let output_b64 = encode_go_id_b64(&output_id).unwrap();
    let body_b64 = BASE64.encode(body);
    let body_len = body.len();

    let transcript = join_lines(&[
        format!(r#"{{"ID":1,"Command":"get","ActionID":"{action_b64}"}}"#),
        format!(
            r#"{{"ID":2,"Command":"put","ActionID":"{action_b64}","OutputID":"{output_b64}","BodySize":{body_len}}}"#
        ),
        format!(r#""{body_b64}""#),
        format!(r#"{{"ID":3,"Command":"get","ActionID":"{action_b64}"}}"#),
        r#"{"ID":4,"Command":"close"}"#.to_string(),
    ]);

    let mut out = Vec::new();
    let stats = run_gocache_prog_session(Cursor::new(transcript), &mut out, &backend, &GoCacheSessionConfig::default())
        .unwrap();

    let lines = parse_output_lines(&out);
    assert_eq!(lines.len(), 5);
    assert_eq!(lines[0], GOCACHEPROG_HANDSHAKE_JSON);

    // 1: First get -> clean Miss: true, no Err.
    let r1 = parse_response(&lines[1]);
    assert_eq!(r1.id, 1);
    assert!(r1.miss);
    assert!(r1.err.is_none());

    // 2: Put -> succeeds using local fallback DiskPath with exact bytes.
    let r2 = parse_response(&lines[2]);
    assert_eq!(r2.id, 2);
    assert!(r2.err.is_none());
    let local_path = r2.disk_path.as_deref().expect("fail-open put must return valid DiskPath");
    assert!(local_path.starts_with(fallback_dir.path().to_string_lossy().as_ref()));
    assert_eq!(fs::read(local_path).unwrap(), body);

    // 3: Subsequent get while upstream is still down -> clean Miss: true, no Err.
    let r3 = parse_response(&lines[3]);
    assert_eq!(r3.id, 3);
    assert!(r3.miss);
    assert!(r3.err.is_none());

    // 4: Close succeeds cleanly.
    let r4 = parse_response(&lines[4]);
    assert_eq!(r4.id, 4);
    assert!(r4.err.is_none());

    assert_eq!(backend.upstream_error_count(), 3);
    assert_eq!(stats.gets, 2);
    assert_eq!(stats.misses, 2);
    assert_eq!(stats.hits, 0);
    assert_eq!(stats.puts, 1);
    assert_eq!(stats.put_bytes, body.len() as u64);
}

#[test]
fn negative_security_cases_return_errors_and_keep_session_alive() {
    let temp = tempfile::tempdir().unwrap();
    let backend = DiskGoCacheBackend::new(temp.path());

    let oversized_id_b64 = BASE64.encode(&vec![0x99_u8; MAX_GOCACHE_ID_BYTES + 1]);
    let valid_action_b64 = encode_go_id_b64(&[0xab_u8; 32]).unwrap();
    let valid_output_b64 = encode_go_id_b64(&[0xcd_u8; 32]).unwrap();
    let five_bytes_b64 = BASE64.encode(b"12345");
    let final_body = b"session-survived";
    let final_body_b64 = BASE64.encode(final_body);
    let final_len = final_body.len();

    let transcript = join_lines(&[
        // 1: Oversized ActionID (> 64 bytes)
        format!(r#"{{"ID":1,"Command":"get","ActionID":"{oversized_id_b64}"}}"#),
        // 2: Invalid base64 ActionID
        r#"{"ID":2,"Command":"get","ActionID":"!!!not-base64!!!"}"#.to_string(),
        // 3: BodySize mismatch on streamed put (declares 10, sends 5)
        format!(
            r#"{{"ID":3,"Command":"put","ActionID":"{valid_action_b64}","OutputID":"{valid_output_b64}","BodySize":10}}"#
        ),
        format!(r#""{five_bytes_b64}""#),
        // 4: Unknown command
        r#"{"ID":4,"Command":"exec"}"#.to_string(),
        // 5: Put with oversized ActionID AND streamed body (must drain body line cleanly)
        format!(
            r#"{{"ID":5,"Command":"put","ActionID":"{oversized_id_b64}","OutputID":"{valid_output_b64}","BodySize":5}}"#
        ),
        format!(r#""{five_bytes_b64}""#),
        // 6: Valid put proving session is still alive and synchronized (also tests Go 1.24 ObjectID alias)
        format!(
            r#"{{"ID":6,"Command":"put","ActionID":"{valid_action_b64}","ObjectID":"{valid_output_b64}","BodySize":{final_len}}}"#
        ),
        format!(r#""{final_body_b64}""#),
        // 7: Valid get hitting the entry stored by ID 6
        format!(r#"{{"ID":7,"Command":"get","ActionID":"{valid_action_b64}"}}"#),
        // 8: Clean close
        r#"{"ID":8,"Command":"close"}"#.to_string(),
    ]);

    let mut out = Vec::new();
    let stats = run_gocache_prog_session(Cursor::new(transcript), &mut out, &backend, &GoCacheSessionConfig::default())
        .unwrap();

    let lines = parse_output_lines(&out);
    assert_eq!(lines.len(), 9, "expected handshake + 8 responses, got: {lines:?}");

    let r1 = parse_response(&lines[1]);
    assert_eq!(r1.id, 1);
    assert!(r1.err.as_deref().is_some_and(|e| e.contains("id too large")));

    let r2 = parse_response(&lines[2]);
    assert_eq!(r2.id, 2);
    assert!(r2.err.as_deref().is_some_and(|e| e.contains("invalid gocache base64")));

    let r3 = parse_response(&lines[3]);
    assert_eq!(r3.id, 3);
    assert!(r3.err.as_deref().is_some_and(|e| e.contains("size mismatch")));

    let r4 = parse_response(&lines[4]);
    assert_eq!(r4.id, 4);
    assert!(r4.err.as_deref().is_some_and(|e| e.contains("unknown gocache command")));

    let r5 = parse_response(&lines[5]);
    assert_eq!(r5.id, 5);
    assert!(r5.err.as_deref().is_some_and(|e| e.contains("id too large")));

    // Session remained alive and synchronized for valid put + get + close!
    let r6 = parse_response(&lines[6]);
    assert_eq!(r6.id, 6);
    assert!(r6.err.is_none());
    assert_eq!(fs::read(r6.disk_path.as_deref().unwrap()).unwrap(), final_body);

    let r7 = parse_response(&lines[7]);
    assert_eq!(r7.id, 7);
    assert!(!r7.miss);
    assert!(r7.err.is_none());
    assert_eq!(r7.output_id.as_deref(), Some(valid_output_b64.as_str()));
    assert_eq!(r7.size, Some(final_body.len() as i64));

    let r8 = parse_response(&lines[8]);
    assert_eq!(r8.id, 8);
    assert!(r8.err.is_none());

    assert_eq!(stats.gets, 1);
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.puts, 1);
    assert_eq!(stats.put_bytes, final_body.len() as u64);
}
