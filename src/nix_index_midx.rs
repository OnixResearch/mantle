//! Zero-copy memory-mapped binary package/binary index (`.midx`, schema `MANTLEMIDX01`).
//!
//! Automatically built as an atomic sidecar next to the canonical `nix-index` JSON file
//! (`x86_64-linux.json` -> `x86_64-linux.midx`), keyed by `(src_len, src_mtime_secs,
//! src_mtime_nanos)`. Provides:
//! - O(log n) binary-to-package lookup in <5 us
//! - O(log n) attribute-to-package lookup in <5 us
//! - Sub-millisecond prefix + substring search across 154k+ packages with zero JSON
//!   deserialization.

use std::collections::HashMap;
use std::fs;
use std::fs::File;
use std::io::Write;
use std::ops::Deref;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::path::PathBuf;
use std::time::UNIX_EPOCH;

use crate::errors::RunError;
use crate::nix_index_db::NixIndexMatch;

struct ReadOnlyMmap {
    ptr: *mut libc::c_void,
    len: usize,
}

// SAFETY: Mapping is immutable `PROT_READ | MAP_PRIVATE` and lives until `Drop`.
unsafe impl Send for ReadOnlyMmap {}
unsafe impl Sync for ReadOnlyMmap {}

impl ReadOnlyMmap {
    fn map(file: &File, len: usize) -> Result<Self, RunError> {
        if len == 0 {
            return Err(RunError::Internal("cannot mmap empty midx file".into()));
        }
        let ptr =
            unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_PRIVATE, file.as_raw_fd(), 0) };
        if ptr == libc::MAP_FAILED {
            return Err(RunError::Internal(format!("mmap midx failed: {}", std::io::Error::last_os_error())));
        }
        Ok(Self { ptr, len })
    }
}

impl Deref for ReadOnlyMmap {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len) }
    }
}

impl Drop for ReadOnlyMmap {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.len > 0 {
            unsafe {
                let _ = libc::munmap(self.ptr, self.len);
            }
        }
    }
}

const MIDX_MAGIC: &[u8; 12] = b"MANTLEMIDX02";
const HEADER_SIZE: usize = 84;
const RECORD_SIZE: usize = 24;
const TRIGRAM_ENTRY_SIZE: usize = 12;
const MAX_MIDX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_MIDX_ENTRIES: u32 = 4_000_000;

/// Validated, read-only memory-mapped `.midx` binary index (v2 with trigram inverted index).
pub(crate) struct MidxIndex {
    mmap: ReadOnlyMmap,
    entry_count: usize,
    entries_off: usize,
    bin_order_off: usize,
    attr_order_off: usize,
    str_pool_off: usize,
    trigram_count: usize,
    trigram_table_off: usize,
    postings_off: usize,
}

#[derive(Clone, Copy)]
struct RawRecord {
    bin_off: u32,
    bin_len: u16,
    attr_off: u32,
    attr_len: u16,
    sp_off: u32,
    sp_len: u16,
}

impl MidxIndex {
    /// Sidecar `.midx` path for a given JSON index path.
    pub(crate) fn sidecar_path(json_path: &Path) -> PathBuf {
        json_path.with_extension("midx")
    }

    /// Open an existing `.midx` sidecar if it exists and matches `json_path`'s `(len, mtime)`.
    /// Otherwise build it atomically from `json_path` and open the fresh map.
    pub(crate) fn open_or_build(json_path: &Path) -> Result<Self, RunError> {
        let (src_len, src_mtime_secs, src_mtime_nanos) = file_stat_fingerprint(json_path)?;
        let midx_path = Self::sidecar_path(json_path);
        if let Ok(existing) = Self::open_verified(&midx_path, src_len, src_mtime_secs, src_mtime_nanos) {
            return Ok(existing);
        }
        build_midx_from_json(json_path, &midx_path, src_len, src_mtime_secs, src_mtime_nanos)?;
        Self::open_verified(&midx_path, src_len, src_mtime_secs, src_mtime_nanos)
    }

