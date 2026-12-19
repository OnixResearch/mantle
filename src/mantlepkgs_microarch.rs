//! First-Class CPU Microarchitecture Optimization Tiers for `mantlepkgs`.
//!
//! Enables `mantlepkgs` binary caches and local builders to ship and select
//! microarchitecture-optimized package variants (`x86-64-v1/v2/v3/v4`,
//! `znver4`, `znver5`, `aarch64`, `apple-m3`, `apple-m4`) with strict host
//! compatibility checks and automatic fallback to baseline tiers.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};

/// Architecture family used to prevent cross-ISA variant selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ArchFamily {
    X86_64,
    Aarch64,
}

/// First-class CPU microarchitecture optimization tier.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub enum CpuMicroarchTier {
    #[serde(rename = "x86-64-v1")]
    X86_64V1,
    #[serde(rename = "x86-64-v2")]
    X86_64V2,
    #[serde(rename = "x86-64-v3")]
    X86_64V3,
    #[serde(rename = "x86-64-v4")]
    X86_64V4,
    #[serde(rename = "znver4")]
    Znver4,
    #[serde(rename = "znver5")]
    Znver5,
    #[serde(rename = "aarch64")]
    Aarch64,
    #[serde(rename = "apple-m3")]
    AppleM3,
    #[serde(rename = "apple-m4")]
    AppleM4,
}

impl CpuMicroarchTier {
    /// Canonical lowercase identifier for this microarchitecture tier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64V1 => "x86-64-v1",
            Self::X86_64V2 => "x86-64-v2",
            Self::X86_64V3 => "x86-64-v3",
            Self::X86_64V4 => "x86-64-v4",
            Self::Znver4 => "znver4",
            Self::Znver5 => "znver5",
            Self::Aarch64 => "aarch64",
            Self::AppleM3 => "apple-m3",
            Self::AppleM4 => "apple-m4",
        }
    }

    /// Parse a microarchitecture tier name (case-insensitive, accepting common aliases).
    #[must_use]
    pub fn parse_tier(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "x86-64-v1" | "x86_64-v1" | "x86-64" | "x86_64" => Some(Self::X86_64V1),
            "x86-64-v2" | "x86_64-v2" => Some(Self::X86_64V2),
            "x86-64-v3" | "x86_64-v3" => Some(Self::X86_64V3),
            "x86-64-v4" | "x86_64-v4" => Some(Self::X86_64V4),
            "znver4" | "x86-64-znver4" => Some(Self::Znver4),
            "znver5" | "x86-64-znver5" => Some(Self::Znver5),
            "aarch64" | "arm64" | "armv8-a" => Some(Self::Aarch64),
            "apple-m3" => Some(Self::AppleM3),
            "apple-m4" => Some(Self::AppleM4),
            _ => None,
        }
    }

    /// C/C++ compiler architecture flag (`gcc` / `clang`) targeting this tier.
    #[must_use]
    pub const fn c_march_flag(self) -> &'static str {
        match self {
            Self::X86_64V1 => "-march=x86-64",
            Self::X86_64V2 => "-march=x86-64-v2",
            Self::X86_64V3 => "-march=x86-64-v3",
            Self::X86_64V4 => "-march=x86-64-v4",
            Self::Znver4 => "-march=znver4",
            Self::Znver5 => "-march=znver5",
            Self::Aarch64 => "-march=armv8-a",
            Self::AppleM3 => "-mcpu=apple-m3",
            Self::AppleM4 => "-mcpu=apple-m4",
        }
    }

    /// `rustc -C target-cpu=<value>` identifier for this tier.
    #[must_use]
    pub const fn rustc_target_cpu(self) -> &'static str {
        match self {
            Self::X86_64V1 => "x86-64",
            Self::X86_64V2 => "x86-64-v2",
            Self::X86_64V3 => "x86-64-v3",
            Self::X86_64V4 => "x86-64-v4",
            Self::Znver4 => "znver4",
            Self::Znver5 => "znver5",
            Self::Aarch64 => "generic",
            Self::AppleM3 => "apple-m3",
            Self::AppleM4 => "apple-m4",
        }
    }

    const fn arch_family(self) -> ArchFamily {
        match self {
            Self::X86_64V1
            | Self::X86_64V2
            | Self::X86_64V3
            | Self::X86_64V4
            | Self::Znver4
            | Self::Znver5 => ArchFamily::X86_64,
            Self::Aarch64 | Self::AppleM3 | Self::AppleM4 => ArchFamily::Aarch64,
        }
    }

    /// Relative optimization rank within the same ISA family (higher = more specialized).
    #[must_use]
    pub const fn preference_rank(self) -> u8 {
        match self {
            Self::X86_64V1 => 10,
            Self::X86_64V2 => 20,
            Self::X86_64V3 => 30,
            Self::X86_64V4 => 40,
            Self::Znver4 => 50,
            Self::Znver5 => 60,
            Self::Aarch64 => 10,
            Self::AppleM3 => 30,
            Self::AppleM4 => 40,
        }
    }

    /// Returns `true` if a binary compiled for `self` can execute safely on `host`.
    #[must_use]
    pub const fn is_compatible_with(self, host: CpuMicroarchTier) -> bool {
        if !matches!(
            (self.arch_family(), host.arch_family()),
            (ArchFamily::X86_64, ArchFamily::X86_64)
                | (ArchFamily::Aarch64, ArchFamily::Aarch64)
        ) {
            return false;
        }
        self.preference_rank() <= host.preference_rank()
    }
}

