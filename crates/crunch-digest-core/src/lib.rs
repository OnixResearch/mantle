//! Pure, `#![no_std]` shared primitives consolidated by `vein --consolidate-algo-equiv`.
#![no_std]
#![forbid(unsafe_code)]

pub fn valid_digest(value: &str) -> bool {
    is_lower_hex(value, 64)
}

pub fn is_lower_hex(value: &str, expected_length: usize) -> bool {
    value.len() == expected_length && value.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

pub fn exceeds_u32_limit(count: usize, limit: u32) -> bool {
    u32::try_from(count).map_or(true, |value| value > limit)
}

pub fn usize_limit_from_u32(value: u32) -> usize {
    match usize::try_from(value) {
        Ok(converted) => converted,
        Err(_) => usize::MAX,
    }
}

pub fn digest(value: &str) -> bool {
    valid_digest(value) && value.bytes().any(|byte| byte != b'0')
}

pub fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"_+.-".contains(&b))
        && value != "."
        && value != ".."
}

pub fn is_count_above_bound(count_items: usize, maximum_items: u32) -> bool {
    usize::try_from(maximum_items).is_ok_and(|maximum_items| count_items > maximum_items)
}

pub fn literal_segment_is_valid(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"+._?=-".contains(&byte))
}

pub fn safe_member_ref(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 1024
        && value.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'))
        })
}

pub fn content_bound_requirement_mode_is_supported_borrowed(mode: &str) -> bool {
    mode == "optional" || mode == "required"
}

pub fn count_with_overflow_marker(value_count: usize, overflow_floor: u32) -> u32 {
    match u32::try_from(value_count) {
        Ok(value) => value,
        Err(_) => overflow_floor.saturating_add(1),
    }
}

pub fn is_canonical_digest(value: &str) -> bool {
    is_ref(value, "b3:")
}

pub fn is_plan_store_name_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.' | '_' | '?' | '=')
}

pub fn is_ref(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|digest| {
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

pub fn is_valid_derivation_name(value: &str) -> bool {
    if value.is_empty() || value.len() > 128 {
        return false;
    }
    value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'_' | b'?' | b'=' | b'-'))
}

#[cfg(test)]
mod witness_tests {
    use super::*;

    #[test]
    fn rejects_drifted_witnesses() {
        assert!(!valid_digest("CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC"));
    }
}