    fn open_verified(
        midx_path: &Path,
        expected_len: u64,
        expected_secs: u64,
        expected_nanos: u32,
    ) -> Result<Self, RunError> {
        let meta = fs::metadata(midx_path)
            .map_err(|err| RunError::Internal(format!("stat '{}': {err}", midx_path.display())))?;
        if meta.len() < HEADER_SIZE as u64 || meta.len() > MAX_MIDX_BYTES {
            return Err(RunError::Internal("midx file size out of bounds".into()));
        }
        let file = File::open(midx_path)
            .map_err(|err| RunError::Internal(format!("open '{}': {err}", midx_path.display())))?;
        let map_len =
            usize::try_from(meta.len()).map_err(|_| RunError::Internal("midx file length overflow".into()))?;
        let mmap = ReadOnlyMmap::map(&file, map_len)?;
        let bytes: &[u8] = &mmap;
        if bytes.get(0..12) != Some(MIDX_MAGIC.as_slice()) {
            return Err(RunError::Internal("midx magic mismatch".into()));
        }
        let header_err = || RunError::Internal("midx header truncated".into());
        let src_len = read_u64_le(bytes, 12).ok_or_else(header_err)?;
        let src_mtime_secs = read_u64_le(bytes, 20).ok_or_else(header_err)?;
        let src_mtime_nanos = read_u32_le(bytes, 28).ok_or_else(header_err)?;
        if src_len != expected_len || src_mtime_secs != expected_secs || src_mtime_nanos != expected_nanos {
            return Err(RunError::Internal("midx stale relative to source JSON".into()));
        }
        let entry_count_u32 = read_u32_le(bytes, 32).ok_or_else(header_err)?;
        if entry_count_u32 > MAX_MIDX_ENTRIES {
            return Err(RunError::Internal("midx entry count exceeds bound".into()));
        }
        let entry_count = entry_count_u32 as usize;
        let entries_off = usize::try_from(read_u64_le(bytes, 36).ok_or_else(header_err)?)
            .map_err(|_| RunError::Internal("midx entries_off overflow".into()))?;
        let bin_order_off = usize::try_from(read_u64_le(bytes, 44).ok_or_else(header_err)?)
            .map_err(|_| RunError::Internal("midx bin_order_off overflow".into()))?;
        let attr_order_off = usize::try_from(read_u64_le(bytes, 52).ok_or_else(header_err)?)
            .map_err(|_| RunError::Internal("midx attr_order_off overflow".into()))?;
        let str_pool_off = read_u32_le(bytes, 60).ok_or_else(header_err)? as usize;
        let trigram_count = read_u32_le(bytes, 64).ok_or_else(header_err)? as usize;
        let trigram_table_off = usize::try_from(read_u64_le(bytes, 68).ok_or_else(header_err)?)
            .map_err(|_| RunError::Internal("midx trigram_table_off overflow".into()))?;
        let postings_off = usize::try_from(read_u64_le(bytes, 76).ok_or_else(header_err)?)
            .map_err(|_| RunError::Internal("midx postings_off overflow".into()))?;

        let records_bytes = entry_count
            .checked_mul(RECORD_SIZE)
            .ok_or_else(|| RunError::Internal("midx records size overflow".into()))?;
        let order_bytes =
            entry_count.checked_mul(4).ok_or_else(|| RunError::Internal("midx order size overflow".into()))?;
        let trigram_bytes = trigram_count
            .checked_mul(TRIGRAM_ENTRY_SIZE)
            .ok_or_else(|| RunError::Internal("midx trigram size overflow".into()))?;
        let entries_end = entries_off
            .checked_add(records_bytes)
            .ok_or_else(|| RunError::Internal("midx entries end overflow".into()))?;
        let bin_order_end = bin_order_off
            .checked_add(order_bytes)
            .ok_or_else(|| RunError::Internal("midx bin_order end overflow".into()))?;
        let attr_order_end = attr_order_off
            .checked_add(order_bytes)
            .ok_or_else(|| RunError::Internal("midx attr_order end overflow".into()))?;
        let trigram_end = trigram_table_off
            .checked_add(trigram_bytes)
            .ok_or_else(|| RunError::Internal("midx trigram end overflow".into()))?;
        if entries_off < HEADER_SIZE
            || entries_end > bin_order_off
            || bin_order_end > attr_order_off
            || attr_order_end > str_pool_off
            || str_pool_off > trigram_table_off
            || trigram_end > postings_off
            || postings_off > bytes.len()
        {
            return Err(RunError::Internal("midx section bounds invalid".into()));
        }

        Ok(Self {
            mmap,
            entry_count,
            entries_off,
            bin_order_off,
            attr_order_off,
            str_pool_off,
            trigram_count,
            trigram_table_off,
            postings_off,
        })
    }

    #[inline]
    fn record(&self, idx: u32) -> Option<RawRecord> {
        let entry_count_u32 = u32::try_from(self.entry_count).ok()?;
        let base = crunch_rust_cache_core::determinism_proof::validate_midx_record_index(
            idx,
            entry_count_u32,
            self.entries_off,
            RECORD_SIZE,
            self.mmap.len(),
        )?;
        let b: &[u8] = &self.mmap;
        Some(RawRecord {
            bin_off: read_u32_le(b, base)?,
            bin_len: read_u16_le(b, base.checked_add(4)?)?,
            attr_off: read_u32_le(b, base.checked_add(6)?)?,
            attr_len: read_u16_le(b, base.checked_add(10)?)?,
            sp_off: read_u32_le(b, base.checked_add(12)?)?,
            sp_len: read_u16_le(b, base.checked_add(16)?)?,
        })
    }