impl fmt::Display for CpuMicroarchTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A prebuilt package artifact compiled for a specific [`CpuMicroarchTier`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MicroarchVariant {
    pub tier: CpuMicroarchTier,
    pub store_path: String,
    pub blake3: String,
}

/// Detect the current host's best supported [`CpuMicroarchTier`] without `unsafe` code.
///
/// On Linux `x86_64`, parses `/proc/cpuinfo` `flags` (`avx512f`, `avx512vl`,
/// `avx512bw`, `avx512dq`, `avx2`, `bmi2`, `fma`, `sse4_2`, `popcnt`) along with
/// AMD `vendor_id` / `cpu family` / `model` for `znver4` and `znver5`.
#[must_use]
pub fn detect_host_microarch() -> CpuMicroarchTier {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        match std::fs::read_to_string("/proc/cpuinfo") {
            Ok(cpuinfo) => detect_x86_64_tier_from_cpuinfo(&cpuinfo),
            Err(_) => CpuMicroarchTier::X86_64V1,
        }
    }

    #[cfg(all(not(target_os = "linux"), target_arch = "x86_64"))]
    {
        CpuMicroarchTier::X86_64V1
    }

    #[cfg(target_arch = "aarch64")]
    {
        CpuMicroarchTier::Aarch64
    }

    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        CpuMicroarchTier::X86_64V1
    }
}

/// Pure `/proc/cpuinfo` parser for Linux `x86_64` microarchitecture tier detection.
#[must_use]
pub fn detect_x86_64_tier_from_cpuinfo(cpuinfo: &str) -> CpuMicroarchTier {
    let mut vendor_id: Option<&str> = None;
    let mut cpu_family: Option<u32> = None;
    let mut model: Option<u32> = None;
    let mut flags: HashSet<&str> = HashSet::new();
    let mut saw_any_field = false;

    for raw_line in cpuinfo.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            if saw_any_field {
                break;
            }
            continue;
        }

        let Some((key_raw, val_raw)) = line.split_once(':') else {
            continue;
        };
        saw_any_field = true;
        let key = key_raw.trim();
        let val = val_raw.trim();

        match key {
            "vendor_id" => vendor_id = Some(val),
            "cpu family" => cpu_family = val.parse::<u32>().ok(),
            "model" => model = val.parse::<u32>().ok(),
            "flags" => {
                flags.extend(val.split_ascii_whitespace());
            }
            _ => {}
        }
    }

    let has = |flag: &str| flags.contains(flag);
    let has_v4 =
        has("avx512f") && has("avx512vl") && has("avx512bw") && has("avx512dq");
    let has_v3 = has("avx2") && has("bmi2") && has("fma");
    let has_v2 = has("sse4_2") && has("popcnt");

    if vendor_id == Some("AuthenticAMD") && has_v4 {
        match cpu_family {
            Some(26) => return CpuMicroarchTier::Znver5,
            Some(25) => {
                // AMD Family 19h (25) Zen 4 models (Genoa/Raphael/Phoenix/Dragon Range/Hawk Point).
                let is_zen4_model = model.is_none_or(|m| {
                    matches!(m, 0x10..=0x1f | 0x60..=0x7f | 0xa0..=0xaf)
                });
                if is_zen4_model {
                    return CpuMicroarchTier::Znver4;
                }
            }
            _ => {}
        }
    }

    if has_v4 {
        CpuMicroarchTier::X86_64V4
    } else if has_v3 {
        CpuMicroarchTier::X86_64V3
    } else if has_v2 {
        CpuMicroarchTier::X86_64V2
    } else {
        CpuMicroarchTier::X86_64V1
    }
}

