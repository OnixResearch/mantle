#![forbid(unsafe_code)]

use std::time::Instant;

use crunch_wasm_component::deterministic_wasi_exec::CANONICAL_F32_NAN_BITS;
use crunch_wasm_component::deterministic_wasi_exec::CANONICAL_F64_NAN_BITS;
use crunch_wasm_component::deterministic_wasi_exec::DETERMINISTIC_WASI_SCHEMA_V1;
use crunch_wasm_component::deterministic_wasi_exec::DeterministicWasiConfig;
use crunch_wasm_component::deterministic_wasi_exec::DeterministicWasiError;
use crunch_wasm_component::deterministic_wasi_exec::VIRTUAL_EPOCH_NS;
use crunch_wasm_component::deterministic_wasi_exec::WasiEntropyPolicy;
use crunch_wasm_component::deterministic_wasi_exec::WasiHostTranscriptEntry;
use crunch_wasm_component::deterministic_wasi_exec::WasmVal;
use crunch_wasm_component::deterministic_wasi_exec::WasmValType;
use crunch_wasm_component::deterministic_wasi_exec::execute_deterministic_wasi;
use crunch_wasm_component::deterministic_wasi_exec::execute_deterministic_wasi_start;
use serde_json::json;

// ---------------------------------------------------------------------------
// Minimal Zero-Dependency WebAssembly 1.0 Binary Encoder (Test Fixture Builder)
// ---------------------------------------------------------------------------

struct WasmFuncFixture {
    type_idx: u32,
    locals: Vec<(u32, WasmValType)>,
    body: Vec<u8>,
}

struct WasmBuilder {
    types: Vec<(Vec<WasmValType>, Vec<WasmValType>)>,
    imports: Vec<(String, String, u32)>,
    funcs: Vec<WasmFuncFixture>,
    memory: Option<(u32, Option<u32>)>,
    exports: Vec<(String, u8, u32)>,
    data_segments: Vec<(u32, Vec<u8>)>,
}

impl WasmBuilder {
    fn create() -> Self {
        Self {
            types: Vec::new(),
            imports: Vec::new(),
            funcs: Vec::new(),
            memory: None,
            exports: Vec::new(),
            data_segments: Vec::new(),
        }
    }

    fn add_type(&mut self, params: &[WasmValType], results: &[WasmValType]) -> u32 {
        let idx = self.types.len() as u32;
        self.types.push((params.to_vec(), results.to_vec()));
        idx
    }

    fn add_import(&mut self, module: &str, name: &str, type_idx: u32) -> u32 {
        let idx = self.imports.len() as u32;
        self.imports.push((module.to_string(), name.to_string(), type_idx));
        idx
    }

    fn add_func(&mut self, type_idx: u32, locals: Vec<(u32, WasmValType)>, body: Vec<u8>) -> u32 {
        let idx = (self.imports.len() + self.funcs.len()) as u32;
        self.funcs.push(WasmFuncFixture { type_idx, locals, body });
        idx
    }

    fn set_memory(&mut self, min_pages: u32, max_pages: Option<u32>) {
        self.memory = Some((min_pages, max_pages));
    }

    fn export_func(&mut self, name: &str, func_idx: u32) {
        self.exports.push((name.to_string(), 0x00, func_idx));
    }

    fn export_memory(&mut self, name: &str) {
        self.exports.push((name.to_string(), 0x02, 0));
    }

    fn add_data(&mut self, offset: u32, bytes: &[u8]) {
        self.data_segments.push((offset, bytes.to_vec()));
    }

    fn finish(self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00]);

        // Section 1: Type
        if !self.types.is_empty() {
            let mut sec = Vec::new();
            write_u32_leb(&mut sec, self.types.len() as u32);
            for (params, results) in &self.types {
                sec.push(0x60);
                write_u32_leb(&mut sec, params.len() as u32);
                for &p in params {
                    sec.push(encode_val_type(p));
                }
                write_u32_leb(&mut sec, results.len() as u32);
                for &r in results {
                    sec.push(encode_val_type(r));
                }
            }
            write_section(&mut out, 1, &sec);
        }

        // Section 2: Import
        if !self.imports.is_empty() {
            let mut sec = Vec::new();
            write_u32_leb(&mut sec, self.imports.len() as u32);
            for (module, name, type_idx) in &self.imports {
                write_name(&mut sec, module);
                write_name(&mut sec, name);
                sec.push(0x00);
                write_u32_leb(&mut sec, *type_idx);
            }
            write_section(&mut out, 2, &sec);
        }

        // Section 3: Function
        if !self.funcs.is_empty() {
            let mut sec = Vec::new();
            write_u32_leb(&mut sec, self.funcs.len() as u32);
            for func in &self.funcs {
                write_u32_leb(&mut sec, func.type_idx);
            }
            write_section(&mut out, 3, &sec);
        }

        // Section 5: Memory
        if let Some((min_pages, max_pages)) = self.memory {
            let mut sec = Vec::new();
            write_u32_leb(&mut sec, 1);
            match max_pages {
                Some(max) => {
                    sec.push(0x01);
                    write_u32_leb(&mut sec, min_pages);
                    write_u32_leb(&mut sec, max);
                }
                None => {
                    sec.push(0x00);
                    write_u32_leb(&mut sec, min_pages);
                }
            }
            write_section(&mut out, 5, &sec);
        }

        // Section 7: Export
        if !self.exports.is_empty() {
            let mut sec = Vec::new();
            write_u32_leb(&mut sec, self.exports.len() as u32);
            for (name, kind, idx) in &self.exports {
                write_name(&mut sec, name);
                sec.push(*kind);
                write_u32_leb(&mut sec, *idx);
            }
            write_section(&mut out, 7, &sec);
        }

        // Section 10: Code
        if !self.funcs.is_empty() {
            let mut sec = Vec::new();
            write_u32_leb(&mut sec, self.funcs.len() as u32);
            for func in &self.funcs {
                let mut func_bytes = Vec::new();
                write_u32_leb(&mut func_bytes, func.locals.len() as u32);
                for &(count, vt) in &func.locals {
                    write_u32_leb(&mut func_bytes, count);
                    func_bytes.push(encode_val_type(vt));
                }
                func_bytes.extend_from_slice(&func.body);
                func_bytes.push(0x0b); // end function
                write_u32_leb(&mut sec, func_bytes.len() as u32);
                sec.extend_from_slice(&func_bytes);
            }
            write_section(&mut out, 10, &sec);
        }

        // Section 11: Data
        if !self.data_segments.is_empty() {
            let mut sec = Vec::new();
            write_u32_leb(&mut sec, self.data_segments.len() as u32);
            for (offset, bytes) in &self.data_segments {
                sec.push(0x00); // active segment for memory 0
                sec.push(0x41); // i32.const
                write_i32_leb(&mut sec, *offset as i32);
                sec.push(0x0b); // end const expr
                write_u32_leb(&mut sec, bytes.len() as u32);
                sec.extend_from_slice(bytes);
            }
            write_section(&mut out, 11, &sec);
        }

        out
    }
}