    #[inline]
    fn pool_str(&self, off: u32, len: u16) -> &str {
        if len == 0 {
            return "";
        }
        let Some(start) = self.str_pool_off.checked_add(off as usize) else {
            return "";
        };
        let Some(end) = start.checked_add(len as usize) else {
            return "";
        };
        let Some(slice) = self.mmap.get(start..end) else {
            return "";
        };
        std::str::from_utf8(slice).unwrap_or("")
    }

    #[inline]
    fn bin_order_at(&self, pos: usize) -> Option<u32> {
        if pos >= self.entry_count {
            return None;
        }
        let off = self.bin_order_off.checked_add(pos.checked_mul(4)?)?;
        let idx = read_u32_le(&self.mmap, off)?;
        ((idx as usize) < self.entry_count).then_some(idx)
    }

    #[inline]
    fn attr_order_at(&self, pos: usize) -> Option<u32> {
        if pos >= self.entry_count {
            return None;
        }
        let off = self.attr_order_off.checked_add(pos.checked_mul(4)?)?;
        let idx = read_u32_le(&self.mmap, off)?;
        ((idx as usize) < self.entry_count).then_some(idx)
    }

    fn materialize_match(&self, idx: u32) -> Option<NixIndexMatch> {
        let rec = self.record(idx)?;
        let sp = self.pool_str(rec.sp_off, rec.sp_len);
        Some(NixIndexMatch {
            binary: self.pool_str(rec.bin_off, rec.bin_len).to_string(),
            attr: self.pool_str(rec.attr_off, rec.attr_len).to_string(),
            store_path: (!sp.is_empty()).then(|| sp.to_string()),
        })
    }

    /// Materialize a representative search hit for `idx`, preferring a user-facing binary name
    /// over wrapper internals like `.ct_run-wrapped` or `.cabal-wrapped` when the same attribute
    /// ships non-hidden executables.
    fn materialize_preferred_match(&self, idx: u32) -> Option<NixIndexMatch> {
        let matched = self.materialize_match(idx)?;
        if !matched.binary.starts_with('.') {
            return Some(matched);
        }
        let siblings = self.lookup_attr(&matched.attr);
        let preferred = siblings
            .iter()
            .find(|cand| !cand.binary.starts_with('.') && cand.store_path == matched.store_path)
            .or_else(|| siblings.iter().find(|cand| !cand.binary.starts_with('.')));
        Some(preferred.cloned().unwrap_or(matched))
    }

