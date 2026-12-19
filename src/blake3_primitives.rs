#![forbid(unsafe_code)]

//! Canonical, zero-allocation, cryptographically domain-separated BLAKE3 primitives for Mantle.
//!
//! Replaces heap-allocated 71-byte `"blake3:<64 hex>"` `String` digests (~95 bytes with
//! `String` header + heap buffer) and ad-hoc `Hasher::new()` prefix feeds with:
//!
//! - [`Digest32`]: stack-allocated 32-byte raw digest (`size_of == 32`) with compact hex JSON
//!   and raw-byte binary serde codecs.
//! - [`DomainHasher`]: hardware-speed cryptographic domain separation via
//!   `blake3::Hasher::new_derive_key` with length-prefixed collision-free feeders.
//! - [`KeyedMac`]: keyed authentication, constant-time tag verification, and domain-bound subkey
//!   derivation via `blake3::Hasher::new_keyed` and `blake3::derive_key`.
//! - [`DeterministicXof`]: chunk-independent extendable output stream for deterministic nonces,
//!   keys, and bloom filter probe generation via `finalize_xof`.

use std::fmt;
use std::hint::black_box;
use std::str::FromStr;
use std::time::Instant;

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde::de;

use crate::errors::RunError;

/// Prefix used for tagged hex representations of BLAKE3 digests.
pub const BLAKE3_HEX_PREFIX: &str = "blake3:";

/// Stack-allocated, zero-heap 32-byte BLAKE3 digest.
///
/// Occupies exactly 32 bytes (`std::mem::size_of::<Digest32>() == 32`), compared to ~95 bytes
/// for a heap-allocated `String` holding `"blake3:<64 hex>"`.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Digest32([u8; 32]);

impl Digest32 {
    /// All-zero sentinel digest.
    pub const ZERO: Self = Self([0u8; 32]);

    /// Constructs a [`Digest32`] directly from 32 raw bytes.
    #[inline]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Constructs a [`Digest32`] from a [`blake3::Hash`].
    #[inline]
    pub fn from_blake3(hash: blake3::Hash) -> Self {
        Self(*hash.as_bytes())
    }

    /// Returns a reference to the underlying 32-byte array.
    #[inline]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Converts this digest into a [`blake3::Hash`].
    #[inline]
    pub const fn to_blake3(&self) -> blake3::Hash {
        blake3::Hash::from_bytes(self.0)
    }

    /// Compares two digests in constant time using `blake3::Hash`'s constant-time `PartialEq`.
    #[inline]
    pub fn ct_eq(&self, other: &Self) -> bool {
        blake3::Hash::from_bytes(self.0) == blake3::Hash::from_bytes(other.0)
    }

    /// Formats this digest as a 64-character lowercase hexadecimal string.
    pub fn to_hex(&self) -> String {
        blake3::Hash::from_bytes(self.0).to_hex().to_string()
    }

    /// Formats this digest as `"blake3:<64 lowercase hex>"`.
    pub fn to_tagged_hex(&self) -> String {
        let hex = blake3::Hash::from_bytes(self.0).to_hex();
        let mut out = String::with_capacity(BLAKE3_HEX_PREFIX.len() + 64);
        out.push_str(BLAKE3_HEX_PREFIX);
        out.push_str(hex.as_str());
        out
    }

    /// Parses a digest from either a 64-character hex string or a `"blake3:<64 hex>"` string.
    pub fn from_hex(s: &str) -> Result<Self, RunError> {
        let raw = s.strip_prefix(BLAKE3_HEX_PREFIX).unwrap_or(s);
        let hash = blake3::Hash::from_hex(raw)
            .map_err(|err| RunError::Internal(format!("invalid blake3 hex digest '{s}': {err}")))?;
        Ok(Self::from_blake3(hash))
    }
}

impl From<[u8; 32]> for Digest32 {
    #[inline]
    fn from(bytes: [u8; 32]) -> Self {
        Self::from_bytes(bytes)
    }
}

impl From<Digest32> for [u8; 32] {
    #[inline]
    fn from(digest: Digest32) -> Self {
        digest.0
    }
}

impl From<blake3::Hash> for Digest32 {
    #[inline]
    fn from(hash: blake3::Hash) -> Self {
        Self::from_blake3(hash)
    }
}

