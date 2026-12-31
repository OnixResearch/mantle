//! Integration tests for Go 1.24+ `GOCACHEPROG` JSON-lines protocol support
//! in `crunch-rustc-wrapper::gocache` and `mantle-gocache-prog`.

use std::env;
use std::fs;
use std::io::Cursor;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;

use crunch_rust_cache_core::gocache::GOCACHEPROG_HANDSHAKE_JSON;
use crunch_rust_cache_core::gocache::MAX_GOCACHE_ID_BYTES;
use crunch_rust_cache_core::gocache::ProgResponse;
use crunch_rust_cache_core::gocache::compute_output_sha256;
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
    let payload_main = b"!<arch>\n__.PKGDEF compiled go object payload\x00\xff\x01";
    let output_main = compute_output_sha256(payload_main);

    let action_empty = [0x33_u8; 32];
    let output_empty = compute_output_sha256(b"");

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
    assert_eq!(r1.id, Some(1));
    assert!(r1.miss);
    assert!(r1.err.is_none());
    assert!(r1.disk_path.is_none());

    // 2: Put non-empty object -> DiskPath with exact bytes and 0o600 permissions.
    let r2 = parse_response(&lines[2]);
    assert_eq!(r2.id, Some(2));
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
    assert_eq!(r3.id, Some(3));
    assert!(r3.err.is_none());
    let empty_path = r3.disk_path.as_deref().expect("empty put must return DiskPath");
    assert_eq!(fs::read(empty_path).unwrap(), b"");

    // 4: Get hit on non-empty object -> OutputID, Size, RFC3339 Time, DiskPath.
    let r4 = parse_response(&lines[4]);
    assert_eq!(r4.id, Some(4));
    assert!(!r4.miss);
    assert!(r4.err.is_none());
    assert_eq!(r4.output_id.as_deref(), Some(output_main_b64.as_str()));
    assert_eq!(r4.size, Some(payload_main.len() as i64));
    assert!(r4.time.as_deref().is_some_and(|ts| ts.ends_with('Z') && ts.contains('T')));
    let hit_path = r4.disk_path.as_deref().expect("hit must return DiskPath");
    assert_eq!(fs::read(hit_path).unwrap(), payload_main);

    // 5: Get hit on 0-byte object.
    let r5 = parse_response(&lines[5]);
    assert_eq!(r5.id, Some(5));
    assert!(!r5.miss);
    assert!(r5.err.is_none());
    assert_eq!(r5.output_id.as_deref(), Some(output_empty_b64.as_str()));
    assert_eq!(r5.size, Some(0));
    let empty_hit_path = r5.disk_path.as_deref().expect("empty hit must return DiskPath");
    assert_eq!(fs::read(empty_hit_path).unwrap(), b"");

    // 6: Close ack.
    let r6 = parse_response(&lines[6]);
    assert_eq!(r6.id, Some(6));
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
    let original = b"verified-compiled-archive-v1";
    let output_id = compute_output_sha256(original);

    let initial_hit = backend.put_action_and_output(&action_id, &output_id, original).unwrap();

    // Poison the on-disk output file with same byte length so only BLAKE3 catches it.
    let mut poisoned = original.to_vec();
    poisoned[0] ^= 0xff;
    fs::write(&initial_hit.disk_path, &poisoned).unwrap();

    let action_b64 = encode_go_id_b64(&action_id).unwrap();
    let output_b64 = encode_go_id_b64(&output_id).unwrap();
    let rebuilt_b64 = BASE64.encode(original);
    let rebuilt_len = original.len();

    let transcript = join_lines(&[
        format!(r#"{{"ID":1,"Command":"get","ActionID":"{action_b64}"}}"#),
        format!(
            r#"{{"ID":2,"Command":"put","ActionID":"{action_b64}","OutputID":"{output_b64}","BodySize":{rebuilt_len}}}"#
        ),
        format!(r#""{rebuilt_b64}""#),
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
    assert_eq!(r1.id, Some(1));
    assert!(r1.miss, "corrupt entry must become a safe miss");
    assert!(r1.err.is_none(), "corrupt entry must not return a fatal error");
    assert!(r1.disk_path.is_none());

    // 2: Rebuild put heals the corrupt output file atomically.
    let r2 = parse_response(&lines[2]);
    assert_eq!(r2.id, Some(2));
    assert!(r2.err.is_none());
    let healed_path = r2.disk_path.as_deref().unwrap();
    assert_eq!(fs::read(healed_path).unwrap(), original);

    // 3: Subsequent get succeeds with healed bytes.
    let r3 = parse_response(&lines[3]);
    assert_eq!(r3.id, Some(3));
    assert!(!r3.miss);
    assert!(r3.err.is_none());
    assert_eq!(r3.size, Some(original.len() as i64));
    assert_eq!(fs::read(r3.disk_path.as_deref().unwrap()).unwrap(), original);

    assert_eq!(stats.gets, 2);
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.corrupt_misses, 1);
    assert_eq!(stats.puts, 1);
    assert_eq!(stats.put_bytes, original.len() as u64);
    assert_eq!(stats.hit_bytes, original.len() as u64);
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
fn fail_open_backend_serves_local_fallback_hit_after_put_during_upstream_outage() {
    let fallback_dir = tempfile::tempdir().unwrap();
    let backend = FailOpenGoCacheBackend::with_fallback_dir(FailingUpstreamBackend, fallback_dir.path());

    let action_id = [0x77_u8; 32];
    let body = b"go-compile-artifact-when-daemon-down";
    let output_id = compute_output_sha256(body);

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
    assert_eq!(r1.id, Some(1));
    assert!(r1.miss);
    assert!(r1.err.is_none());

    // 2: Put -> succeeds using local fallback DiskPath with exact bytes.
    let r2 = parse_response(&lines[2]);
    assert_eq!(r2.id, Some(2));
    assert!(r2.err.is_none());
    let local_path = r2.disk_path.as_deref().expect("fail-open put must return valid DiskPath");
    assert!(local_path.starts_with(fallback_dir.path().to_string_lossy().as_ref()));
    assert_eq!(fs::read(local_path).unwrap(), body);

    // 3: Subsequent get while upstream is still down -> HIT from local_fallback!
    let r3 = parse_response(&lines[3]);
    assert_eq!(r3.id, Some(3));
    assert!(!r3.miss, "subsequent get must hit local_fallback during upstream outage");
    assert!(r3.err.is_none());
    assert_eq!(r3.output_id.as_deref(), Some(output_b64.as_str()));
    assert_eq!(r3.size, Some(body.len() as i64));
    let hit_path = r3.disk_path.as_deref().expect("fallback hit must return DiskPath");
    assert_eq!(hit_path, local_path);
    assert_eq!(fs::read(hit_path).unwrap(), body);

    // 4: Close succeeds cleanly.
    let r4 = parse_response(&lines[4]);
    assert_eq!(r4.id, Some(4));
    assert!(r4.err.is_none());

    // Upstream errored on: get #1 (action), put #2, get #3 (action + output).
    assert_eq!(backend.upstream_error_count(), 4);
    assert_eq!(stats.gets, 2);
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.puts, 1);
    assert_eq!(stats.put_bytes, body.len() as u64);
    assert_eq!(stats.hit_bytes, body.len() as u64);
}

#[test]
fn body_too_large_and_oversized_or_malformed_lines_keep_session_alive() {
    let temp = tempfile::tempdir().unwrap();
    let backend = DiskGoCacheBackend::new(temp.path());

    let action_id = [0x21_u8; 32];
    let action_b64 = encode_go_id_b64(&action_id).unwrap();

    let big_body = vec![0xab_u8; 192];
    let big_output_b64 = encode_go_id_b64(&compute_output_sha256(&big_body)).unwrap();
    let big_body_b64 = BASE64.encode(&big_body);

    let small_body = b"small-valid-body";
    let small_output_b64 = encode_go_id_b64(&compute_output_sha256(small_body)).unwrap();
    let small_body_b64 = BASE64.encode(small_body);
    let small_len = small_body.len();

    let oversized_header = "z".repeat(400);

    let transcript = join_lines(&[
        // 1: BodyTooLarge (declares 192 > max_body_bytes 64) followed by 2nd body line.
        format!(r#"{{"ID":1,"Command":"put","ActionID":"{action_b64}","OutputID":"{big_output_b64}","BodySize":192}}"#),
        format!(r#""{big_body_b64}""#),
        // 2: Oversized header line (> max_line_bytes 256).
        oversized_header,
        // 3: Malformed JSON header line.
        "{not-valid-json".to_string(),
        // 4: Valid put proving session remained alive & synchronized!
        format!(
            r#"{{"ID":2,"Command":"put","ActionID":"{action_b64}","OutputID":"{small_output_b64}","BodySize":{small_len}}}"#
        ),
        format!(r#""{small_body_b64}""#),
        // 5: Valid get -> HIT.
        format!(r#"{{"ID":3,"Command":"get","ActionID":"{action_b64}"}}"#),
        // 6: Clean close.
        r#"{"ID":4,"Command":"close"}"#.to_string(),
    ]);

    let config = GoCacheSessionConfig {
        max_line_bytes: 256,
        max_body_bytes: 64,
    };

    let mut out = Vec::new();
    let stats = run_gocache_prog_session(Cursor::new(transcript), &mut out, &backend, &config).unwrap();

    let lines = parse_output_lines(&out);
    assert_eq!(lines.len(), 7, "expected handshake + 6 responses, got: {lines:?}");
    assert_eq!(lines[0], GOCACHEPROG_HANDSHAKE_JSON);

    // 1: BodyTooLarge returned an Err response for ID 1 instead of crashing.
    let r1 = parse_response(&lines[1]);
    assert_eq!(r1.id, Some(1));
    assert!(
        r1.err.as_deref().is_some_and(|e| e.contains("max_body_bytes")),
        "expected max_body_bytes error, got: {r1:?}"
    );

    // 2: Oversized header line returned an Err response with ID 0.
    let r2 = parse_response(&lines[2]);
    assert_eq!(r2.id, Some(0));
    assert!(lines[2].contains("\"ID\":0"));
    assert!(r2.err.as_deref().is_some_and(|e| e.contains("exceeded 256 bytes")));

    // 3: Malformed JSON header line returned an Err response with ID 0.
    let r3 = parse_response(&lines[3]);
    assert_eq!(r3.id, Some(0));
    assert!(lines[3].contains("\"ID\":0"));
    assert!(r3.err.as_deref().is_some_and(|e| e.contains("invalid gocache json")));

    // 4: Subsequent valid put succeeded.
    let r4 = parse_response(&lines[4]);
    assert_eq!(r4.id, Some(2));
    assert!(r4.err.is_none());
    assert_eq!(fs::read(r4.disk_path.as_deref().unwrap()).unwrap(), small_body);

    // 5: Subsequent get returned HIT.
    let r5 = parse_response(&lines[5]);
    assert_eq!(r5.id, Some(3));
    assert!(!r5.miss);
    assert!(r5.err.is_none());
    assert_eq!(r5.output_id.as_deref(), Some(small_output_b64.as_str()));
    assert_eq!(r5.size, Some(small_body.len() as i64));

    // 6: Clean close ack.
    let r6 = parse_response(&lines[6]);
    assert_eq!(r6.id, Some(4));
    assert!(r6.err.is_none());

    assert_eq!(stats.puts, 1);
    assert_eq!(stats.gets, 1);
    assert_eq!(stats.hits, 1);
}

#[test]
fn response_id_zero_serializes_explicit_id_zero_in_session() {
    let temp = tempfile::tempdir().unwrap();
    let backend = DiskGoCacheBackend::new(temp.path());

    let action_b64 = encode_go_id_b64(&[0x09_u8; 32]).unwrap();
    let body = b"id-zero-payload";
    let output_b64 = encode_go_id_b64(&compute_output_sha256(body)).unwrap();
    let body_b64 = BASE64.encode(body);
    let body_len = body.len();

    let transcript = join_lines(&[
        format!(r#"{{"ID":0,"Command":"get","ActionID":"{action_b64}"}}"#),
        format!(
            r#"{{"ID":0,"Command":"put","ActionID":"{action_b64}","OutputID":"{output_b64}","BodySize":{body_len}}}"#
        ),
        format!(r#""{body_b64}""#),
        format!(r#"{{"ID":0,"Command":"get","ActionID":"{action_b64}"}}"#),
        r#"{"ID":0,"Command":"bogus"}"#.to_string(),
        r#"{"ID":0,"Command":"close"}"#.to_string(),
    ]);

    let mut out = Vec::new();
    run_gocache_prog_session(Cursor::new(transcript), &mut out, &backend, &GoCacheSessionConfig::default()).unwrap();

    let lines = parse_output_lines(&out);
    assert_eq!(lines.len(), 6);
    assert_eq!(lines[0], GOCACHEPROG_HANDSHAKE_JSON);
    assert!(!lines[0].contains("\"ID\""), "handshake must omit ID");

    for (idx, line) in lines.iter().enumerate().skip(1) {
        assert!(line.contains("\"ID\":0"), "response line {idx} must explicitly serialize \"ID\":0, got: {line}");
        let parsed = parse_response(line);
        assert_eq!(parsed.id, Some(0));
    }
}

#[test]
fn write_once_disk_path_immutability_preserves_inode_on_duplicate_put() {
    let temp = tempfile::tempdir().unwrap();
    let backend = DiskGoCacheBackend::new(temp.path());

    let action_one = [0x41_u8; 32];
    let action_two = [0x42_u8; 32];
    let body = b"immutable-go-archive-bytes";
    let output_id = compute_output_sha256(body);

    let action_one_b64 = encode_go_id_b64(&action_one).unwrap();
    let action_two_b64 = encode_go_id_b64(&action_two).unwrap();
    let output_b64 = encode_go_id_b64(&output_id).unwrap();
    let body_b64 = BASE64.encode(body);
    let body_len = body.len();

    let transcript = join_lines(&[
        format!(
            r#"{{"ID":1,"Command":"put","ActionID":"{action_one_b64}","OutputID":"{output_b64}","BodySize":{body_len}}}"#
        ),
        format!(r#""{body_b64}""#),
        format!(
            r#"{{"ID":2,"Command":"put","ActionID":"{action_two_b64}","OutputID":"{output_b64}","BodySize":{body_len}}}"#
        ),
        format!(r#""{body_b64}""#),
        r#"{"ID":3,"Command":"close"}"#.to_string(),
    ]);

    // First put via direct backend to capture initial inode before duplicate puts.
    let initial = backend.put_action_and_output(&action_one, &output_id, body).unwrap();
    #[cfg(unix)]
    let initial_ino = fs::metadata(&initial.disk_path).unwrap().ino();

    let mut out = Vec::new();
    run_gocache_prog_session(Cursor::new(transcript), &mut out, &backend, &GoCacheSessionConfig::default()).unwrap();

    let lines = parse_output_lines(&out);
    assert_eq!(lines.len(), 4);
    let r1 = parse_response(&lines[1]);
    let r2 = parse_response(&lines[2]);
    assert!(r1.err.is_none());
    assert!(r2.err.is_none());

    let path_1 = Path::new(r1.disk_path.as_deref().unwrap());
    let path_2 = Path::new(r2.disk_path.as_deref().unwrap());
    assert_eq!(path_1, initial.disk_path.as_path());
    assert_eq!(path_2, initial.disk_path.as_path());
    assert_eq!(fs::read(path_2).unwrap(), body);

    #[cfg(unix)]
    {
        let after_ino = fs::metadata(path_2).unwrap().ino();
        assert_eq!(after_ino, initial_ino, "write-once DiskPath inode must never change on duplicate put");
    }
}

#[cfg(unix)]
#[test]
fn unix_symlink_and_unsafe_dir_permissions_are_rejected() {
    use std::os::unix::fs::symlink;

    // 1. Symlink root cache directory is refused.
    let outer = tempfile::tempdir().unwrap();
    let real_target = outer.path().join("real-target");
    fs::create_dir(&real_target).unwrap();
    let symlink_root = outer.path().join("symlink-root");
    symlink(&real_target, &symlink_root).unwrap();

    let symlink_backend = DiskGoCacheBackend::new(&symlink_root);
    let body = b"payload";
    let err = symlink_backend
        .put_action_and_output(&[0xaa_u8; 32], &compute_output_sha256(body), body)
        .unwrap_err();
    assert!(matches!(err, GoCacheError::Bound(_)), "expected Bound error for symlink root, got: {err:?}");

    // 2. World-writable root directory is refused.
    let world_writable = outer.path().join("world-writable");
    fs::create_dir(&world_writable).unwrap();
    fs::set_permissions(&world_writable, fs::Permissions::from_mode(0o777)).unwrap();
    let ww_backend = DiskGoCacheBackend::new(&world_writable);
    let err = ww_backend.put_action_and_output(&[0xbb_u8; 32], &compute_output_sha256(body), body).unwrap_err();
    assert!(matches!(err, GoCacheError::Bound(_)), "expected Bound error for 0o777 root, got: {err:?}");

    // 3. Leaf symlink at o/<shard>/<hex> is rejected via O_NOFOLLOW as a safe miss.
    let cache_dir = tempfile::tempdir().unwrap();
    let backend = DiskGoCacheBackend::new(cache_dir.path());
    let action_id = [0xcc_u8; 32];
    let output_id = compute_output_sha256(body);
    let hit = backend.put_action_and_output(&action_id, &output_id, body).unwrap();

    let secret_file = outer.path().join("secret.txt");
    fs::write(&secret_file, body).unwrap();
    fs::remove_file(&hit.disk_path).unwrap();
    symlink(&secret_file, &hit.disk_path).unwrap();

    let action_b64 = encode_go_id_b64(&action_id).unwrap();
    let transcript = join_lines(&[
        format!(r#"{{"ID":1,"Command":"get","ActionID":"{action_b64}"}}"#),
        r#"{"ID":2,"Command":"close"}"#.to_string(),
    ]);
    let mut out = Vec::new();
    let stats = run_gocache_prog_session(Cursor::new(transcript), &mut out, &backend, &GoCacheSessionConfig::default())
        .unwrap();
    let lines = parse_output_lines(&out);
    let r1 = parse_response(&lines[1]);
    assert!(r1.miss, "leaf symlink must become a safe miss via O_NOFOLLOW");
    assert!(r1.err.is_none());
    assert_eq!(stats.corrupt_misses, 1);
}

#[test]
fn negative_security_cases_return_errors_and_keep_session_alive() {
    let temp = tempfile::tempdir().unwrap();
    let backend = DiskGoCacheBackend::new(temp.path());

    let oversized_id_b64 = BASE64.encode(&vec![0x99_u8; MAX_GOCACHE_ID_BYTES + 1]);
    let valid_action_b64 = encode_go_id_b64(&[0xab_u8; 32]).unwrap();
    let forged_output_b64 = encode_go_id_b64(&[0xcd_u8; 32]).unwrap();
    let five_bytes = b"12345";
    let five_bytes_b64 = BASE64.encode(five_bytes);
    let five_output_b64 = encode_go_id_b64(&compute_output_sha256(five_bytes)).unwrap();
    let final_body = b"session-survived";
    let final_body_b64 = BASE64.encode(final_body);
    let final_output_b64 = encode_go_id_b64(&compute_output_sha256(final_body)).unwrap();
    let final_len = final_body.len();

    let transcript = join_lines(&[
        // 1: Oversized ActionID (> 64 bytes)
        format!(r#"{{"ID":1,"Command":"get","ActionID":"{oversized_id_b64}"}}"#),
        // 2: Invalid base64 ActionID
        r#"{"ID":2,"Command":"get","ActionID":"!!!not-base64!!!"}"#.to_string(),
        // 3: BodySize mismatch on streamed put (declares 10, sends 5)
        format!(
            r#"{{"ID":3,"Command":"put","ActionID":"{valid_action_b64}","OutputID":"{five_output_b64}","BodySize":10}}"#
        ),
        format!(r#""{five_bytes_b64}""#),
        // 4: Unknown command
        r#"{"ID":4,"Command":"exec"}"#.to_string(),
        // 5: Put with oversized ActionID AND streamed body (must drain body line cleanly)
        format!(
            r#"{{"ID":5,"Command":"put","ActionID":"{oversized_id_b64}","OutputID":"{five_output_b64}","BodySize":5}}"#
        ),
        format!(r#""{five_bytes_b64}""#),
        // 6: Put with mismatched 32-byte OutputID != sha256(body)
        format!(
            r#"{{"ID":6,"Command":"put","ActionID":"{valid_action_b64}","OutputID":"{forged_output_b64}","BodySize":5}}"#
        ),
        format!(r#""{five_bytes_b64}""#),
        // 7: Valid put proving session is still alive and synchronized (also tests Go 1.24 ObjectID alias)
        format!(
            r#"{{"ID":7,"Command":"put","ActionID":"{valid_action_b64}","ObjectID":"{final_output_b64}","BodySize":{final_len}}}"#
        ),
        format!(r#""{final_body_b64}""#),
        // 8: Valid get hitting the entry stored by ID 7
        format!(r#"{{"ID":8,"Command":"get","ActionID":"{valid_action_b64}"}}"#),
        // 9: Clean close
        r#"{"ID":9,"Command":"close"}"#.to_string(),
    ]);

    let mut out = Vec::new();
    let stats = run_gocache_prog_session(Cursor::new(transcript), &mut out, &backend, &GoCacheSessionConfig::default())
        .unwrap();

    let lines = parse_output_lines(&out);
    assert_eq!(lines.len(), 10, "expected handshake + 9 responses, got: {lines:?}");

    let r1 = parse_response(&lines[1]);
    assert_eq!(r1.id, Some(1));
    assert!(r1.err.as_deref().is_some_and(|e| e.contains("id too large")));

    let r2 = parse_response(&lines[2]);
    assert_eq!(r2.id, Some(2));
    assert!(r2.err.as_deref().is_some_and(|e| e.contains("invalid gocache base64")));

    let r3 = parse_response(&lines[3]);
    assert_eq!(r3.id, Some(3));
    assert!(r3.err.as_deref().is_some_and(|e| e.contains("size mismatch")));

    let r4 = parse_response(&lines[4]);
    assert_eq!(r4.id, Some(4));
    assert!(r4.err.as_deref().is_some_and(|e| e.contains("unknown gocache command")));

    let r5 = parse_response(&lines[5]);
    assert_eq!(r5.id, Some(5));
    assert!(r5.err.as_deref().is_some_and(|e| e.contains("id too large")));

    let r6 = parse_response(&lines[6]);
    assert_eq!(r6.id, Some(6));
    assert!(r6.err.as_deref().is_some_and(|e| e.contains("does not match sha256(body)")));

    // Session remained alive and synchronized for valid put + get + close!
    let r7 = parse_response(&lines[7]);
    assert_eq!(r7.id, Some(7));
    assert!(r7.err.is_none());
    assert_eq!(fs::read(r7.disk_path.as_deref().unwrap()).unwrap(), final_body);

    let r8 = parse_response(&lines[8]);
    assert_eq!(r8.id, Some(8));
    assert!(!r8.miss);
    assert!(r8.err.is_none());
    assert_eq!(r8.output_id.as_deref(), Some(final_output_b64.as_str()));
    assert_eq!(r8.size, Some(final_body.len() as i64));

    let r9 = parse_response(&lines[9]);
    assert_eq!(r9.id, Some(9));
    assert!(r9.err.is_none());

    assert_eq!(stats.gets, 1);
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.puts, 1);
    assert_eq!(stats.put_bytes, final_body.len() as u64);
}

#[test]
fn mantle_gocache_prog_binary_stripped_env_uses_private_tempdir_never_shared_tmp() {
    let bin = env!("CARGO_BIN_EXE_mantle-gocache-prog");

    let action_id = [0xef_u8; 32];
    let body = b"real-subprocess-go-124-payload";
    let output_id = compute_output_sha256(body);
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

    let mut child = Command::new(bin)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mantle-gocache-prog");

    child.stdin.take().expect("stdin pipe").write_all(&transcript).expect("write transcript");

    let output = child.wait_with_output().expect("wait for mantle-gocache-prog");
    assert!(
        output.status.success(),
        "mantle-gocache-prog failed: status={:?}, stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let lines = parse_output_lines(&output.stdout);
    assert_eq!(lines.len(), 5, "expected handshake + 4 responses, got: {lines:?}");
    assert_eq!(lines[0], GOCACHEPROG_HANDSHAKE_JSON);

    let r1 = parse_response(&lines[1]);
    assert_eq!(r1.id, Some(1));
    assert!(r1.miss);
    assert!(r1.err.is_none());

    let r2 = parse_response(&lines[2]);
    assert_eq!(r2.id, Some(2));
    assert!(r2.err.is_none());
    let disk_path = Path::new(r2.disk_path.as_deref().expect("put must return DiskPath"));
    let predictable_shared = env::temp_dir().join("mantle-gocache");
    assert!(
        !disk_path.starts_with(&predictable_shared),
        "mantle-gocache-prog must NEVER use predictable shared {}, got: {}",
        predictable_shared.display(),
        disk_path.display()
    );
    assert!(
        disk_path.to_string_lossy().contains("mantle-gocache-"),
        "expected unique private mantle-gocache-* tempdir, got: {}",
        disk_path.display()
    );

    let r3 = parse_response(&lines[3]);
    assert_eq!(r3.id, Some(3));
    assert!(!r3.miss);
    assert!(r3.err.is_none());
    assert_eq!(r3.output_id.as_deref(), Some(output_b64.as_str()));
    assert_eq!(r3.size, Some(body.len() as i64));
    assert_eq!(r3.disk_path.as_deref(), r2.disk_path.as_deref());

    let r4 = parse_response(&lines[4]);
    assert_eq!(r4.id, Some(4));
    assert!(r4.err.is_none());

    // Also verify XDG_RUNTIME_DIR with 0o700 is honored when higher-precedence vars are unset.
    #[cfg(unix)]
    {
        let runtime_dir = tempfile::tempdir().unwrap();
        fs::set_permissions(runtime_dir.path(), fs::Permissions::from_mode(0o700)).unwrap();

        let mut rt_child = Command::new(bin)
            .env_clear()
            .env("XDG_RUNTIME_DIR", runtime_dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn mantle-gocache-prog with XDG_RUNTIME_DIR");

        rt_child.stdin.take().expect("stdin pipe").write_all(&transcript).expect("write transcript");

        let rt_output = rt_child.wait_with_output().expect("wait for mantle-gocache-prog");
        assert!(
            rt_output.status.success(),
            "mantle-gocache-prog failed with XDG_RUNTIME_DIR: {}",
            String::from_utf8_lossy(&rt_output.stderr)
        );
        let rt_lines = parse_output_lines(&rt_output.stdout);
        let rt_put = parse_response(&rt_lines[2]);
        let rt_path = Path::new(rt_put.disk_path.as_deref().unwrap());
        assert!(
            rt_path.starts_with(runtime_dir.path().join("mantle").join("gocache")),
            "expected DiskPath under XDG_RUNTIME_DIR/mantle/gocache, got: {}",
            rt_path.display()
        );
        assert_eq!(fs::read(rt_path).unwrap(), body);
    }
}