    /// O(log n) lookup by exact executable binary name.
    pub(crate) fn lookup_binary(&self, binary: &str) -> Vec<NixIndexMatch> {
        if self.entry_count == 0 {
            return Vec::new();
        }
        let mut lo = 0usize;
        let mut hi = self.entry_count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let Some(rec) = self.bin_order_at(mid).and_then(|idx| self.record(idx)) else {
                return Vec::new();
            };
            let key = self.pool_str(rec.bin_off, rec.bin_len);
            if key < binary {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let mut out = Vec::new();
        let mut pos = lo;
        while pos < self.entry_count {
            let Some(idx) = self.bin_order_at(pos) else {
                break;
            };
            let Some(rec) = self.record(idx) else {
                break;
            };
            if self.pool_str(rec.bin_off, rec.bin_len) != binary {
                break;
            }
            if let Some(m) = self.materialize_match(idx) {
                out.push(m);
            }
            pos += 1;
            if out.len() >= 128 {
                break;
            }
        }
        out
    }

    /// O(log n) lookup by exact nixpkgs attribute name.
    pub(crate) fn lookup_attr(&self, attr: &str) -> Vec<NixIndexMatch> {
        if self.entry_count == 0 {
            return Vec::new();
        }
        let mut lo = 0usize;
        let mut hi = self.entry_count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let Some(rec) = self.attr_order_at(mid).and_then(|idx| self.record(idx)) else {
                return Vec::new();
            };
            let key = self.pool_str(rec.attr_off, rec.attr_len);
            if key < attr {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let mut out = Vec::new();
        let mut pos = lo;
        while pos < self.entry_count {
            let Some(idx) = self.attr_order_at(pos) else {
                break;
            };
            let Some(rec) = self.record(idx) else {
                break;
            };
            if self.pool_str(rec.attr_off, rec.attr_len) != attr {
                break;
            }
            if let Some(m) = self.materialize_match(idx) {
                out.push(m);
            }
            pos += 1;
            if out.len() >= 64 {
                break;
            }
        }
        out
    }

    /// Sub-millisecond case-insensitive search over attributes & binaries.
    /// Returns `(attr, binary, store_path)` tuples ordered by match quality:
    /// exact attr/binary -> exact final dotted attr segment -> prefix -> substring.
    pub(crate) fn search(&self, query: &str, max_results: usize) -> Vec<NixIndexMatch> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() || self.entry_count == 0 || max_results == 0 {
            return Vec::new();
        }

        let mut exact = Vec::new();
        let mut exact_segment = Vec::new();
        let mut prefix = Vec::new();
        let mut substr = Vec::new();
        let mut seen_attrs: HashMap<&str, ()> = HashMap::with_capacity(max_results.min(256));

        // Fast path 1: O(log n) exact/prefix range in attr_order (lowercase ASCII queries).
        let mut lo = 0usize;
        let mut hi = self.entry_count;
        let mut attr_order_valid = true;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let Some(rec) = self.attr_order_at(mid).and_then(|idx| self.record(idx)) else {
                attr_order_valid = false;
                break;
            };
            if self.pool_str(rec.attr_off, rec.attr_len) < q.as_str() {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let mut pos = lo;
        while attr_order_valid && pos < self.entry_count && exact.len() + prefix.len() < max_results {
            let Some(idx) = self.attr_order_at(pos) else {
                break;
            };
            let Some(rec) = self.record(idx) else {
                break;
            };
            let attr = self.pool_str(rec.attr_off, rec.attr_len);
            if !attr.starts_with(&q) {
                break;
            }
            if seen_attrs.insert(attr, ()).is_none()
                && let Some(m) = self.materialize_preferred_match(idx)
            {
                if attr == q {
                    exact.push(m);
                } else {
                    prefix.push(m);
                }
            }
            pos += 1;
        }

        // Fast path 2: exact binary match (e.g. searching "rg" surfaces "ripgrep").
        for m in self.lookup_binary(&q) {
            if !exact.iter().any(|e| e.attr == m.attr) {
                exact.push(m);
            }
        }

        // Fast path 2b: exact final dotted attribute segment (e.g. `beam28Packages.erlang`,
        // `python3Packages.pytest`) via `.{q}` trigram intersection — always runs even when
        // prefix matches already fill `max_results`, so package-set exact matches are never
        // crowded out by hyphenated prefix matches.
        if exact.len() < max_results && q.len() >= 2 && self.trigram_count > 0 {
            let dot_query = format!(".{q}");
            if let Some(candidates) = self.trigram_candidates(dot_query.as_bytes()) {
                for idx_u32 in candidates {
                    let Some(rec) = self.record(idx_u32) else {
                        continue;
                    };
                    let attr = self.pool_str(rec.attr_off, rec.attr_len);
                    if seen_attrs.contains_key(attr) || exact.iter().any(|e| e.attr == attr) {
                        continue;
                    }
                    if attr.rsplit('.').next().is_some_and(|seg| seg.eq_ignore_ascii_case(&q))
                        && let Some(m) = self.materialize_preferred_match(idx_u32)
                    {
                        seen_attrs.insert(attr, ());
                        exact_segment.push(m);
                        if exact_segment.len() >= max_results {
                            break;
                        }
                    }
                }
            }
        }

        // Fast path 3: O(matches) trigram posting-list intersection via Verus-verified
        // `intersect_sorted_u32` (for queries >= 3 bytes), falling back to linear scan
        // only for 1-2 byte queries or empty trigram tables.
        if exact.len() + exact_segment.len() + prefix.len() < max_results {
            let need = max_results - (exact.len() + exact_segment.len() + prefix.len());
            if q.len() >= 3 && self.trigram_count > 0 {
                if let Some(candidates) = self.trigram_candidates(q.as_bytes()) {
                    for idx_u32 in candidates {
                        let Some(rec) = self.record(idx_u32) else {
                            continue;
                        };
                        let attr = self.pool_str(rec.attr_off, rec.attr_len);
                        if seen_attrs.contains_key(attr) {
                            continue;
                        }
                        let bin = self.pool_str(rec.bin_off, rec.bin_len);
                        if (contains_ascii_case_insensitive(attr.as_bytes(), q.as_bytes())
                            || contains_ascii_case_insensitive(bin.as_bytes(), q.as_bytes()))
                            && let Some(m) = self.materialize_preferred_match(idx_u32)
                        {
                            seen_attrs.insert(attr, ());
                            substr.push(m);
                            if substr.len() >= need {
                                break;
                            }
                        }
                    }
                }
            } else {
                let mut last_attr: &str = "";
                for pos in 0..self.entry_count {
                    let Some(idx) = self.attr_order_at(pos) else {
                        continue;
                    };
                    let Some(rec) = self.record(idx) else {
                        continue;
                    };
                    let attr = self.pool_str(rec.attr_off, rec.attr_len);
                    if attr == last_attr {
                        continue;
                    }
                    last_attr = attr;
                    if seen_attrs.contains_key(attr) {
                        continue;
                    }
                    let bin = self.pool_str(rec.bin_off, rec.bin_len);
                    if attr.rsplit('.').next().is_some_and(|seg| seg.eq_ignore_ascii_case(&q))
                        && let Some(m) = self.materialize_preferred_match(idx)
                    {
                        seen_attrs.insert(attr, ());
                        exact_segment.push(m);
                        if exact_segment.len() >= max_results {
                            break;
                        }
                    } else if substr.len() < need
                        && (contains_ascii_case_insensitive(attr.as_bytes(), q.as_bytes())
                            || contains_ascii_case_insensitive(bin.as_bytes(), q.as_bytes()))
                        && let Some(m) = self.materialize_preferred_match(idx)
                    {
                        seen_attrs.insert(attr, ());
                        substr.push(m);
                    }
                }
            }
        }

        exact.extend(exact_segment);
        exact.extend(prefix);
        exact.extend(substr);
        exact.truncate(max_results);
        exact
    }

    fn lookup_trigram_postings(&self, tri: u32) -> Option<(usize, usize)> {
        let b: &[u8] = &self.mmap;
        let mut lo = 0usize;
        let mut hi = self.trigram_count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let off = self.trigram_table_off.checked_add(mid.checked_mul(TRIGRAM_ENTRY_SIZE)?)?;
            let key = read_u32_le(b, off)?;
            if key < tri {
                lo = mid + 1;
            } else if key > tri {
                hi = mid;
            } else {
                let start = read_u32_le(b, off.checked_add(4)?)? as usize;
                let len = read_u32_le(b, off.checked_add(8)?)? as usize;
                return Some((start, len));
            }
        }
        None
    }

    fn read_posting_vec(&self, start: usize, len: usize) -> Vec<u32> {
        let b: &[u8] = &self.mmap;
        let Some(byte_start) = start.checked_mul(4).and_then(|o| self.postings_off.checked_add(o)) else {
            return Vec::new();
        };
        let Some(byte_end) = len.checked_mul(4).and_then(|o| byte_start.checked_add(o)) else {
            return Vec::new();
        };
        if byte_end > b.len() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            let Some(val) =
                i.checked_mul(4).and_then(|o| byte_start.checked_add(o)).and_then(|off| read_u32_le(b, off))
            else {
                return Vec::new();
            };
            out.push(val);
        }
        out
    }