impl From<Digest32> for blake3::Hash {
    #[inline]
    fn from(digest: Digest32) -> Self {
        digest.to_blake3()
    }
}

impl AsRef<[u8]> for Digest32 {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl FromStr for Digest32 {
    type Err = RunError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_hex(s)
    }
}

impl fmt::Debug for Digest32 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hex = blake3::Hash::from_bytes(self.0).to_hex();
        write!(f, "Digest32({})", hex.as_str())
    }
}

impl fmt::Display for Digest32 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hex = blake3::Hash::from_bytes(self.0).to_hex();
        f.write_str(hex.as_str())
    }
}

impl Serialize for Digest32 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            let hex = blake3::Hash::from_bytes(self.0).to_hex();
            serializer.serialize_str(hex.as_str())
        } else {
            serializer.serialize_bytes(&self.0)
        }
    }
}

impl<'de> Deserialize<'de> for Digest32 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            struct HexVisitor;

            impl de::Visitor<'_> for HexVisitor {
                type Value = Digest32;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a 64-character hex string or 'blake3:<64 hex>' digest")
                }

                fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                    Digest32::from_hex(v).map_err(E::custom)
                }
            }

            deserializer.deserialize_str(HexVisitor)
        } else {
            struct BytesVisitor;

            impl<'de> de::Visitor<'de> for BytesVisitor {
                type Value = Digest32;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("exactly 32 raw digest bytes")
                }

                fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
                    let bytes: [u8; 32] = v
                        .try_into()
                        .map_err(|_| E::invalid_length(v.len(), &self))?;
                    Ok(Digest32::from_bytes(bytes))
                }

                fn visit_seq<A: de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<Self::Value, A::Error> {
                    let mut bytes = [0u8; 32];
                    for (idx, slot) in bytes.iter_mut().enumerate() {
                        *slot = seq
                            .next_element()?
                            .ok_or_else(|| de::Error::invalid_length(idx, &self))?;
                    }
                    Ok(Digest32::from_bytes(bytes))
                }
            }

            deserializer.deserialize_bytes(BytesVisitor)
        }
    }
}

/// Cryptographically domain-separated BLAKE3 hasher with length-prefixed feeders.
///
/// Backed by [`blake3::Hasher::new_derive_key`], which uses BLAKE3's native
/// `DERIVE_KEY_CONTEXT` and `DERIVE_KEY_MATERIAL` domain flags so distinct contexts are
/// cryptographically separated at the compression function level.
#[derive(Clone)]
pub struct DomainHasher(blake3::Hasher);

impl DomainHasher {
    /// Creates a new domain-separated hasher bound to `context`.
    ///
    /// Context strings should be globally unique, hardcoded, and versioned
    /// (for example: `"mantle 2026-12 action-digest v1"`).
    #[inline]
    pub fn new(context: &str) -> Self {
        Self(blake3::Hasher::new_derive_key(context))
    }

    /// Feeds a byte slice prefixed by its 64-bit little-endian length to prevent boundary collisions.
    #[inline]
    pub fn update_bytes(&mut self, b: &[u8]) -> &mut Self {
        let len = u64::try_from(b.len()).unwrap_or(u64::MAX);
        self.0.update(&len.to_le_bytes());
        self.0.update(b);
        self
    }

    /// Feeds a UTF-8 string prefixed by its 64-bit little-endian byte length.
    #[inline]
    pub fn update_str(&mut self, s: &str) -> &mut Self {
        self.update_bytes(s.as_bytes())
    }

    /// Feeds a fixed-width 64-bit little-endian integer.
    #[inline]
    pub fn update_u64(&mut self, v: u64) -> &mut Self {
        self.0.update(&v.to_le_bytes());
        self
    }

    /// Feeds a fixed-width 32-byte digest.
    #[inline]
    pub fn update_digest(&mut self, d: Digest32) -> &mut Self {
        self.0.update(d.as_bytes());
        self
    }

    /// Finalizes the current hasher state into a 32-byte [`Digest32`] without consuming the hasher.
    #[inline]
    pub fn finalize(&self) -> Digest32 {
        Digest32::from_blake3(self.0.finalize())
    }