/// Select the highest-ranked [`MicroarchVariant`] that is strictly compatible with `host`.
///
/// Automatically falls back to lower compatible tiers (e.g. `X86_64V1`) when
/// specialized variants are unavailable, and returns `None` if no variant is
/// compatible with `host`.
#[must_use]
pub fn select_best_compatible_variant<'a>(
    host: CpuMicroarchTier,
    variants: &'a [MicroarchVariant],
) -> Option<&'a MicroarchVariant> {
    let mut best: Option<&'a MicroarchVariant> = None;
    for variant in variants {
        if !variant.tier.is_compatible_with(host) {
            continue;
        }
        let replace = match best {
            None => true,
            Some(current) => variant.tier.preference_rank() > current.tier.preference_rank(),
        };
        if replace {
            best = Some(variant);
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn variant(tier: CpuMicroarchTier) -> MicroarchVariant {
        MicroarchVariant {
            tier,
            store_path: format!("/mantle/store/pkg-{}", tier.as_str()),
            blake3: format!("blake3:{}", tier.as_str()),
        }
    }

    #[test]
    fn detect_host_microarch_on_live_host() {
        let detected = detect_host_microarch();
        assert_eq!(
            CpuMicroarchTier::parse_tier(detected.as_str()),
            Some(detected)
        );

        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            assert!(
                CpuMicroarchTier::X86_64V1.is_compatible_with(detected),
                "every x86_64 host must accept x86-64-v1 baseline"
            );
            // Live aspen3 is AMD Ryzen AI Max+ 395 (Family 26 / Zen 5 with AVX-512).
            if let Ok(cpuinfo) = std::fs::read_to_string("/proc/cpuinfo") {
                if cpuinfo.contains("AuthenticAMD")
                    && cpuinfo.contains("cpu family\t: 26")
                    && cpuinfo.contains("avx512f")
                {
                    assert_eq!(detected, CpuMicroarchTier::Znver5);
                }
            }
        }
    }

    #[test]
    fn cpuinfo_parser_detects_all_x86_64_tiers() {
        let znver5_cpuinfo = "\
processor\t: 0
vendor_id\t: AuthenticAMD
cpu family\t: 26
model\t\t: 112
flags\t\t: sse4_2 popcnt fma avx2 bmi2 avx512f avx512dq avx512bw avx512vl
";
        assert_eq!(
            detect_x86_64_tier_from_cpuinfo(znver5_cpuinfo),
            CpuMicroarchTier::Znver5
        );

        let znver4_cpuinfo = "\
processor\t: 0
vendor_id\t: AuthenticAMD
cpu family\t: 25
model\t\t: 97
flags\t\t: sse4_2 popcnt fma avx2 bmi2 avx512f avx512dq avx512bw avx512vl
";
        assert_eq!(
            detect_x86_64_tier_from_cpuinfo(znver4_cpuinfo),
            CpuMicroarchTier::Znver4
        );

        let intel_v4_cpuinfo = "\
processor\t: 0
vendor_id\t: GenuineIntel
cpu family\t: 6
model\t\t: 106
flags\t\t: sse4_2 popcnt fma avx2 bmi2 avx512f avx512dq avx512bw avx512vl
";
        assert_eq!(
            detect_x86_64_tier_from_cpuinfo(intel_v4_cpuinfo),
            CpuMicroarchTier::X86_64V4
        );

        let v3_cpuinfo = "\
processor\t: 0
vendor_id\t: AuthenticAMD
cpu family\t: 25
model\t\t: 33
flags\t\t: sse4_2 popcnt fma avx2 bmi2
";
        assert_eq!(
            detect_x86_64_tier_from_cpuinfo(v3_cpuinfo),
            CpuMicroarchTier::X86_64V3
        );

        let v2_cpuinfo = "\
processor\t: 0
vendor_id\t: GenuineIntel
cpu family\t: 6
model\t\t: 42
flags\t\t: sse4_2 popcnt
";
        assert_eq!(
            detect_x86_64_tier_from_cpuinfo(v2_cpuinfo),
            CpuMicroarchTier::X86_64V2
        );

        let v1_cpuinfo = "\
processor\t: 0
vendor_id\t: GenuineIntel
cpu family\t: 15
model\t\t: 4
flags\t\t: fpu sse sse2
";
        assert_eq!(
            detect_x86_64_tier_from_cpuinfo(v1_cpuinfo),
            CpuMicroarchTier::X86_64V1
        );
    }

    #[test]
    fn strict_compatibility_matrix_and_cross_arch_rejection() {
        // znver4 accepts v4/v3/v2/v1 and znver4, rejects znver5 and aarch64
        assert!(CpuMicroarchTier::X86_64V1.is_compatible_with(CpuMicroarchTier::Znver4));
        assert!(CpuMicroarchTier::X86_64V2.is_compatible_with(CpuMicroarchTier::Znver4));
        assert!(CpuMicroarchTier::X86_64V3.is_compatible_with(CpuMicroarchTier::Znver4));
        assert!(CpuMicroarchTier::X86_64V4.is_compatible_with(CpuMicroarchTier::Znver4));
        assert!(CpuMicroarchTier::Znver4.is_compatible_with(CpuMicroarchTier::Znver4));
        assert!(!CpuMicroarchTier::Znver5.is_compatible_with(CpuMicroarchTier::Znver4));

        // v1 rejects v2/v3/v4/znver4/znver5
        assert!(CpuMicroarchTier::X86_64V1.is_compatible_with(CpuMicroarchTier::X86_64V1));
        assert!(!CpuMicroarchTier::X86_64V2.is_compatible_with(CpuMicroarchTier::X86_64V1));
        assert!(!CpuMicroarchTier::X86_64V3.is_compatible_with(CpuMicroarchTier::X86_64V1));
        assert!(!CpuMicroarchTier::X86_64V4.is_compatible_with(CpuMicroarchTier::X86_64V1));
        assert!(!CpuMicroarchTier::Znver4.is_compatible_with(CpuMicroarchTier::X86_64V1));
        assert!(!CpuMicroarchTier::Znver5.is_compatible_with(CpuMicroarchTier::X86_64V1));

        // Cross-arch aarch64 vs x86_64 strictly rejected in both directions
        let x86_tiers = [
            CpuMicroarchTier::X86_64V1,
            CpuMicroarchTier::X86_64V2,
            CpuMicroarchTier::X86_64V3,
            CpuMicroarchTier::X86_64V4,
            CpuMicroarchTier::Znver4,
            CpuMicroarchTier::Znver5,
        ];
        let arm_tiers = [
            CpuMicroarchTier::Aarch64,
            CpuMicroarchTier::AppleM3,
            CpuMicroarchTier::AppleM4,
        ];
        for &x in &x86_tiers {
            for &a in &arm_tiers {
                assert!(!x.is_compatible_with(a));
                assert!(!a.is_compatible_with(x));
            }
        }

        // Apple Silicon hierarchy
        assert!(CpuMicroarchTier::Aarch64.is_compatible_with(CpuMicroarchTier::AppleM4));
        assert!(CpuMicroarchTier::AppleM3.is_compatible_with(CpuMicroarchTier::AppleM4));
        assert!(!CpuMicroarchTier::AppleM4.is_compatible_with(CpuMicroarchTier::AppleM3));
        assert!(!CpuMicroarchTier::AppleM3.is_compatible_with(CpuMicroarchTier::Aarch64));
    }

    #[test]
    fn select_best_compatible_variant_picks_highest_and_falls_back_to_v1() {
        let variants = vec![
            variant(CpuMicroarchTier::X86_64V1),
            variant(CpuMicroarchTier::X86_64V3),
            variant(CpuMicroarchTier::Znver4),
            variant(CpuMicroarchTier::Znver5),
            variant(CpuMicroarchTier::AppleM4),
        ];

        assert_eq!(
            select_best_compatible_variant(CpuMicroarchTier::Znver5, &variants)
                .map(|v| v.tier),
            Some(CpuMicroarchTier::Znver5)
        );
        assert_eq!(
            select_best_compatible_variant(CpuMicroarchTier::Znver4, &variants)
                .map(|v| v.tier),
            Some(CpuMicroarchTier::Znver4)
        );
        assert_eq!(
            select_best_compatible_variant(CpuMicroarchTier::X86_64V4, &variants)
                .map(|v| v.tier),
            Some(CpuMicroarchTier::X86_64V3)
        );
        assert_eq!(
            select_best_compatible_variant(CpuMicroarchTier::X86_64V2, &variants)
                .map(|v| v.tier),
            Some(CpuMicroarchTier::X86_64V1)
        );
        assert_eq!(
            select_best_compatible_variant(CpuMicroarchTier::X86_64V1, &variants)
                .map(|v| v.tier),
            Some(CpuMicroarchTier::X86_64V1)
        );
        assert_eq!(
            select_best_compatible_variant(CpuMicroarchTier::Aarch64, &variants),
            None
        );
        assert_eq!(
            select_best_compatible_variant(CpuMicroarchTier::AppleM4, &variants)
                .map(|v| v.tier),
            Some(CpuMicroarchTier::AppleM4)
        );
    }

    #[test]
    fn compiler_flag_emission_and_parse_roundtrip() {
        let cases = [
            (
                CpuMicroarchTier::X86_64V1,
                "x86-64-v1",
                "-march=x86-64",
                "x86-64",
            ),
            (
                CpuMicroarchTier::X86_64V2,
                "x86-64-v2",
                "-march=x86-64-v2",
                "x86-64-v2",
            ),
            (
                CpuMicroarchTier::X86_64V3,
                "x86-64-v3",
                "-march=x86-64-v3",
                "x86-64-v3",
            ),
            (
                CpuMicroarchTier::X86_64V4,
                "x86-64-v4",
                "-march=x86-64-v4",
                "x86-64-v4",
            ),
            (
                CpuMicroarchTier::Znver4,
                "znver4",
                "-march=znver4",
                "znver4",
            ),
            (
                CpuMicroarchTier::Znver5,
                "znver5",
                "-march=znver5",
                "znver5",
            ),
            (
                CpuMicroarchTier::Aarch64,
                "aarch64",
                "-march=armv8-a",
                "generic",
            ),
            (
                CpuMicroarchTier::AppleM3,
                "apple-m3",
                "-mcpu=apple-m3",
                "apple-m3",
            ),
            (
                CpuMicroarchTier::AppleM4,
                "apple-m4",
                "-mcpu=apple-m4",
                "apple-m4",
            ),
        ];

        for (tier, name, c_flag, rustc_cpu) in cases {
            assert_eq!(tier.as_str(), name);
            assert_eq!(CpuMicroarchTier::parse_tier(name), Some(tier));
            assert_eq!(
                CpuMicroarchTier::parse_tier(&name.to_ascii_uppercase()),
                Some(tier)
            );
            assert_eq!(tier.c_march_flag(), c_flag);
            assert_eq!(tier.rustc_target_cpu(), rustc_cpu);
        }
        assert_eq!(CpuMicroarchTier::parse_tier("unknown-cpu"), None);
    }
}