    fn trigram_candidates(&self, lower_q: &[u8]) -> Option<Vec<u32>> {
        if lower_q.len() < 3 {
            return None;
        }
        let mut trigrams: Vec<u32> = Vec::with_capacity(lower_q.len() - 2);
        for w in lower_q.windows(3) {
            let tri = encode_trigram(w[0], w[1], w[2]);
            if !trigrams.contains(&tri) {
                trigrams.push(tri);
            }
        }
        let mut lists: Vec<(usize, usize)> = Vec::with_capacity(trigrams.len());
        for tri in trigrams {
            match self.lookup_trigram_postings(tri) {
                Some((start, len)) if len > 0 => lists.push((start, len)),
                _ => return Some(Vec::new()),
            }
        }
        lists.sort_unstable_by_key(|&(_, len)| len);
        let mut acc = self.read_posting_vec(lists[0].0, lists[0].1);
        for &(start, len) in lists.iter().skip(1) {
            if acc.is_empty() {
                break;
            }
            let rhs = self.read_posting_vec(start, len);
            acc = crunch_rust_cache_core::rising_tide::intersect_sorted_u32(&acc, &rhs);
        }
        Some(acc)
    }
}

#[inline]
const fn encode_trigram(b0: u8, b1: u8, b2: u8) -> u32 {
    ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32)
}

#[inline]
fn contains_ascii_case_insensitive(haystack: &[u8], lower_needle: &[u8]) -> bool {
    let m = lower_needle.len();
    if m == 0 {
        return true;
    }
    if m > haystack.len() {
        return false;
    }
    let first = lower_needle[0];
    let last_idx = m - 1;
    let last = lower_needle[last_idx];
    for i in 0..=(haystack.len() - m) {
        if haystack[i].to_ascii_lowercase() == first && haystack[i + last_idx].to_ascii_lowercase() == last {
            let mut ok = true;
            for j in 1..last_idx {
                if haystack[i + j].to_ascii_lowercase() != lower_needle[j] {
                    ok = false;
                    break;
                }
            }
            if ok {
                return true;
            }
        }
    }
    false
}

fn file_stat_fingerprint(path: &Path) -> Result<(u64, u64, u32), RunError> {
    let meta = fs::metadata(path).map_err(|err| RunError::Internal(format!("stat '{}': {err}", path.display())))?;
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
    let secs = mtime.map_or(0, |d| d.as_secs());
    let nanos = mtime.map_or(0, |d| d.subsec_nanos());
    Ok((meta.len(), secs, nanos))
}