    /// Finalizes the current hasher state into a [`DeterministicXof`] output reader.
    #[inline]
    pub fn finalize_xof(&self) -> DeterministicXof {
        DeterministicXof(self.0.finalize_xof())
    }
}

impl fmt::Debug for DomainHasher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DomainHasher").finish_non_exhaustive()
    }
}

/// Keyed BLAKE3 message authentication and subkey derivation primitives.
pub struct KeyedMac;

impl KeyedMac {
    /// Authenticates `payload` under `key` and `domain` using native keyed BLAKE3 with
    /// length-prefixed `(domain, payload)` framing.
    pub fn authenticate(key: &[u8; 32], domain: &str, payload: &[u8]) -> Digest32 {
        let mut hasher = blake3::Hasher::new_keyed(key);
        let domain_len = u64::try_from(domain.len()).unwrap_or(u64::MAX);
        hasher.update(&domain_len.to_le_bytes());
        hasher.update(domain.as_bytes());
        let payload_len = u64::try_from(payload.len()).unwrap_or(u64::MAX);
        hasher.update(&payload_len.to_le_bytes());
        hasher.update(payload);
        Digest32::from_blake3(hasher.finalize())
    }

    /// Verifies `expected` against `authenticate(key, domain, payload)` using constant-time
    /// comparison via [`blake3::Hash`]'s `PartialEq` implementation.
    pub fn verify(key: &[u8; 32], domain: &str, payload: &[u8], expected: Digest32) -> bool {
        let computed = Self::authenticate(key, domain, payload);
        blake3::Hash::from_bytes(*computed.as_bytes())
            == blake3::Hash::from_bytes(*expected.as_bytes())
    }

    /// Derives a 32-byte domain-separated subkey from `master_key` and `context` using
    /// BLAKE3's native `derive_key` mode.
    #[inline]
    pub fn derive_subkey(master_key: &[u8; 32], context: &str) -> [u8; 32] {
        blake3::derive_key(context, master_key)
    }
}

/// Deterministic, chunk-independent extendable output function (XOF) backed by BLAKE3.
#[derive(Clone)]
pub struct DeterministicXof(blake3::OutputReader);

impl DeterministicXof {
    /// Initializes a deterministic XOF stream from a domain-separation `context` and `seed`.
    pub fn from_seed(context: &str, seed: &[u8]) -> Self {
        let mut hasher = blake3::Hasher::new_derive_key(context);
        hasher.update(seed);
        Self(hasher.finalize_xof())
    }

    /// Fills `out` with the next bytes from the XOF stream.
    ///
    /// Output is independent of how reads are chunked (`fill(16) + fill(16) == fill(32)`).
    #[inline]
    pub fn fill(&mut self, out: &mut [u8]) {
        self.0.fill(out);
    }

    /// Draws the next little-endian `u64` from the XOF stream.
    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        let mut buf = [0u8; 8];
        self.0.fill(&mut buf);
        u64::from_le_bytes(buf)
    }

    /// Draws `k` unbiased probe indices uniformly distributed in `0..num_bits`.
    ///
    /// Returns an empty `Vec` when `k == 0` or `num_bits == 0`.
    pub fn bloom_probes(&mut self, k: usize, num_bits: u64) -> Vec<u64> {
        if k == 0 || num_bits == 0 {
            return Vec::new();
        }
        let mut probes = Vec::with_capacity(k);
        if num_bits == 1 {
            probes.resize(k, 0);
            return probes;
        }
        // Rejection threshold for uniform sampling in 0..num_bits over 2^64 values:
        // (2^64 - num_bits) % num_bits == num_bits.wrapping_neg() % num_bits.
        let threshold = num_bits.wrapping_neg() % num_bits;
        for _ in 0..k {
            loop {
                let sample = self.next_u64();
                if sample >= threshold {
                    probes.push(sample % num_bits);
                    break;
                }
            }
        }
        probes
    }

    /// Draws a 24-byte (192-bit) nonce (suitable for XChaCha20-Poly1305 or similar AEADs).
    #[inline]
    pub fn derive_nonce_24(&mut self) -> [u8; 24] {
        let mut nonce = [0u8; 24];
        self.0.fill(&mut nonce);
        nonce
    }
}

impl fmt::Debug for DeterministicXof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeterministicXof").finish_non_exhaustive()
    }
}

