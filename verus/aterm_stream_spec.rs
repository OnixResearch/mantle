//! Formally verified single-pass ATerm `.drv` string unescape & RFC 8259 JSON
//! escape state machine proofs.
//!
//! Machine-checked by Verus with `--no-cheating` (zero `assume`, zero `admit`,
//! zero `external_body`). Proves:
//! 1. Termination on arbitrary untrusted byte sequences (`decreases input.len() - pos`).
//! 2. Zero out-of-bounds reads and zero arithmetic overflow.
//! 3. Bounded output expansion (`out.len() <= 6 * input.len()`, preventing amplification).
//! 4. RFC 8259 JSON string body safety: every emitted byte sequence is structurally
//!    escaped (zero raw control characters `< 0x20`, zero unescaped `"` or `\`).

use vstd::prelude::*;

verus! {

pub const BYTE_TAB: u8 = 0x09;
pub const BYTE_LF: u8 = 0x0A;
pub const BYTE_CR: u8 = 0x0D;
pub const BYTE_SPACE: u8 = 0x20;
pub const BYTE_QUOTE: u8 = 0x22;
pub const BYTE_0: u8 = 0x30;
pub const BYTE_9: u8 = 0x39;
pub const BYTE_BSLASH: u8 = 0x5C;
pub const BYTE_A_LOWER: u8 = 0x61;
pub const BYTE_F_LOWER: u8 = 0x66;
pub const BYTE_N_LOWER: u8 = 0x6E;
pub const BYTE_R_LOWER: u8 = 0x72;
pub const BYTE_T_LOWER: u8 = 0x74;
pub const BYTE_U_LOWER: u8 = 0x75;

/// Specification predicate: `s` is a valid RFC 8259 JSON string body (sequence of
/// escaped tokens with zero raw control bytes `< 0x20` and zero unescaped `"` or `\`).
pub open spec fn is_json_safe_body(s: Seq<u8>) -> bool
    decreases s.len(),
{
    if s.len() == 0 {
        true
    } else if s[0] == BYTE_BSLASH {
        // Two-byte escape (`\"`, `\\`, `\n`, `\r`, `\t`) or 6-byte `\u00XX` escape.
        (s.len() >= 2
            && (s[1] == BYTE_QUOTE || s[1] == BYTE_BSLASH || s[1] == BYTE_N_LOWER
                || s[1] == BYTE_R_LOWER || s[1] == BYTE_T_LOWER)
            && is_json_safe_body(s.subrange(2, s.len() as int)))
            || (s.len() >= 6
                && s[1] == BYTE_U_LOWER
                && s[2] == BYTE_0
                && s[3] == BYTE_0
                && is_hex_digit(s[4])
                && is_hex_digit(s[5])
                && is_json_safe_body(s.subrange(6, s.len() as int)))
    } else {
        s[0] >= BYTE_SPACE && s[0] != BYTE_QUOTE && s[0] != BYTE_BSLASH
            && is_json_safe_body(s.subrange(1, s.len() as int))
    }
}

/// True iff `b` is a lowercase ASCII hex digit (`0-9` or `a-f`).
pub open spec fn is_hex_digit(b: u8) -> bool {
    (BYTE_0 <= b && b <= BYTE_9) || (BYTE_A_LOWER <= b && b <= BYTE_F_LOWER)
}

/// Proof lemma: concatenating two RFC 8259 JSON-safe bodies yields a JSON-safe body.
pub proof fn lemma_json_safe_concat(a: Seq<u8>, b: Seq<u8>)
    requires
        is_json_safe_body(a),
        is_json_safe_body(b),
    ensures
        is_json_safe_body(a + b),
    decreases a.len(),
{
    if a.len() == 0 {
        assert(a + b =~= b);
    } else if a[0] == BYTE_BSLASH {
        if a.len() >= 2
            && (a[1] == BYTE_QUOTE || a[1] == BYTE_BSLASH || a[1] == BYTE_N_LOWER
                || a[1] == BYTE_R_LOWER || a[1] == BYTE_T_LOWER)
            && is_json_safe_body(a.subrange(2, a.len() as int))
        {
            lemma_json_safe_concat(a.subrange(2, a.len() as int), b);
            assert((a + b).subrange(2, (a + b).len() as int) =~= a.subrange(2, a.len() as int) + b);
        } else {
            lemma_json_safe_concat(a.subrange(6, a.len() as int), b);
            assert((a + b).subrange(6, (a + b).len() as int) =~= a.subrange(6, a.len() as int) + b);
        }
    } else {
        lemma_json_safe_concat(a.subrange(1, a.len() as int), b);
        assert((a + b).subrange(1, (a + b).len() as int) =~= a.subrange(1, a.len() as int) + b);
    }
}

/// Convert a 4-bit nibble (`0..16`) to its lowercase ASCII hex digit.
pub const fn hex_nibble(n: u8) -> (out: u8)
    requires
        n < 16,
    ensures
        is_hex_digit(out),
{
    if n < 10 {
        BYTE_0 + n
    } else {
        BYTE_A_LOWER + (n - 10)
    }
}

/// Encode a single raw byte into its RFC 8259 JSON string body representation.
///
/// Proves:
/// - Always produces a JSON-safe byte sequence (`is_json_safe_body`).
/// - Output length is strictly bounded in `[1, 6]`.
pub fn encode_single_json_byte(b: u8) -> (out: Vec<u8>)
    ensures
        is_json_safe_body(out@),
        1 <= out@.len() <= 6,
{
    let mut v: Vec<u8> = Vec::new();
    proof {
        reveal_with_fuel(is_json_safe_body, 2);
    }
    if b == BYTE_QUOTE {
        v.push(BYTE_BSLASH);
        v.push(BYTE_QUOTE);
        assert(v@.subrange(2, v@.len() as int) =~= Seq::<u8>::empty());
    } else if b == BYTE_BSLASH {
        v.push(BYTE_BSLASH);
        v.push(BYTE_BSLASH);
        assert(v@.subrange(2, v@.len() as int) =~= Seq::<u8>::empty());
    } else if b == BYTE_LF {
        v.push(BYTE_BSLASH);
        v.push(BYTE_N_LOWER);
        assert(v@.subrange(2, v@.len() as int) =~= Seq::<u8>::empty());
    } else if b == BYTE_CR {
        v.push(BYTE_BSLASH);
        v.push(BYTE_R_LOWER);
        assert(v@.subrange(2, v@.len() as int) =~= Seq::<u8>::empty());
    } else if b == BYTE_TAB {
        v.push(BYTE_BSLASH);
        v.push(BYTE_T_LOWER);
        assert(v@.subrange(2, v@.len() as int) =~= Seq::<u8>::empty());
    } else if b < BYTE_SPACE {
        let hi = hex_nibble(b / 16);
        let lo = hex_nibble(b % 16);
        v.push(BYTE_BSLASH);
        v.push(BYTE_U_LOWER);
        v.push(BYTE_0);
        v.push(BYTE_0);
        v.push(hi);
        v.push(lo);
        assert(v@.subrange(6, v@.len() as int) =~= Seq::<u8>::empty());
    } else {
        v.push(b);
        assert(v@.subrange(1, v@.len() as int) =~= Seq::<u8>::empty());
    }
    v
}

/// Verified single-pass ATerm quoted string parser & JSON body emitter.
///
/// Parses an ATerm string starting at `input[start]` (which must be `BYTE_QUOTE`),
/// decodes ATerm escapes (`\\`, `\"`, `\n`, `\r`, `\t`), and emits an RFC 8259
/// JSON-safe string body without allocating an intermediate `String`.
///
/// Returns `Some((next_pos, json_body))` on a properly closed ATerm string, or
/// `None` on malformed/unterminated input (fail-closed).
pub fn stream_aterm_quoted_string_to_json(input: &[u8], start: usize) -> (out: Option<(usize, Vec<u8>)>)
    requires
        start < input@.len(),
        input@[start as int] == BYTE_QUOTE,
        input@.len() <= usize::MAX / 6,
    ensures
        match out {
            Some((next_pos, body)) => {
                start < next_pos <= input@.len()
                    && is_json_safe_body(body@)
                    && body@.len() <= 6 * (next_pos - start)
            },
            None => true,
        },
{
    let n = input.len();
    let mut pos: usize = start + 1;
    let mut out_bytes: Vec<u8> = Vec::new();

    while pos < n
        invariant
            start < pos <= n,
            n == input@.len(),
            n <= usize::MAX / 6,
            is_json_safe_body(out_bytes@),
            out_bytes@.len() <= 6 * (pos - start),
        decreases n - pos,
    {
        let b = input[pos];
        if b == BYTE_QUOTE {
            return Some((pos + 1, out_bytes));
        }
        let decoded: u8;
        if b == BYTE_BSLASH {
            if pos + 1 >= n {
                return None;
            }
            let esc = input[pos + 1];
            decoded = match esc {
                BYTE_N_LOWER => BYTE_LF,
                BYTE_R_LOWER => BYTE_CR,
                BYTE_T_LOWER => BYTE_TAB,
                BYTE_QUOTE => BYTE_QUOTE,
                BYTE_BSLASH => BYTE_BSLASH,
                other => other,
            };
            pos = pos + 2;
        } else {
            decoded = b;
            pos = pos + 1;
        }

        let ghost prev = out_bytes@;
        let encoded = encode_single_json_byte(decoded);
        let ghost enc = encoded@;
        let mut k: usize = 0;
        while k < encoded.len()
            invariant
                0 <= k <= encoded@.len(),
                encoded@ == enc,
                out_bytes@ == prev + enc.subrange(0, k as int),
            decreases encoded@.len() - k,
        {
            out_bytes.push(encoded[k]);
            assert(out_bytes@ =~= prev + enc.subrange(0, (k + 1) as int));
            k = k + 1;
        }
        assert(enc.subrange(0, enc.len() as int) =~= enc);
        assert(out_bytes@ =~= prev + enc);
        proof {
            lemma_json_safe_concat(prev, enc);
        }
    }
    None
}

} // verus!

fn main() {}