fn build_midx_from_json(
    json_path: &Path,
    midx_path: &Path,
    src_len: u64,
    src_mtime_secs: u64,
    src_mtime_nanos: u32,
) -> Result<(), RunError> {
    let raw =
        fs::read(json_path).map_err(|err| RunError::Internal(format!("reading '{}': {err}", json_path.display())))?;
    let schema_prefix = format!("{{\"schema\":\"{}\"", crate::nix_index_db::NIX_INDEX_SCHEMA);
    if !raw.starts_with(schema_prefix.as_bytes()) {
        return Err(RunError::Internal(format!(
            "'{}' is not a canonical {} index",
            json_path.display(),
            crate::nix_index_db::NIX_INDEX_SCHEMA
        )));
    }

    // Fast line parser for canonical `["bin","attr","/nix/store/..."]` rows (also falls back to JSON).
    let mut rows: Vec<(String, String, String)> = Vec::with_capacity(raw.len() / 64);
    for line in raw.split(|&b| b == b'\n') {
        let trimmed = trim_ascii(line);
        if !trimmed.starts_with(b"[\"") {
            continue;
        }
        let cleaned = trimmed.strip_suffix(b",").unwrap_or(trimmed);
        if let Some((b, a, sp)) = parse_compact_row_fast(cleaned) {
            rows.push((b, a, sp));
        } else if let Ok(arr) = serde_json::from_slice::<Vec<Option<String>>>(cleaned)
            && arr.len() >= 2
            && let (Some(Some(b)), Some(Some(a))) = (arr.first(), arr.get(1))
        {
            let sp = arr.get(2).and_then(Option::clone).unwrap_or_default();
            rows.push((b.clone(), a.clone(), sp));
        }
    }

    if rows.len() > MAX_MIDX_ENTRIES as usize {
        rows.truncate(MAX_MIDX_ENTRIES as usize);
    }

    // Deduplicate strings into a compact UTF-8 pool.
    let mut str_pool: Vec<u8> = Vec::with_capacity(raw.len() / 2);
    let mut intern: HashMap<String, u32> = HashMap::with_capacity(rows.len());
    let mut intern_str = |s: &str| -> (u32, u16) {
        if s.is_empty() || s.len() > u16::MAX as usize {
            return (0, 0);
        }
        if let Some(&off) = intern.get(s) {
            return (off, s.len() as u16);
        }
        let Ok(off) = u32::try_from(str_pool.len()) else {
            return (0, 0);
        };
        str_pool.extend_from_slice(s.as_bytes());
        intern.insert(s.to_string(), off);
        (off, s.len() as u16)
    };

    let mut records: Vec<RawRecord> = Vec::with_capacity(rows.len());
    for (b, a, sp) in &rows {
        let (bin_off, bin_len) = intern_str(b);
        let (attr_off, attr_len) = intern_str(a);
        let (sp_off, sp_len) = intern_str(sp);
        records.push(RawRecord {
            bin_off,
            bin_len,
            attr_off,
            attr_len,
            sp_off,
            sp_len,
        });
    }

    let mut bin_order: Vec<u32> = (0..rows.len() as u32).collect();
    bin_order.sort_unstable_by(|&i, &j| {
        let ri = &rows[i as usize];
        let rj = &rows[j as usize];
        ri.0.cmp(&rj.0).then_with(|| ri.1.cmp(&rj.1)).then_with(|| ri.2.cmp(&rj.2))
    });

    let mut attr_order: Vec<u32> = (0..rows.len() as u32).collect();
    attr_order.sort_unstable_by(|&i, &j| {
        let ri = &rows[i as usize];
        let rj = &rows[j as usize];
        ri.1.cmp(&rj.1).then_with(|| ri.0.cmp(&rj.0)).then_with(|| ri.2.cmp(&rj.2))
    });

    // Build compact case-folded ASCII trigram inverted index over deduplicated attrs + binaries.
    let mut trigram_map: HashMap<u32, Vec<u32>> = HashMap::with_capacity(8192);
    let mut last_attr_seen: &str = "";
    for &idx in &attr_order {
        let (bin, attr, _) = &rows[idx as usize];
        if attr.as_str() == last_attr_seen {
            continue;
        }
        last_attr_seen = attr.as_str();
        for text in [attr.as_bytes(), bin.as_bytes()] {
            if text.len() < 3 {
                continue;
            }
            for w in text.windows(3) {
                let tri =
                    encode_trigram(w[0].to_ascii_lowercase(), w[1].to_ascii_lowercase(), w[2].to_ascii_lowercase());
                trigram_map.entry(tri).or_default().push(idx);
            }
        }
    }
    let mut trigram_entries: Vec<(u32, Vec<u32>)> = trigram_map.into_iter().collect();
    trigram_entries.sort_unstable_by_key(|(tri, _)| *tri);
    let mut postings_pool: Vec<u32> = Vec::new();
    let mut trigram_table: Vec<(u32, u32, u32)> = Vec::with_capacity(trigram_entries.len());
    for (tri, mut docs) in trigram_entries {
        docs.sort_unstable();
        docs.dedup();
        let Ok(start) = u32::try_from(postings_pool.len()) else {
            break;
        };
        let Ok(len) = u32::try_from(docs.len()) else {
            break;
        };
        postings_pool.extend_from_slice(&docs);
        trigram_table.push((tri, start, len));
    }

    let entry_count = records.len();
    let entries_off = HEADER_SIZE as u64;
    let bin_order_off = entries_off + (entry_count as u64) * (RECORD_SIZE as u64);
    let attr_order_off = bin_order_off + (entry_count as u64) * 4;
    let str_pool_off = attr_order_off + (entry_count as u64) * 4;
    let str_pool_off_u32 =
        u32::try_from(str_pool_off).map_err(|_| RunError::Internal("midx header offset overflow".into()))?;
    let trigram_count_u32 =
        u32::try_from(trigram_table.len()).map_err(|_| RunError::Internal("midx trigram count overflow".into()))?;
    let trigram_table_off = str_pool_off + (str_pool.len() as u64);
    let postings_off = trigram_table_off + (trigram_table.len() as u64) * (TRIGRAM_ENTRY_SIZE as u64);

    let total_bytes = (postings_off as usize) + postings_pool.len() * 4;
    let mut buf = Vec::with_capacity(total_bytes);
    buf.extend_from_slice(MIDX_MAGIC); // 0..12
    buf.extend_from_slice(&src_len.to_le_bytes()); // 12..20
    buf.extend_from_slice(&src_mtime_secs.to_le_bytes()); // 20..28
    buf.extend_from_slice(&src_mtime_nanos.to_le_bytes()); // 28..32
    buf.extend_from_slice(&(entry_count as u32).to_le_bytes()); // 32..36
    buf.extend_from_slice(&entries_off.to_le_bytes()); // 36..44
    buf.extend_from_slice(&bin_order_off.to_le_bytes()); // 44..52
    buf.extend_from_slice(&attr_order_off.to_le_bytes()); // 52..60
    buf.extend_from_slice(&str_pool_off_u32.to_le_bytes()); // 60..64
    buf.extend_from_slice(&trigram_count_u32.to_le_bytes()); // 64..68
    buf.extend_from_slice(&trigram_table_off.to_le_bytes()); // 68..76
    buf.extend_from_slice(&postings_off.to_le_bytes()); // 76..84
    assert_eq!(buf.len(), HEADER_SIZE);

    for rec in &records {
        buf.extend_from_slice(&rec.bin_off.to_le_bytes());
        buf.extend_from_slice(&rec.bin_len.to_le_bytes());
        buf.extend_from_slice(&rec.attr_off.to_le_bytes());
        buf.extend_from_slice(&rec.attr_len.to_le_bytes());
        buf.extend_from_slice(&rec.sp_off.to_le_bytes());
        buf.extend_from_slice(&rec.sp_len.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
    }
    for &idx in &bin_order {
        buf.extend_from_slice(&idx.to_le_bytes());
    }
    for &idx in &attr_order {
        buf.extend_from_slice(&idx.to_le_bytes());
    }
    buf.extend_from_slice(&str_pool);
    for (tri, start, len) in &trigram_table {
        buf.extend_from_slice(&tri.to_le_bytes());
        buf.extend_from_slice(&start.to_le_bytes());
        buf.extend_from_slice(&len.to_le_bytes());
    }
    for &doc in &postings_pool {
        buf.extend_from_slice(&doc.to_le_bytes());
    }

    if let Some(parent) = midx_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    let tmp_path = midx_path.with_extension(format!("midx.tmp.{}", std::process::id()));
    let mut f = File::create(&tmp_path)
        .map_err(|err| RunError::Internal(format!("creating '{}': {err}", tmp_path.display())))?;
    f.write_all(&buf)
        .map_err(|err| RunError::Internal(format!("writing '{}': {err}", tmp_path.display())))?;
    f.flush().map_err(|err| RunError::Internal(format!("flushing '{}': {err}", tmp_path.display())))?;
    drop(f);
    fs::rename(&tmp_path, midx_path)
        .map_err(|err| RunError::Internal(format!("renaming '{}': {err}", midx_path.display())))?;
    Ok(())
}

fn trim_ascii(mut s: &[u8]) -> &[u8] {
    while let Some(&first) = s.first() {
        if first.is_ascii_whitespace() {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = s.last() {
        if last.is_ascii_whitespace() {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

/// Fast zero-escape parser for `["bin","attr","/nix/store/..."]` or `["bin","attr",null]`.
fn parse_compact_row_fast(line: &[u8]) -> Option<(String, String, String)> {
    if line.contains(&b'\\') || !line.starts_with(b"[\"") || !line.ends_with(b"]") {
        return None;
    }
    let inner = &line[1..line.len() - 1];
    let mut parts = inner.split(|&b| b == b',');
    let p0 = parts.next()?.strip_prefix(b"\"")?.strip_suffix(b"\"")?;
    let p1 = parts.next()?.strip_prefix(b"\"")?.strip_suffix(b"\"")?;
    let p2 = match parts.next() {
        Some(b"null") | None => b"" as &[u8],
        Some(raw) => raw.strip_prefix(b"\"")?.strip_suffix(b"\"")?,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((
        std::str::from_utf8(p0).ok()?.to_string(),
        std::str::from_utf8(p1).ok()?.to_string(),
        std::str::from_utf8(p2).ok()?.to_string(),
    ))
}

#[inline]
fn read_u16_le(b: &[u8], off: usize) -> Option<u16> {
    let end = off.checked_add(2)?;
    let slice: [u8; 2] = b.get(off..end)?.try_into().ok()?;
    Some(u16::from_le_bytes(slice))
}

#[inline]
fn read_u32_le(b: &[u8], off: usize) -> Option<u32> {
    let end = off.checked_add(4)?;
    let slice: [u8; 4] = b.get(off..end)?.try_into().ok()?;
    Some(u32::from_le_bytes(slice))
}

#[inline]
fn read_u64_le(b: &[u8], off: usize) -> Option<u64> {
    let end = off.checked_add(8)?;
    let slice: [u8; 8] = b.get(off..end)?.try_into().ok()?;
    Some(u64::from_le_bytes(slice))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midx_builds_mmaps_and_serves_binary_attr_and_search_queries() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let json_path = tmp.path().join("x86_64-linux.json");
        let content = r#"{"schema":"mantle-nix-index-v1","system":"x86_64-linux","entries":[
["fd","fd","/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-fd-10.2.0"],
["jq","jq","/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-jq-1.8.2"],
["rg","ripgrep","/nix/store/cccccccccccccccccccccccccccccccc-ripgrep-15.2.0"],
["rust-analyzer","rust-analyzer","/nix/store/dddddddddddddddddddddddddddddddd-rust-analyzer-2026"]
]}"#;
        fs::write(&json_path, content).expect("write json");

        let midx = MidxIndex::open_or_build(&json_path).expect("build midx");
        assert!(MidxIndex::sidecar_path(&json_path).is_file());

        let by_bin = midx.lookup_binary("rg");
        assert_eq!(by_bin.len(), 1);
        assert_eq!(by_bin[0].attr, "ripgrep");
        assert_eq!(by_bin[0].store_path.as_deref(), Some("/nix/store/cccccccccccccccccccccccccccccccc-ripgrep-15.2.0"));

        let by_attr = midx.lookup_attr("ripgrep");
        assert_eq!(by_attr.len(), 1);
        assert_eq!(by_attr[0].binary, "rg");

        let search_res = midx.search("rust-analyzer", 10);
        assert_eq!(search_res.len(), 1);
        assert_eq!(search_res[0].attr, "rust-analyzer");

        let search_rg = midx.search("rg", 10);
        assert!(search_rg.iter().any(|m| m.attr == "ripgrep"));
    }

    #[test]
    fn midx_search_surfaces_exact_final_dotted_segment_ahead_of_prefix_overflow_and_prefers_visible_binary() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let json_path = tmp.path().join("x86_64-linux.json");
        let mut lines = vec![
            r#"[".ct_run-wrapped","beam28Packages.erlang","/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-erlang-28.5"]"#
                .to_string(),
            r#"["erl","beam28Packages.erlang","/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-erlang-28.5"]"#.to_string(),
            r#"["elp","erlang-language-platform","/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-elp-1.0"]"#.to_string(),
        ];
        // Add 12 prefix matches that would exceed max_results=5 if prefix filled the cap first.
        for i in 0..12u32 {
            lines.push(format!(
                r#"["tool{i:02}","erlang-tool-{i:02}","/nix/store/cccccccccccccccccccccccccccccccc-erlang-tool-{i:02}-1.0"]"#
            ));
        }
        let content = format!(
            "{{\"schema\":\"mantle-nix-index-v1\",\"system\":\"x86_64-linux\",\"entries\":[\n{}\n]}}\n",
            lines.join(",\n")
        );
        fs::write(&json_path, content).expect("write json");

        let midx = MidxIndex::open_or_build(&json_path).expect("build midx");
        let hits = midx.search("erlang", 5);
        assert_eq!(hits.len(), 5);
        assert_eq!(hits[0].attr, "beam28Packages.erlang");
        assert_eq!(hits[0].binary, "erl", "should prefer visible binary over .ct_run-wrapped");
    }
}
