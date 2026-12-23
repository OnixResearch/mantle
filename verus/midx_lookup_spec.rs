//! Formally verified `.midx` mmap binary index lookup & bounds-safety proofs.
//!
//! Machine-checked by Verus with `--no-cheating` (zero `assume`, zero `admit`,
//! zero `external_body`). Proves:
//! 1. Overflow-free, terminating binary search (`lower_bound` & `upper_bound`).
//! 2. Soundness & completeness of range lookup on sorted `.midx` key tables.
//! 3. Fail-closed header and string-slice bounds validation for untrusted mmap
//!    buffers (zero out-of-bounds indexing).

use vstd::prelude::*;

verus! {

/// Fixed `.midx` v1 header byte length (`magic[12] + version[4] + counts + offsets`).
pub const MIDX_HEADER_BYTES: usize = 64;

/// Fixed per-entry record byte width `(key_off: u32, key_len: u32, val_off: u32, val_len: u32)`.
pub const MIDX_RECORD_BYTES: usize = 16;

/// Specification predicate: a key table is sorted in non-decreasing order.
pub open spec fn is_sorted(arr: Seq<u64>) -> bool {
    forall|i: int, j: int| 0 <= i < j < arr.len() ==> arr[i] <= arr[j]
}

/// Verified overflow-free lower bound on a sorted `.midx` key slice.
///
/// Proves:
/// - Termination (`decreases hi - lo`)
/// - Zero arithmetic overflow on midpoint calculation
/// - Partition soundness: every element `< lo` is `< target`, and every element `>= lo` is `>= target`.
pub fn lower_bound(arr: &[u64], target: u64) -> (idx: usize)
    requires
        is_sorted(arr@),
    ensures
        idx <= arr@.len(),
        forall|k: int| 0 <= k < (idx as int) ==> arr@[k] < target,
        forall|k: int| (idx as int) <= k < arr@.len() ==> arr@[k] >= target,
{
    let mut lo: usize = 0;
    let mut hi: usize = arr.len();
    while lo < hi
        invariant
            is_sorted(arr@),
            0 <= lo <= hi <= arr@.len(),
            forall|k: int| 0 <= k < (lo as int) ==> arr@[k] < target,
            forall|k: int| (hi as int) <= k < arr@.len() ==> arr@[k] >= target,
        decreases hi - lo,
    {
        let mid = lo + (hi - lo) / 2;
        if arr[mid] < target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

/// Verified overflow-free upper bound (first index strictly greater than `target`).
pub fn upper_bound(arr: &[u64], target: u64) -> (idx: usize)
    requires
        is_sorted(arr@),
    ensures
        idx <= arr@.len(),
        forall|k: int| 0 <= k < (idx as int) ==> arr@[k] <= target,
        forall|k: int| (idx as int) <= k < arr@.len() ==> arr@[k] > target,
{
    let mut lo: usize = 0;
    let mut hi: usize = arr.len();
    while lo < hi
        invariant
            is_sorted(arr@),
            0 <= lo <= hi <= arr@.len(),
            forall|k: int| 0 <= k < (lo as int) ==> arr@[k] <= target,
            forall|k: int| (hi as int) <= k < arr@.len() ==> arr@[k] > target,
        decreases hi - lo,
    {
        let mid = lo + (hi - lo) / 2;
        if arr[mid] <= target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

/// Verified exact-key range lookup returning `(start, end)` such that:
/// - `0 <= start <= end <= arr.len()`
/// - Every index `k` in `[start, end)` has `arr[k] == target` (Soundness)
/// - Every index `k` outside `[start, end)` has `arr[k] != target` (Completeness)
pub fn lookup_equal_range(arr: &[u64], target: u64) -> (range: (usize, usize))
    requires
        is_sorted(arr@),
    ensures
        range.0 <= range.1 <= arr@.len(),
        forall|k: int| (range.0 as int) <= k < (range.1 as int) ==> arr@[k] == target,
        forall|k: int| 0 <= k < (range.0 as int) ==> arr@[k] < target,
        forall|k: int| (range.1 as int) <= k < arr@.len() ==> arr@[k] > target,
{
    let start = lower_bound(arr, target);
    let end = upper_bound(arr, target);
    assert(start <= end) by {
        if end < start {
            assert(arr@[end as int] < target);
            assert(arr@[end as int] > target);
        }
    };
    (start, end)
}

/// Validated `.midx` string-table slice bounds checker.
///
/// Proves that returning `Some((abs_start, abs_end))` guarantees
/// `str_table_offset <= abs_start <= abs_end <= file_len` with zero integer overflow.
pub fn validate_midx_string_slice(
    file_len: usize,
    str_table_offset: usize,
    rel_off: usize,
    slice_len: usize,
) -> (out: Option<(usize, usize)>)
    ensures
        match out {
            Some((start, end)) => {
                MIDX_HEADER_BYTES <= str_table_offset
                    && str_table_offset <= start
                    && start <= end
                    && end <= file_len
                    && (start as int) == (str_table_offset as int) + (rel_off as int)
                    && (end as int) == (start as int) + (slice_len as int)
            },
            None => true,
        },
{
    if str_table_offset < MIDX_HEADER_BYTES || str_table_offset > file_len {
        return None;
    }
    let remaining_from_table = file_len - str_table_offset;
    if rel_off > remaining_from_table {
        return None;
    }
    let start = str_table_offset + rel_off;
    let remaining_from_start = file_len - start;
    if slice_len > remaining_from_start {
        return None;
    }
    let end = start + slice_len;
    Some((start, end))
}

/// Theorem: `lookup_equal_range` never misses any matching entry in a sorted `.midx`
/// table and never includes any non-matching entry.
pub proof fn theorem_midx_range_sound_and_complete(
    arr: Seq<u64>,
    target: u64,
    start: usize,
    end: usize,
    k: int,
)
    requires
        is_sorted(arr),
        start <= end <= arr.len(),
        forall|i: int| (start as int) <= i < (end as int) ==> arr[i] == target,
        forall|i: int| 0 <= i < (start as int) ==> arr[i] < target,
        forall|i: int| (end as int) <= i < arr.len() ==> arr[i] > target,
        0 <= k < arr.len(),
    ensures
        (arr[k] == target) <==> ((start as int) <= k && k < (end as int)),
{
}

} // verus!

fn main() {}