fn encode_val_type(vt: WasmValType) -> u8 {
    match vt {
        WasmValType::I32 => 0x7f,
        WasmValType::I64 => 0x7e,
        WasmValType::F32 => 0x7d,
        WasmValType::F64 => 0x7c,
    }
}

fn write_section(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    write_u32_leb(out, payload.len() as u32);
    out.extend_from_slice(payload);
}

fn write_name(out: &mut Vec<u8>, s: &str) {
    write_u32_leb(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn write_u32_leb(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

fn write_i32_leb(out: &mut Vec<u8>, mut v: i32) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && (byte & 0x40) == 0) || (v == -1 && (byte & 0x40) != 0);
        if done {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn push_i32_const(body: &mut Vec<u8>, v: i32) {
    body.push(0x41);
    write_i32_leb(body, v);
}

fn push_i64_const(body: &mut Vec<u8>, v: i64) {
    body.push(0x42);
    let mut val = v;
    loop {
        let byte = (val & 0x7f) as u8;
        val >>= 7;
        let done = (val == 0 && (byte & 0x40) == 0) || (val == -1 && (byte & 0x40) != 0);
        if done {
            body.push(byte);
            break;
        }
        body.push(byte | 0x80);
    }
}

fn push_call(body: &mut Vec<u8>, func_idx: u32) {
    body.push(0x10);
    write_u32_leb(body, func_idx);
}

fn push_local_get(body: &mut Vec<u8>, idx: u32) {
    body.push(0x20);
    write_u32_leb(body, idx);
}

fn push_local_set(body: &mut Vec<u8>, idx: u32) {
    body.push(0x21);
    write_u32_leb(body, idx);
}

fn push_i32_store(body: &mut Vec<u8>, offset: u32) {
    body.push(0x36);
    write_u32_leb(body, 2); // align 4
    write_u32_leb(body, offset);
}

fn push_i32_load(body: &mut Vec<u8>, offset: u32) {
    body.push(0x28);
    write_u32_leb(body, 2); // align 4
    write_u32_leb(body, offset);
}

fn push_i64_load(body: &mut Vec<u8>, offset: u32) {
    body.push(0x29);
    write_u32_leb(body, 3); // align 8
    write_u32_leb(body, offset);
}

// ---------------------------------------------------------------------------
// Real WASM Binary Module Builders
// ---------------------------------------------------------------------------

/// Builds a realistic `build.rs`-style codegen WASM module that:
/// 1. Calls `wasi_snapshot_preview1::clock_time_get(0, 0, time_ptr)` and asserts the returned
///    timestamp equals `VIRTUAL_EPOCH_NS` (0), trapping via `unreachable` if non-zero.
/// 2. Calls `wasi_snapshot_preview1::clock_time_get(1, 0, time2_ptr)` to verify monotonic stepping.
/// 3. Calls `wasi_snapshot_preview1::environ_sizes_get` & `environ_get` to read deterministic
///    sorted declared environment pairs.
/// 4. Calls `mantle::mantle_vfs_read("spec/crate_abi.txt", ...)` to read the build input from the
///    read-only in-memory VFS.
/// 5. Emits generated Rust source code to both `fd 1` (stdout) and `fd 3` (codegen buffer) via
///    `wasi_snapshot_preview1::fd_write`.
fn build_codegen_build_script_wasm() -> Vec<u8> {
    use WasmValType::I32;
    use WasmValType::I64;
    let mut b = WasmBuilder::create();

    let t_fd_write = b.add_type(&[I32, I32, I32, I32], &[I32]);
    let t_clock = b.add_type(&[I32, I64, I32], &[I32]);
    let t_env = b.add_type(&[I32, I32], &[I32]);
    let t_vfs = b.add_type(&[I32, I32, I32, I32], &[I32]);
    let t_start = b.add_type(&[], &[]);

    let fn_fd_write = b.add_import("wasi_snapshot_preview1", "fd_write", t_fd_write);
    let fn_clock = b.add_import("wasi_snapshot_preview1", "clock_time_get", t_clock);
    let fn_env_sizes = b.add_import("wasi_snapshot_preview1", "environ_sizes_get", t_env);
    let fn_env_get = b.add_import("wasi_snapshot_preview1", "environ_get", t_env);
    let fn_vfs_read = b.add_import("mantle", "mantle_vfs_read", t_vfs);

    b.set_memory(1, Some(2));
    b.export_memory("memory");

    // Static memory layout:
    // 0x0100: VFS path "spec/crate_abi.txt"
    // 0x0200: Rust header "// generated by mantle.deterministic-wasi.v1\npub const ABI_SPEC: &str = \""
    // 0x0300: Rust mid    "\";\npub const PINNED_EPOCH_NS: u64 = 0;\npub const ENV_COUNT: usize = "
    // 0x0400: Rust tail   ";\n"
    // 0x0500: clock_time_get #0 output (8 bytes)
    // 0x0510: clock_time_get #1 output (8 bytes)
    // 0x0520: env_count (4 bytes)
    // 0x0524: env_buf_size (4 bytes)
    // 0x0540: env_ptrs (64 bytes)
    // 0x0600: env_buf (512 bytes)
    // 0x0900: vfs_read output buffer (512 bytes)
    // 0x0b00: single ASCII digit buffer for env_count (1 byte)
    // 0x0c00: iovec array (4 entries * 8 bytes = 32 bytes)
    // 0x0d00: nwritten (4 bytes)
    let vfs_path = b"spec/crate_abi.txt";
    let header = b"// generated by mantle.deterministic-wasi.v1\npub const ABI_SPEC: &str = \"";
    let mid = b"\";\npub const PINNED_EPOCH_NS: u64 = 0;\npub const ENV_COUNT: usize = ";
    let tail = b";\n";

    b.add_data(0x0100, vfs_path);
    b.add_data(0x0200, header);
    b.add_data(0x0300, mid);
    b.add_data(0x0400, tail);

    // Locals: 0 = vfs_len (i32)
    let mut body = Vec::new();

    // 1. clock_time_get(0, 0, 0x0500) -> verify == 0
    push_i32_const(&mut body, 0);
    push_i64_const(&mut body, 0);
    push_i32_const(&mut body, 0x0500);
    push_call(&mut body, fn_clock);
    body.push(0x1a); // drop errno

    // Assert *(u64*)0x0500 == 0
    push_i32_const(&mut body, 0x0500);
    push_i64_load(&mut body, 0);
    push_i64_const(&mut body, VIRTUAL_EPOCH_NS as i64);
    body.push(0x52); // i64.ne
    body.push(0x04); // if
    body.push(0x40); // empty block type
    body.push(0x00); // unreachable
    body.push(0x0b); // end if

    // 2. clock_time_get(1, 0, 0x0510) -> monotonic step check
    push_i32_const(&mut body, 1);
    push_i64_const(&mut body, 0);
    push_i32_const(&mut body, 0x0510);
    push_call(&mut body, fn_clock);
    body.push(0x1a); // drop errno

    // 3. environ_sizes_get(0x0520, 0x0524) + environ_get(0x0540, 0x0600)
    push_i32_const(&mut body, 0x0520);
    push_i32_const(&mut body, 0x0524);
    push_call(&mut body, fn_env_sizes);
    body.push(0x1a);

    push_i32_const(&mut body, 0x0540);
    push_i32_const(&mut body, 0x0600);
    push_call(&mut body, fn_env_get);
    body.push(0x1a);

    // Store ASCII digit ('0' + env_count) at 0x0b00
    push_i32_const(&mut body, 0x0b00);
    push_i32_const(&mut body, 0x0520);
    push_i32_load(&mut body, 0);
    push_i32_const(&mut body, i32::from(b'0'));
    body.push(0x6a); // i32.add
    body.push(0x3a); // i32.store8
    write_u32_leb(&mut body, 0);
    write_u32_leb(&mut body, 0);

    // 4. local0 = mantle_vfs_read(0x0100, vfs_path.len(), 0x0900, 512)
    push_i32_const(&mut body, 0x0100);
    push_i32_const(&mut body, vfs_path.len() as i32);
    push_i32_const(&mut body, 0x0900);
    push_i32_const(&mut body, 512);
    push_call(&mut body, fn_vfs_read);
    push_local_set(&mut body, 0);

    // Assert vfs_len >= 0
    push_local_get(&mut body, 0);
    push_i32_const(&mut body, 0);
    body.push(0x48); // i32.lt_s
    body.push(0x04);
    body.push(0x40);
    body.push(0x00); // unreachable
    body.push(0x0b);

    // 5. Populate 4 ciovecs at 0x0c00:
    // iov[0] = (0x0200, header.len())
    push_i32_const(&mut body, 0x0c00);
    push_i32_const(&mut body, 0x0200);
    push_i32_store(&mut body, 0);
    push_i32_const(&mut body, 0x0c00);
    push_i32_const(&mut body, header.len() as i32);
    push_i32_store(&mut body, 4);

    // iov[1] = (0x0900, local0)
    push_i32_const(&mut body, 0x0c08);
    push_i32_const(&mut body, 0x0900);
    push_i32_store(&mut body, 0);
    push_i32_const(&mut body, 0x0c08);
    push_local_get(&mut body, 0);
    push_i32_store(&mut body, 4);

    // iov[2] = (0x0300, mid.len())
    push_i32_const(&mut body, 0x0c10);
    push_i32_const(&mut body, 0x0300);
    push_i32_store(&mut body, 0);
    push_i32_const(&mut body, 0x0c10);
    push_i32_const(&mut body, mid.len() as i32);
    push_i32_store(&mut body, 4);

    // iov[3] = (0x0b00, 1)
    push_i32_const(&mut body, 0x0c18);
    push_i32_const(&mut body, 0x0b00);
    push_i32_store(&mut body, 0);
    push_i32_const(&mut body, 0x0c18);
    push_i32_const(&mut body, 1);
    push_i32_store(&mut body, 4);

    // iov[4] = (0x0400, tail.len())
    push_i32_const(&mut body, 0x0c20);
    push_i32_const(&mut body, 0x0400);
    push_i32_store(&mut body, 0);
    push_i32_const(&mut body, 0x0c20);
    push_i32_const(&mut body, tail.len() as i32);
    push_i32_store(&mut body, 4);

    // Write generated Rust code to stdout (fd = 1)
    push_i32_const(&mut body, 1);
    push_i32_const(&mut body, 0x0c00);
    push_i32_const(&mut body, 5);
    push_i32_const(&mut body, 0x0d00);
    push_call(&mut body, fn_fd_write);
    body.push(0x1a);

    // Also emit identical codegen payload to dedicated codegen channel (fd = 3)
    push_i32_const(&mut body, 3);
    push_i32_const(&mut body, 0x0c00);
    push_i32_const(&mut body, 5);
    push_i32_const(&mut body, 0x0d00);
    push_call(&mut body, fn_fd_write);
    body.push(0x1a);

    let start_idx = b.add_func(t_start, vec![(1, I32)], body);
    b.export_func("_start", start_idx);
    b.finish()
}

/// Builds a WASM module exporting every `f32` and `f64` arithmetic/unary/conversion
/// instruction for canonical NaN normalization testing.
fn build_nan_normalization_wasm() -> Vec<u8> {
    use WasmValType::F32;
    use WasmValType::F64;
    let mut b = WasmBuilder::create();

    let t_f32_bin = b.add_type(&[F32, F32], &[F32]);
    let t_f32_un = b.add_type(&[F32], &[F32]);
    let t_f64_bin = b.add_type(&[F64, F64], &[F64]);
    let t_f64_un = b.add_type(&[F64], &[F64]);
    let t_demote = b.add_type(&[F64], &[F32]);
    let t_promote = b.add_type(&[F32], &[F64]);

    let f32_bin_ops: &[(&str, u8)] = &[
        ("f32_add", 0x92),
        ("f32_sub", 0x93),
        ("f32_mul", 0x94),
        ("f32_div", 0x95),
        ("f32_min", 0x96),
        ("f32_max", 0x97),
        ("f32_copysign", 0x98),
    ];
    for &(name, op) in f32_bin_ops {
        let idx = b.add_func(t_f32_bin, vec![], vec![0x20, 0, 0x20, 1, op]);
        b.export_func(name, idx);
    }

    let f32_un_ops: &[(&str, u8)] = &[
        ("f32_abs", 0x8b),
        ("f32_neg", 0x8c),
        ("f32_ceil", 0x8d),
        ("f32_floor", 0x8e),
        ("f32_trunc", 0x8f),
        ("f32_nearest", 0x90),
        ("f32_sqrt", 0x91),
    ];
    for &(name, op) in f32_un_ops {
        let idx = b.add_func(t_f32_un, vec![], vec![0x20, 0, op]);
        b.export_func(name, idx);
    }

    let f64_bin_ops: &[(&str, u8)] = &[
        ("f64_add", 0xa0),
        ("f64_sub", 0xa1),
        ("f64_mul", 0xa2),
        ("f64_div", 0xa3),
        ("f64_min", 0xa4),
        ("f64_max", 0xa5),
        ("f64_copysign", 0xa6),
    ];
    for &(name, op) in f64_bin_ops {
        let idx = b.add_func(t_f64_bin, vec![], vec![0x20, 0, 0x20, 1, op]);
        b.export_func(name, idx);
    }

    let f64_un_ops: &[(&str, u8)] = &[
        ("f64_abs", 0x99),
        ("f64_neg", 0x9a),
        ("f64_ceil", 0x9b),
        ("f64_floor", 0x9c),
        ("f64_trunc", 0x9d),
        ("f64_nearest", 0x9e),
        ("f64_sqrt", 0x9f),
    ];
    for &(name, op) in f64_un_ops {
        let idx = b.add_func(t_f64_un, vec![], vec![0x20, 0, op]);
        b.export_func(name, idx);
    }

    let demote_idx = b.add_func(t_demote, vec![], vec![0x20, 0, 0xb6]);
    b.export_func("f32_demote_f64", demote_idx);

    let promote_idx = b.add_func(t_promote, vec![], vec![0x20, 0, 0xbb]);
    b.export_func("f64_promote_f32", promote_idx);

    b.finish()
}

/// Builds a WASM module invoking `wasi_snapshot_preview1::random_get(0x100, 32)`
/// and writing the 32 bytes to stdout via `fd_write`.
fn build_random_get_wasm() -> Vec<u8> {
    use WasmValType::I32;
    let mut b = WasmBuilder::create();

    let t_random = b.add_type(&[I32, I32], &[I32]);
    let t_fd_write = b.add_type(&[I32, I32, I32, I32], &[I32]);
    let t_start = b.add_type(&[], &[]);

    let fn_random = b.add_import("wasi_snapshot_preview1", "random_get", t_random);
    let fn_fd_write = b.add_import("wasi_snapshot_preview1", "fd_write", t_fd_write);

    b.set_memory(1, Some(1));
    b.export_memory("memory");

    // Pre-seed iov at 0x0200 pointing to (0x0100, 32)
    let mut iov = Vec::new();
    iov.extend_from_slice(&0x0100_u32.to_le_bytes());
    iov.extend_from_slice(&32_u32.to_le_bytes());
    b.add_data(0x0200, &iov);

    let mut body = Vec::new();
    push_i32_const(&mut body, 0x0100);
    push_i32_const(&mut body, 32);
    push_call(&mut body, fn_random);
    body.push(0x1a);

    push_i32_const(&mut body, 1);
    push_i32_const(&mut body, 0x0200);
    push_i32_const(&mut body, 1);
    push_i32_const(&mut body, 0x0210);
    push_call(&mut body, fn_fd_write);
    body.push(0x1a);

    let start = b.add_func(t_start, vec![], body);
    b.export_func("_start", start);
    b.finish()
}

/// Builds an infinite-loop WASM module (`loop { br 0 }`).
fn build_infinite_loop_wasm() -> Vec<u8> {
    let mut b = WasmBuilder::create();
    let t = b.add_type(&[], &[]);
    let body = vec![
        0x03, 0x40, // loop (empty)
        0x0c, 0x00, // br 0
        0x0b, // end loop
    ];
    let f = b.add_func(t, vec![], body);
    b.export_func("_start", f);
    b.finish()
}

/// Builds a WASM module attempting an out-of-bounds `i32.load` past 1 memory page (65536).
fn build_oob_memory_wasm() -> Vec<u8> {
    let mut b = WasmBuilder::create();
    let t = b.add_type(&[], &[WasmValType::I32]);
    b.set_memory(1, Some(1));
    let mut body = Vec::new();
    push_i32_const(&mut body, 65_534); // 4-byte load spans 65534..65538 > 65536
    push_i32_load(&mut body, 0);
    let f = b.add_func(t, vec![], body);
    b.export_func("oob_read", f);
    b.finish()
}

/// Builds a WASM module attempting to import a disallowed host socket/filesystem function.
fn build_unknown_import_wasm(module: &str, name: &str) -> Vec<u8> {
    let mut b = WasmBuilder::create();
    let t = b.add_type(&[WasmValType::I32], &[WasmValType::I32]);
    let _ = b.add_import(module, name, t);
    let t_start = b.add_type(&[], &[]);
    let f = b.add_func(t_start, vec![], vec![]);
    b.export_func("_start", f);
    b.finish()
}

/// Builds a WASM module with recursive Fibonacci (`if`/`else`/`call`/`return`)
/// and iterative loop summation (`block`/`loop`/`br`/`br_if`).
fn build_control_flow_wasm() -> Vec<u8> {
    use WasmValType::I32;
    let mut b = WasmBuilder::create();
    let t_i32_to_i32 = b.add_type(&[I32], &[I32]);

    // func 0: fib(n): if n <= 1 { return n } else { fib(n-1) + fib(n-2) }
    let mut fib_body = Vec::new();
    push_local_get(&mut fib_body, 0);
    push_i32_const(&mut fib_body, 1);
    fib_body.push(0x4c); // i32.le_s
    fib_body.push(0x04); // if (result i32)
    fib_body.push(0x7f);
    push_local_get(&mut fib_body, 0);
    fib_body.push(0x05); // else
    push_local_get(&mut fib_body, 0);
    push_i32_const(&mut fib_body, 1);
    fib_body.push(0x6b); // i32.sub
    push_call(&mut fib_body, 0);
    push_local_get(&mut fib_body, 0);
    push_i32_const(&mut fib_body, 2);
    fib_body.push(0x6b); // i32.sub
    push_call(&mut fib_body, 0);
    fib_body.push(0x6a); // i32.add
    fib_body.push(0x0b); // end if
    let fib_idx = b.add_func(t_i32_to_i32, vec![], fib_body);
    b.export_func("fib", fib_idx);

    // func 1: sum_to(n): local1 = acc, local2 = i; block { loop { if i > n br 1; acc += i; i += 1; br 0
    // } }; acc
    let mut sum_body = vec![
        0x02, 0x40, // block (empty)
        0x03, 0x40, // loop (empty)
    ];
    push_local_get(&mut sum_body, 2); // i
    push_local_get(&mut sum_body, 0); // n
    sum_body.push(0x4a); // i32.gt_s
    sum_body.push(0x0d); // br_if 1 (break block)
    sum_body.push(0x01);
    push_local_get(&mut sum_body, 1); // acc
    push_local_get(&mut sum_body, 2); // i
    sum_body.push(0x6a); // i32.add
    push_local_set(&mut sum_body, 1);
    push_local_get(&mut sum_body, 2); // i
    push_i32_const(&mut sum_body, 1);
    sum_body.push(0x6a); // i32.add
    push_local_set(&mut sum_body, 2);
    sum_body.push(0x0c); // br 0 (continue loop)
    sum_body.push(0x00);
    sum_body.push(0x0b); // end loop
    sum_body.push(0x0b); // end block
    push_local_get(&mut sum_body, 1);
    let sum_idx = b.add_func(t_i32_to_i32, vec![(2, I32)], sum_body);
    b.export_func("sum_to", sum_idx);

    b.finish()
}

// ---------------------------------------------------------------------------
// Integration Proof Tests
// ---------------------------------------------------------------------------

#[test]
fn deterministic_codegen_100_runs_bit_identical() {
    let wasm = build_codegen_build_script_wasm();
    let cfg = DeterministicWasiConfig::strict_pure()
        .with_env("TARGET", "wasm32-wasip1")
        .with_env("CARGO_PKG_NAME", "mantle-demo")
        .with_env("PROFILE", "release")
        .with_vfs_file("spec/crate_abi.txt", b"mantle-abi-v42".to_vec());

    let baseline = execute_deterministic_wasi_start(&wasm, &cfg).expect("baseline execution");
    assert_eq!(baseline.schema(), DETERMINISTIC_WASI_SCHEMA_V1);
    assert_eq!(baseline.exit_code(), 0);
    assert!(baseline.verify_digest_integrity());

    let expected_code = "// generated by mantle.deterministic-wasi.v1\npub const ABI_SPEC: &str = \"mantle-abi-v42\";\npub const PINNED_EPOCH_NS: u64 = 0;\npub const ENV_COUNT: usize = 3;\n";
    assert_eq!(baseline.stdout_utf8().expect("utf8 stdout"), expected_code);
    assert_eq!(baseline.codegen_utf8().expect("utf8 codegen"), expected_code);

    // Verify clock_time_get call #0 returned pinned 0 and call #1 returned 1.
    let clock_timestamps: Vec<u64> = baseline
        .host_calls()
        .iter()
        .filter_map(|e| match e {
            WasiHostTranscriptEntry::ClockTimeGet { timestamp_ns, .. } => Some(*timestamp_ns),
            _ => None,
        })
        .collect();
    assert_eq!(clock_timestamps, vec![0, 1]);

    for run in 0..100 {
        let witness = execute_deterministic_wasi_start(&wasm, &cfg).expect("repeated run");
        assert!(witness.verify_digest_integrity());
        assert_eq!(witness.stdout(), baseline.stdout(), "stdout drifted on run {run}");
        assert_eq!(witness.codegen_output(), baseline.codegen_output(), "codegen drifted on run {run}");
        assert_eq!(
            witness.transcript_blake3_hex(),
            baseline.transcript_blake3_hex(),
            "transcript digest drifted on run {run}"
        );
        assert_eq!(witness.witness_digest_hex(), baseline.witness_digest_hex(), "witness digest drifted on run {run}");
        assert_eq!(witness.fuel_consumed(), baseline.fuel_consumed());
    }
}

#[test]
fn canonical_ieee754_nan_normalization_all_ops() {
    let wasm = build_nan_normalization_wasm();
    let cfg = DeterministicWasiConfig::strict_pure();

    // Exotic signaling and negative-payload NaNs that diverge across x86 vs ARM.
    let f32_nans: &[u32] = &[
        0x7f80_0001, // positive signaling NaN
        0xffc0_1234, // negative quiet NaN with payload
        0xff80_beef, // negative signaling NaN with payload
    ];
    let f64_nans: &[u64] = &[
        0x7ff0_0000_0000_0001, // positive signaling NaN
        0xfff8_dead_beef_cafe, // negative quiet NaN with payload
        0xfff0_1234_5678_9abc, // negative signaling NaN with payload
    ];

    let f32_bin = [
        "f32_add",
        "f32_sub",
        "f32_mul",
        "f32_div",
        "f32_min",
        "f32_max",
        "f32_copysign",
    ];
    let f32_un = [
        "f32_abs",
        "f32_neg",
        "f32_ceil",
        "f32_floor",
        "f32_trunc",
        "f32_nearest",
        "f32_sqrt",
    ];
    let f64_bin = [
        "f64_add",
        "f64_sub",
        "f64_mul",
        "f64_div",
        "f64_min",
        "f64_max",
        "f64_copysign",
    ];
    let f64_un = [
        "f64_abs",
        "f64_neg",
        "f64_ceil",
        "f64_floor",
        "f64_trunc",
        "f64_nearest",
        "f64_sqrt",
    ];

    let one_f32 = WasmVal::from_f32_bits(1.0_f32.to_bits());
    let one_f64 = WasmVal::from_f64_bits(1.0_f64.to_bits());

    for &nan_bits in f32_nans {
        let nan_val = WasmVal::from_f32_bits(nan_bits);
        for op in f32_bin {
            let w = execute_deterministic_wasi(&wasm, op, &[nan_val, one_f32], &cfg).expect("f32 bin op");
            assert_eq!(
                w.return_values()[0].as_f32_bits(),
                Some(CANONICAL_F32_NAN_BITS),
                "{op} failed to canonicalize f32 NaN 0x{nan_bits:08x}"
            );
            assert!(w.nan_normalizations() >= 1);
        }
        for op in f32_un {
            let w = execute_deterministic_wasi(&wasm, op, &[nan_val], &cfg).expect("f32 un op");
            assert_eq!(
                w.return_values()[0].as_f32_bits(),
                Some(CANONICAL_F32_NAN_BITS),
                "{op} failed to canonicalize f32 NaN 0x{nan_bits:08x}"
            );
            assert!(w.nan_normalizations() >= 1);
        }
        let promoted = execute_deterministic_wasi(&wasm, "f64_promote_f32", &[nan_val], &cfg).expect("prom");
        assert_eq!(promoted.return_values()[0].as_f64_bits(), Some(CANONICAL_F64_NAN_BITS));
    }

    for &nan_bits in f64_nans {
        let nan_val = WasmVal::from_f64_bits(nan_bits);
        for op in f64_bin {
            let w = execute_deterministic_wasi(&wasm, op, &[nan_val, one_f64], &cfg).expect("f64 bin op");
            assert_eq!(
                w.return_values()[0].as_f64_bits(),
                Some(CANONICAL_F64_NAN_BITS),
                "{op} failed to canonicalize f64 NaN 0x{nan_bits:016x}"
            );
            assert!(w.nan_normalizations() >= 1);
        }
        for op in f64_un {
            let w = execute_deterministic_wasi(&wasm, op, &[nan_val], &cfg).expect("f64 un op");
            assert_eq!(
                w.return_values()[0].as_f64_bits(),
                Some(CANONICAL_F64_NAN_BITS),
                "{op} failed to canonicalize f64 NaN 0x{nan_bits:016x}"
            );
            assert!(w.nan_normalizations() >= 1);
        }
        let demoted = execute_deterministic_wasi(&wasm, "f32_demote_f64", &[nan_val], &cfg).expect("demote");
        assert_eq!(demoted.return_values()[0].as_f32_bits(), Some(CANONICAL_F32_NAN_BITS));
    }

    // Arithmetic-generated NaN: 0.0 / 0.0 and sqrt(-1.0)
    let zero_f32 = WasmVal::from_f32_bits(0.0_f32.to_bits());
    let neg_one_f64 = WasmVal::from_f64_bits((-1.0_f64).to_bits());
    let div_nan = execute_deterministic_wasi(&wasm, "f32_div", &[zero_f32, zero_f32], &cfg).expect("0/0");
    assert_eq!(div_nan.return_values()[0].as_f32_bits(), Some(CANONICAL_F32_NAN_BITS));
    let sqrt_nan = execute_deterministic_wasi(&wasm, "f64_sqrt", &[neg_one_f64], &cfg).expect("sqrt(-1)");
    assert_eq!(sqrt_nan.return_values()[0].as_f64_bits(), Some(CANONICAL_F64_NAN_BITS));
}

#[test]
fn entropy_policy_strict_pure_denied_vs_seeded_deterministic_100_runs() {
    let wasm = build_random_get_wasm();

    // StrictPure MUST fail closed with EntropyDenied.
    let strict_cfg = DeterministicWasiConfig::strict_pure();
    let err = execute_deterministic_wasi_start(&wasm, &strict_cfg).expect_err("StrictPure must reject random_get");
    assert_eq!(err, DeterministicWasiError::EntropyDenied);

    // SeededDeterministic MUST yield 100/100 bit-identical 32-byte random streams.
    let seeded_cfg =
        DeterministicWasiConfig::seeded_deterministic().with_vfs_file("seed/input.txt", b"seed-v1".to_vec());
    let first = execute_deterministic_wasi_start(&wasm, &seeded_cfg).expect("seeded run 0");
    assert_eq!(first.entropy_policy(), WasiEntropyPolicy::SeededDeterministic);
    assert_eq!(first.stdout().len(), 32);
    assert_ne!(first.stdout(), &[0u8; 32]);

    for run in 1..100 {
        let next = execute_deterministic_wasi_start(&wasm, &seeded_cfg).expect("seeded run");
        assert_eq!(next.stdout(), first.stdout(), "SeededDeterministic random_get drifted on run {run}");
        assert_eq!(next.transcript_blake3_hex(), first.transcript_blake3_hex());
    }

    // Mutating VFS content MUST change the derived deterministic stream.
    let altered_cfg =
        DeterministicWasiConfig::seeded_deterministic().with_vfs_file("seed/input.txt", b"seed-v2".to_vec());
    let altered = execute_deterministic_wasi_start(&wasm, &altered_cfg).expect("altered vfs");
    assert_ne!(altered.stdout(), first.stdout());
}

#[test]
fn fail_closed_fuel_oob_unknown_import_and_malformed_binaries() {
    // 1. Infinite loop -> FuelExhausted
    let inf_wasm = build_infinite_loop_wasm();
    let low_fuel_cfg = DeterministicWasiConfig::strict_pure().with_fuel_limit(500);
    let fuel_err =
        execute_deterministic_wasi_start(&inf_wasm, &low_fuel_cfg).expect_err("infinite loop must exhaust fuel");
    assert_eq!(fuel_err, DeterministicWasiError::FuelExhausted { limit: 500 });

    // 2. Out-of-bounds memory access -> MemoryOutOfBounds
    let oob_wasm = build_oob_memory_wasm();
    let cfg = DeterministicWasiConfig::strict_pure();
    let oob_err = execute_deterministic_wasi(&oob_wasm, "oob_read", &[], &cfg).expect_err("OOB load must trap");
    assert!(matches!(oob_err, DeterministicWasiError::MemoryOutOfBounds {
        addr: 65_534,
        len: 4,
        memory_len: 65_536
    }));

    // 3. Unknown host imports (network socket + host filesystem open) -> UnknownHostImport
    let sock_wasm = build_unknown_import_wasm("wasi_snapshot_preview1", "sock_accept");
    let sock_err = execute_deterministic_wasi_start(&sock_wasm, &cfg).expect_err("sock_accept must be denied");
    assert_eq!(sock_err, DeterministicWasiError::UnknownHostImport {
        module: "wasi_snapshot_preview1".to_string(),
        name: "sock_accept".to_string(),
    });

    let fs_wasm = build_unknown_import_wasm("wasi_snapshot_preview1", "path_open");
    let fs_err = execute_deterministic_wasi_start(&fs_wasm, &cfg).expect_err("path_open must be denied");
    assert_eq!(fs_err, DeterministicWasiError::UnknownHostImport {
        module: "wasi_snapshot_preview1".to_string(),
        name: "path_open".to_string(),
    });

    // 4. Malformed binaries -> clean Err, zero panics
    assert_eq!(
        execute_deterministic_wasi_start(b"NOT_WASM", &cfg).unwrap_err(),
        DeterministicWasiError::InvalidMagic
    );
    assert_eq!(
        execute_deterministic_wasi_start(&[0x00, 0x61, 0x73, 0x6d, 0x02, 0x00, 0x00, 0x00], &cfg).unwrap_err(),
        DeterministicWasiError::UnsupportedVersion(2)
    );
    assert!(matches!(
        execute_deterministic_wasi_start(&[0x00, 0x61, 0x73], &cfg),
        Err(DeterministicWasiError::UnexpectedEof { .. })
    ));
}

#[test]
fn structured_control_flow_recursion_and_loops() {
    let wasm = build_control_flow_wasm();
    let cfg = DeterministicWasiConfig::strict_pure();

    let fib10 = execute_deterministic_wasi(&wasm, "fib", &[WasmVal::I32(10)], &cfg).expect("fib");
    assert_eq!(fib10.return_values(), &[WasmVal::I32(55)]);

    let sum100 = execute_deterministic_wasi(&wasm, "sum_to", &[WasmVal::I32(100)], &cfg).expect("sum_to");
    assert_eq!(sum100.return_values(), &[WasmVal::I32(5050)]);
}

#[test]
fn environ_get_returns_only_sorted_declared_env_zero_host_leak() {
    use WasmValType::I32;
    let mut b = WasmBuilder::create();
    let t_env = b.add_type(&[I32, I32], &[I32]);
    let t_fd_write = b.add_type(&[I32, I32, I32, I32], &[I32]);
    let t_start = b.add_type(&[], &[]);

    let fn_env_sizes = b.add_import("wasi_snapshot_preview1", "environ_sizes_get", t_env);
    let fn_env_get = b.add_import("wasi_snapshot_preview1", "environ_get", t_env);
    let fn_fd_write = b.add_import("wasi_snapshot_preview1", "fd_write", t_fd_write);

    b.set_memory(1, Some(1));
    b.export_memory("memory");

    // 0x0100: count (u32), 0x0104: buf_size (u32)
    // 0x0120: ptrs table, 0x0200: env string buffer
    // 0x0400: iovec (ptr=0x0200, len=*(u32*)0x0104), 0x0410: nwritten
    let mut body = Vec::new();
    push_i32_const(&mut body, 0x0100);
    push_i32_const(&mut body, 0x0104);
    push_call(&mut body, fn_env_sizes);
    body.push(0x1a);

    push_i32_const(&mut body, 0x0120);
    push_i32_const(&mut body, 0x0200);
    push_call(&mut body, fn_env_get);
    body.push(0x1a);

    push_i32_const(&mut body, 0x0400);
    push_i32_const(&mut body, 0x0200);
    push_i32_store(&mut body, 0);

    push_i32_const(&mut body, 0x0400);
    push_i32_const(&mut body, 0x0104);
    push_i32_load(&mut body, 0);
    push_i32_store(&mut body, 4);

    push_i32_const(&mut body, 1);
    push_i32_const(&mut body, 0x0400);
    push_i32_const(&mut body, 1);
    push_i32_const(&mut body, 0x0410);
    push_call(&mut body, fn_fd_write);
    body.push(0x1a);

    let start = b.add_func(t_start, vec![], body);
    b.export_func("_start", start);
    let wasm = b.finish();

    // Insert intentionally unsorted keys; runtime must emit sorted pairs only (zero host env).
    let cfg = DeterministicWasiConfig::strict_pure()
        .with_env("ZETA", "3")
        .with_env("ALPHA", "1")
        .with_env("MIDDLE", "2");

    let witness = execute_deterministic_wasi_start(&wasm, &cfg).expect("env run");
    assert_eq!(witness.stdout(), b"ALPHA=1\0MIDDLE=2\0ZETA=3\0");
    assert!(witness.verify_digest_integrity());
}

#[test]
fn duel_16_deterministic_wasi_proof_suite() {
    let suite_t0 = Instant::now();

    // (a) 100 repeated build.rs-style codegen executions
    let codegen_wasm = build_codegen_build_script_wasm();
    let codegen_cfg = DeterministicWasiConfig::strict_pure()
        .with_env("CARGO_PKG_NAME", "mantle-codegen")
        .with_env("PROFILE", "release")
        .with_env("TARGET", "wasm32-wasip1")
        .with_vfs_file("spec/crate_abi.txt", b"mantle-abi-v42".to_vec());

    let runs = 100usize;
    let mut run_us = Vec::with_capacity(runs);
    let mut baseline_stdout_digest = String::new();
    let mut baseline_transcript_digest = String::new();
    let mut bit_identical_codegen_runs = 0usize;
    let mut codegen_fuel_consumed = 0u64;

    for i in 0..runs {
        let t0 = Instant::now();
        let w = execute_deterministic_wasi_start(&codegen_wasm, &codegen_cfg).expect("duel 16 codegen run");
        let elapsed_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        run_us.push(elapsed_us);
        assert!(w.verify_digest_integrity());
        if i == 0 {
            baseline_stdout_digest = w.stdout_blake3_hex().to_string();
            baseline_transcript_digest = w.transcript_blake3_hex().to_string();
            codegen_fuel_consumed = w.fuel_consumed();
            bit_identical_codegen_runs += 1;
        } else if w.stdout_blake3_hex() == baseline_stdout_digest
            && w.transcript_blake3_hex() == baseline_transcript_digest
        {
            bit_identical_codegen_runs += 1;
        }
    }
    assert_eq!(bit_identical_codegen_runs, runs);

    run_us.sort_by(|a, b| a.total_cmp(b));
    let avg_codegen_us = run_us.iter().sum::<f64>() / (runs as f64);
    let p50_codegen_us = run_us[runs / 2];
    let avg_codegen_ms = avg_codegen_us / 1_000.0;
    let p50_codegen_ms = p50_codegen_us / 1_000.0;

    // (b) Canonical IEEE-754 NaN normalization across all 30 float ops
    let nan_wasm = build_nan_normalization_wasm();
    let nan_cfg = DeterministicWasiConfig::strict_pure();
    let mut nan_ops_verified = 0usize;
    let f32_nan = WasmVal::from_f32_bits(0xffc0_1234);
    let f64_nan = WasmVal::from_f64_bits(0xfff8_dead_beef_cafe);
    let one_f32 = WasmVal::from_f32_bits(1.0_f32.to_bits());
    let one_f64 = WasmVal::from_f64_bits(1.0_f64.to_bits());

    for op in [
        "f32_add",
        "f32_sub",
        "f32_mul",
        "f32_div",
        "f32_min",
        "f32_max",
        "f32_copysign",
    ] {
        let w = execute_deterministic_wasi(&nan_wasm, op, &[f32_nan, one_f32], &nan_cfg).expect("f32 bin");
        assert_eq!(w.return_values()[0].as_f32_bits(), Some(CANONICAL_F32_NAN_BITS));
        nan_ops_verified += 1;
    }
    for op in [
        "f32_abs",
        "f32_neg",
        "f32_ceil",
        "f32_floor",
        "f32_trunc",
        "f32_nearest",
        "f32_sqrt",
    ] {
        let w = execute_deterministic_wasi(&nan_wasm, op, &[f32_nan], &nan_cfg).expect("f32 un");
        assert_eq!(w.return_values()[0].as_f32_bits(), Some(CANONICAL_F32_NAN_BITS));
        nan_ops_verified += 1;
    }
    for op in [
        "f64_add",
        "f64_sub",
        "f64_mul",
        "f64_div",
        "f64_min",
        "f64_max",
        "f64_copysign",
    ] {
        let w = execute_deterministic_wasi(&nan_wasm, op, &[f64_nan, one_f64], &nan_cfg).expect("f64 bin");
        assert_eq!(w.return_values()[0].as_f64_bits(), Some(CANONICAL_F64_NAN_BITS));
        nan_ops_verified += 1;
    }
    for op in [
        "f64_abs",
        "f64_neg",
        "f64_ceil",
        "f64_floor",
        "f64_trunc",
        "f64_nearest",
        "f64_sqrt",
    ] {
        let w = execute_deterministic_wasi(&nan_wasm, op, &[f64_nan], &nan_cfg).expect("f64 un");
        assert_eq!(w.return_values()[0].as_f64_bits(), Some(CANONICAL_F64_NAN_BITS));
        nan_ops_verified += 1;
    }
    let w_dem = execute_deterministic_wasi(&nan_wasm, "f32_demote_f64", &[f64_nan], &nan_cfg).expect("demote");
    assert_eq!(w_dem.return_values()[0].as_f32_bits(), Some(CANONICAL_F32_NAN_BITS));
    nan_ops_verified += 1;
    let w_pro = execute_deterministic_wasi(&nan_wasm, "f64_promote_f32", &[f32_nan], &nan_cfg).expect("promote");
    assert_eq!(w_pro.return_values()[0].as_f64_bits(), Some(CANONICAL_F64_NAN_BITS));
    nan_ops_verified += 1;
    assert_eq!(nan_ops_verified, 30);

    // (c) StrictPure denial + SeededDeterministic 100/100 identical random runs
    let rnd_wasm = build_random_get_wasm();
    let strict_pure_denied =
        matches!(execute_deterministic_wasi_start(&rnd_wasm, &nan_cfg), Err(DeterministicWasiError::EntropyDenied));
    assert!(strict_pure_denied);

    let seeded_cfg =
        DeterministicWasiConfig::seeded_deterministic().with_vfs_file("spec/crate_abi.txt", b"mantle-abi-v42".to_vec());
    let seeded_baseline = execute_deterministic_wasi_start(&rnd_wasm, &seeded_cfg).expect("seeded baseline");
    let mut seeded_identical_runs = 1usize;
    for _ in 1..runs {
        let next = execute_deterministic_wasi_start(&rnd_wasm, &seeded_cfg).expect("seeded run");
        if next.stdout() == seeded_baseline.stdout()
            && next.transcript_blake3_hex() == seeded_baseline.transcript_blake3_hex()
        {
            seeded_identical_runs += 1;
        }
    }
    assert_eq!(seeded_identical_runs, runs);

    // (d) Fail-closed safety gates
    let fuel_exhausted_caught = matches!(
        execute_deterministic_wasi_start(
            &build_infinite_loop_wasm(),
            &DeterministicWasiConfig::strict_pure().with_fuel_limit(500),
        ),
        Err(DeterministicWasiError::FuelExhausted { limit: 500 })
    );
    assert!(fuel_exhausted_caught);

    let oob_memory_caught = matches!(
        execute_deterministic_wasi(&build_oob_memory_wasm(), "oob_read", &[], &nan_cfg),
        Err(DeterministicWasiError::MemoryOutOfBounds { .. })
    );
    assert!(oob_memory_caught);

    let unknown_import_caught = matches!(
        execute_deterministic_wasi_start(&build_unknown_import_wasm("wasi_snapshot_preview1", "sock_accept"), &nan_cfg,),
        Err(DeterministicWasiError::UnknownHostImport { .. })
    );
    assert!(unknown_import_caught);

    let suite_elapsed_ms = suite_t0.elapsed().as_secs_f64() * 1_000.0;

    let payload = json!({
        "schema": DETERMINISTIC_WASI_SCHEMA_V1,
        "codegen_runs_total": runs,
        "codegen_bit_identical_runs": bit_identical_codegen_runs,
        "codegen_stdout_blake3_hex": baseline_stdout_digest,
        "codegen_transcript_blake3_hex": baseline_transcript_digest,
        "codegen_fuel_consumed": codegen_fuel_consumed,
        "codegen_avg_ms": (avg_codegen_ms * 1000.0).round() / 1000.0,
        "codegen_p50_ms": (p50_codegen_ms * 1000.0).round() / 1000.0,
        "codegen_avg_us": (avg_codegen_us * 100.0).round() / 100.0,
        "codegen_p50_us": (p50_codegen_us * 100.0).round() / 100.0,
        "nan_ops_verified": nan_ops_verified,
        "canonical_f32_nan_hex": format!("0x{CANONICAL_F32_NAN_BITS:08x}"),
        "canonical_f64_nan_hex": format!("0x{CANONICAL_F64_NAN_BITS:016x}"),
        "strict_pure_random_denied": strict_pure_denied,
        "seeded_random_runs_total": runs,
        "seeded_random_identical_runs": seeded_identical_runs,
        "fuel_exhausted_caught": fuel_exhausted_caught,
        "oob_memory_caught": oob_memory_caught,
        "unknown_import_caught": unknown_import_caught,
        "suite_elapsed_ms": (suite_elapsed_ms * 1000.0).round() / 1000.0,
    });
    println!("DUEL_16_JSON:{payload}");
}