/// Footprint and throughput telemetry report for Mantle's BLAKE3 primitives.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PrimitivesBenchReport {
    /// Stack size in bytes of [`Digest32`] (32 bytes, zero heap allocation).
    pub digest32_bytes: usize,
    /// Approximate total bytes for a heap-allocated `String` holding `"blake3:<64 hex>"`.
    pub string_key_approx_bytes: usize,
    /// Memory footprint ratio (`string_key_approx_bytes / digest32_bytes`).
    pub memory_ratio: f64,
    /// Bulk [`KeyedMac::authenticate`] throughput in MiB/s.
    pub keyed_mac_mibs: f64,
    /// Small-message [`KeyedMac::authenticate`] operations per second.
    pub hmac_like_ops_per_sec: f64,
}

/// Runs a lightweight, deterministic microbenchmark of [`Digest32`] footprint and [`KeyedMac`]
/// throughput.
pub fn benchmark_primitives() -> PrimitivesBenchReport {
    let digest32_bytes = std::mem::size_of::<Digest32>();
    let string_key_approx_bytes = std::mem::size_of::<String>() + BLAKE3_HEX_PREFIX.len() + 64;
    let memory_ratio = string_key_approx_bytes as f64 / digest32_bytes as f64;

    let key = KeyedMac::derive_subkey(&[0x5Au8; 32], "mantle bench keyed-mac v1");
    let domain = "mantle.bench.payload.v1";

    // Bulk throughput: 64 KiB payload * 32 iterations = 2 MiB total.
    const BULK_PAYLOAD_BYTES: usize = 64 * 1024;
    const BULK_ITERS: usize = 32;
    let bulk_payload = vec![0xA5u8; BULK_PAYLOAD_BYTES];
    let bulk_start = Instant::now();
    let mut acc = Digest32::ZERO;
    for _ in 0..BULK_ITERS {
        acc = KeyedMac::authenticate(&key, domain, black_box(&bulk_payload));
    }
    black_box(acc);
    let bulk_secs = bulk_start.elapsed().as_secs_f64().max(1e-9);
    let total_mib = (BULK_PAYLOAD_BYTES * BULK_ITERS) as f64 / (1024.0 * 1024.0);
    let keyed_mac_mibs = total_mib / bulk_secs;

    // Small-message HMAC-like throughput: 64-byte payload * 4,096 iterations.
    const SMALL_ITERS: usize = 4_096;
    let small_payload = [0x3Cu8; 64];
    let small_start = Instant::now();
    let mut small_acc = Digest32::ZERO;
    for _ in 0..SMALL_ITERS {
        small_acc = KeyedMac::authenticate(&key, domain, black_box(&small_payload));
    }
    black_box(small_acc);
    let small_secs = small_start.elapsed().as_secs_f64().max(1e-9);
    let hmac_like_ops_per_sec = SMALL_ITERS as f64 / small_secs;

    PrimitivesBenchReport {
        digest32_bytes,
        string_key_approx_bytes,
        memory_ratio,
        keyed_mac_mibs,
        hmac_like_ops_per_sec,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest32_size_hex_and_serde_round_trip() {
        assert_eq!(std::mem::size_of::<Digest32>(), 32);

        let raw_hash = blake3::hash(b"mantle-zero-alloc-digest");
        let digest = Digest32::from_blake3(raw_hash);
        assert_eq!(digest.as_bytes(), raw_hash.as_bytes());
        assert_eq!(Digest32::from_bytes(*raw_hash.as_bytes()), digest);

        let plain_hex = digest.to_hex();
        let tagged_hex = digest.to_tagged_hex();
        assert_eq!(plain_hex.len(), 64);
        assert_eq!(tagged_hex, format!("blake3:{plain_hex}"));
        assert_eq!(digest.to_string(), plain_hex);

        // Parse plain hex, uppercase hex, and tagged hex.
        assert_eq!(Digest32::from_hex(&plain_hex).expect("plain hex"), digest);
        assert_eq!(
            Digest32::from_hex(&plain_hex.to_ascii_uppercase()).expect("upper hex"),
            digest
        );
        assert_eq!(Digest32::from_hex(&tagged_hex).expect("tagged hex"), digest);
        assert_eq!(plain_hex.parse::<Digest32>().expect("FromStr"), digest);

        // JSON serde round-trip uses compact 64-char hex and also accepts tagged hex.
        let json = serde_json::to_string(&digest).expect("serialize json");
        assert_eq!(json, format!("\"{plain_hex}\""));
        let decoded_json: Digest32 = serde_json::from_str(&json).expect("deserialize json");
        assert_eq!(decoded_json, digest);
        let decoded_tagged: Digest32 =
            serde_json::from_str(&format!("\"{tagged_hex}\"")).expect("deserialize tagged json");
        assert_eq!(decoded_tagged, digest);

        // Binary (postcard) serde round-trip uses raw bytes (not 64-char ASCII hex).
        let bin = postcard::to_stdvec(&digest).expect("serialize postcard");
        assert!(bin.len() <= 33, "expected compact binary encoding, got {} bytes", bin.len());
        let decoded_bin: Digest32 = postcard::from_bytes(&bin).expect("deserialize postcard");
        assert_eq!(decoded_bin, digest);

        // Reject invalid hex inputs.
        for bad in [
            "",
            "blake3:",
            "abcd",
            "blake3:abcd",
            &"z".repeat(64),
            &format!("blake3:{}", "g".repeat(64)),
            &"a".repeat(63),
            &"a".repeat(65),
            &format!("blake3:blake3:{plain_hex}"),
            &format!("sha256:{plain_hex}"),
        ] {
            assert!(
                Digest32::from_hex(bad).is_err(),
                "expected invalid hex to be rejected: {bad:?}"
            );
            let bad_json = serde_json::to_string(bad).expect("quote bad");
            assert!(
                serde_json::from_str::<Digest32>(&bad_json).is_err(),
                "expected invalid JSON hex to be rejected: {bad:?}"
            );
        }
    }

    #[test]
    fn domain_hasher_enforces_domain_separation_and_length_prefixing() {
        // Length-prefixing prevents boundary concatenation collisions: ("ab", "c") != ("a", "bc").
        let mut h1 = DomainHasher::new("mantle.test.boundary.v1");
        h1.update_str("ab").update_str("c");
        let d1 = h1.finalize();

        let mut h2 = DomainHasher::new("mantle.test.boundary.v1");
        h2.update_str("a").update_str("bc");
        let d2 = h2.finalize();
        assert_ne!(d1, d2, "length-prefixed strings must not collide across boundaries");

        // Same check for raw byte slices.
        let mut b1 = DomainHasher::new("mantle.test.boundary.v1");
        b1.update_bytes(b"ab").update_bytes(b"c");
        let mut b2 = DomainHasher::new("mantle.test.boundary.v1");
        b2.update_bytes(b"a").update_bytes(b"bc");
        assert_ne!(b1.finalize(), b2.finalize());
        assert_eq!(b1.finalize(), d1);

        // Different domains with identical inputs must produce distinct digests.
        let mut dom_a = DomainHasher::new("mantle.test.domain.alpha.v1");
        dom_a.update_str("same").update_u64(42).update_digest(d1);

        let mut dom_b = DomainHasher::new("mantle.test.domain.beta.v1");
        dom_b.update_str("same").update_u64(42).update_digest(d1);

        let mut dom_a_repeat = DomainHasher::new("mantle.test.domain.alpha.v1");
        dom_a_repeat.update_str("same").update_u64(42).update_digest(d1);

        assert_ne!(dom_a.finalize(), dom_b.finalize());
        assert_eq!(dom_a.finalize(), dom_a_repeat.finalize());
    }

    #[test]
    fn keyed_mac_verifies_valid_and_rejects_single_bit_tamper() {
        let master = [0x11u8; 32];
        let key = KeyedMac::derive_subkey(&master, "mantle.test.mac-key.v1");
        let other_subkey = KeyedMac::derive_subkey(&master, "mantle.test.mac-key.v2");
        assert_ne!(key, other_subkey);
        assert_eq!(key, KeyedMac::derive_subkey(&master, "mantle.test.mac-key.v1"));

        let domain = "mantle.action-receipt.v1";
        let payload = b"canonical-receipt-payload-bytes";
        let tag = KeyedMac::authenticate(&key, domain, payload);

        assert!(KeyedMac::verify(&key, domain, payload, tag));
        assert!(tag.ct_eq(&tag));

        // 1-bit tamper in payload.
        let mut bad_payload = payload.to_vec();
        bad_payload[7] ^= 0x01;
        assert!(!KeyedMac::verify(&key, domain, &bad_payload, tag));

        // 1-bit tamper in domain.
        let mut bad_domain_bytes = domain.as_bytes().to_vec();
        bad_domain_bytes[0] ^= 0x01;
        let bad_domain = String::from_utf8(bad_domain_bytes).expect("valid utf8 after lsb flip");
        assert!(!KeyedMac::verify(&key, &bad_domain, payload, tag));

        // 1-bit tamper in key.
        let mut bad_key = key;
        bad_key[31] ^= 0x80;
        assert!(!KeyedMac::verify(&bad_key, domain, payload, tag));

        // 1-bit tamper in tag.
        let mut bad_tag_bytes = *tag.as_bytes();
        bad_tag_bytes[15] ^= 0x04;
        let bad_tag = Digest32::from_bytes(bad_tag_bytes);
        assert!(!KeyedMac::verify(&key, domain, payload, bad_tag));
        assert!(!tag.ct_eq(&bad_tag));
    }

    #[test]
    fn deterministic_xof_is_chunk_independent_and_bounds_bloom_probes() {
        let context = "mantle.test.xof.v1";
        let seed = b"deterministic-seed-material";

        // Chunk-independence: fill(16) + fill(16) == fill(32) == fill(7) + fill(11) + fill(14).
        let mut xof_single = DeterministicXof::from_seed(context, seed);
        let mut full = [0u8; 32];
        xof_single.fill(&mut full);

        let mut xof_halves = DeterministicXof::from_seed(context, seed);
        let mut halves = [0u8; 32];
        xof_halves.fill(&mut halves[..16]);
        xof_halves.fill(&mut halves[16..]);
        assert_eq!(full, halves);

        let mut xof_odd = DeterministicXof::from_seed(context, seed);
        let mut odd = [0u8; 32];
        xof_odd.fill(&mut odd[..7]);
        xof_odd.fill(&mut odd[7..18]);
        xof_odd.fill(&mut odd[18..]);
        assert_eq!(full, odd);

        // Domain separation on XOF contexts.
        let mut xof_other_ctx = DeterministicXof::from_seed("mantle.test.xof.v2", seed);
        let mut other = [0u8; 32];
        xof_other_ctx.fill(&mut other);
        assert_ne!(full, other);

        // Nonce and u64 determinism.
        let mut a = DeterministicXof::from_seed(context, seed);
        let mut b = DeterministicXof::from_seed(context, seed);
        assert_eq!(a.next_u64(), b.next_u64());
        let n1 = a.derive_nonce_24();
        let n2 = b.derive_nonce_24();
        assert_eq!(n1, n2);
        assert_ne!(n1, a.derive_nonce_24());

        // Bloom probe bounds and edge cases.
        let mut bp1 = DeterministicXof::from_seed("mantle.test.bloom.v1", seed);
        let mut bp2 = DeterministicXof::from_seed("mantle.test.bloom.v1", seed);
        let probes1 = bp1.bloom_probes(16, 1_000_003);
        let probes2 = bp2.bloom_probes(16, 1_000_003);
        assert_eq!(probes1, probes2);
        assert_eq!(probes1.len(), 16);
        assert!(probes1.iter().all(|&idx| idx < 1_000_003));

        assert!(bp1.bloom_probes(0, 1024).is_empty());
        assert!(bp1.bloom_probes(8, 0).is_empty());
        assert_eq!(bp1.bloom_probes(5, 1), vec![0, 0, 0, 0, 0]);
    }

    #[test]
    fn benchmark_primitives_reports_valid_metrics() {
        let report = benchmark_primitives();
        assert_eq!(report.digest32_bytes, 32);
        assert!(report.string_key_approx_bytes >= 95);
        assert!(report.memory_ratio > 2.5);
        assert!(report.keyed_mac_mibs.is_finite() && report.keyed_mac_mibs > 0.0);
        assert!(report.hmac_like_ops_per_sec.is_finite() && report.hmac_like_ops_per_sec > 0.0);
    }
}
