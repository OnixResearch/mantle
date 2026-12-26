#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod admission;
pub mod attempt;
pub mod attempt_log;
pub mod caveat;
pub mod demand;
pub mod effect;
pub mod endpoint;
pub mod external_batch;
pub mod failure;
pub mod identity;
pub mod lease;
pub mod nominal;
pub mod output;
pub mod p2p_pool;
pub mod p2p_protocol;
pub mod pool;
#[cfg(test)]
mod pool_tests;
pub mod protocol;
pub mod provider;
pub mod receipt;
pub mod recovery;
pub mod resource;
pub mod resource_policy;
pub mod resource_quota;
pub mod transfer;
pub mod trellis_projection;

/// Canonical length of a lowercase hexadecimal BLAKE3 digest in bytes.
pub const BLAKE3_HEX_LENGTH_CHARS: usize = 64;

/// Parse a canonical 64-character lowercase hexadecimal BLAKE3 digest.
#[must_use]
pub fn parse_blake3_hex(value: &str) -> Option<blake3::Hash> {
    if value.len() != BLAKE3_HEX_LENGTH_CHARS || value.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return None;
    }
    blake3::Hash::from_hex(value.as_bytes()).ok()
}

/// Returns `true` iff `value` is a canonical 64-character lowercase hexadecimal BLAKE3 digest.
#[must_use]
pub fn is_canonical_blake3_hex(value: &str) -> bool {
    parse_blake3_hex(value).is_some()
}
