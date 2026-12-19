//! Pure-Rust, zero-unsafe binary magic and header inspector across ELF64,
//! Mach-O 64, Mach-O universal fat binaries, PE64, WebAssembly, and scripts.

use serde::{Deserialize, Serialize};

/// Executable or artifact binary format recognized from header magic bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum BinaryFormat {
    Elf64,
    MachO64,
    MachOUniversal,
    Pe64,
    Wasm,
    Script,
    Unknown,
}

impl BinaryFormat {
    /// Returns a stable lowercase identifier for this binary format.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Elf64 => "elf64",
            Self::MachO64 => "macho64",
            Self::MachOUniversal => "macho-universal",
            Self::Pe64 => "pe64",
            Self::Wasm => "wasm",
            Self::Script => "script",
            Self::Unknown => "unknown",
        }
    }
}

/// Classifies the binary format of a raw byte slice from its leading magic bytes.
#[must_use]
pub fn detect_binary_format(bytes: &[u8]) -> BinaryFormat {
    inspect_binary_header(bytes).format
}

/// Summary extracted from a binary's header bytes without executing or loading it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BinaryHeaderSummary {
    pub format: BinaryFormat,
    pub arch_hint: Option<String>,
    pub pointer_width_bits: Option<u8>,
    pub magic_hex: String,
}

/// Inspects the leading bytes of an executable or script and classifies its
/// format, architecture hint, pointer width, and hex magic prefix.
#[must_use]
pub fn inspect_binary_header(bytes: &[u8]) -> BinaryHeaderSummary {
    let magic_hex = encode_hex(&bytes[..bytes.len().min(8)]);

    if let Some(summary) = try_parse_elf(bytes, &magic_hex) {
        return summary;
    }
    if let Some(summary) = try_parse_macho64(bytes, &magic_hex) {
        return summary;
    }
    if let Some(summary) = try_parse_macho_universal(bytes, &magic_hex) {
        return summary;
    }
    if let Some(summary) = try_parse_pe64(bytes, &magic_hex) {
        return summary;
    }
    if bytes.len() >= 4 && &bytes[0..4] == b"\0asm" {
        return BinaryHeaderSummary {
            format: BinaryFormat::Wasm,
            arch_hint: Some("wasm32".to_string()),
            pointer_width_bits: Some(32),
            magic_hex,
        };
    }
    if bytes.len() >= 2 && &bytes[0..2] == b"#!" {
        return BinaryHeaderSummary {
            format: BinaryFormat::Script,
            arch_hint: None,
            pointer_width_bits: None,
            magic_hex,
        };
    }

    BinaryHeaderSummary {
        format: BinaryFormat::Unknown,
        arch_hint: None,
        pointer_width_bits: None,
        magic_hex,
    }
}

fn try_parse_elf(bytes: &[u8], magic_hex: &str) -> Option<BinaryHeaderSummary> {
    if bytes.len() < 4 || &bytes[0..4] != b"\x7fELF" {
        return None;
    }
    let ei_class = bytes.get(4).copied();
    let ei_data = bytes.get(5).copied();
    if ei_class != Some(2) {
        return Some(BinaryHeaderSummary {
            format: BinaryFormat::Unknown,
            arch_hint: None,
            pointer_width_bits: if ei_class == Some(1) { Some(32) } else { None },
            magic_hex: magic_hex.to_string(),
        });
    }

    let arch_hint = if bytes.len() >= 20 {
        let machine_bytes = [bytes[18], bytes[19]];
        let machine = match ei_data {
            Some(1) => Some(u16::from_le_bytes(machine_bytes)),
            Some(2) => Some(u16::from_be_bytes(machine_bytes)),
            _ => None,
        };
        machine.map(elf_machine_to_arch)
    } else {
        None
    };

    Some(BinaryHeaderSummary {
        format: BinaryFormat::Elf64,
        arch_hint,
        pointer_width_bits: Some(64),
        magic_hex: magic_hex.to_string(),
    })
}

fn elf_machine_to_arch(machine: u16) -> String {
    match machine {
        0x003E => "x86_64".to_string(),
        0x00B7 => "aarch64".to_string(),
        0x00F3 => "riscv64".to_string(),
        0x0015 => "powerpc64".to_string(),
        0x0016 => "s390x".to_string(),
        0x0102 => "loongarch64".to_string(),
        other => format!("elf-machine-0x{other:04x}"),
    }
}

fn try_parse_macho64(bytes: &[u8], magic_hex: &str) -> Option<BinaryHeaderSummary> {
    if bytes.len() < 4 {
        return None;
    }
    let is_le = match &bytes[0..4] {
        [0xCF, 0xFA, 0xED, 0xFE] => true,
        [0xFE, 0xED, 0xFA, 0xCF] => false,
        _ => return None,
    };

    let arch_hint = if bytes.len() >= 8 {
        let raw = [bytes[4], bytes[5], bytes[6], bytes[7]];
        let cputype = if is_le {
            u32::from_le_bytes(raw)
        } else {
            u32::from_be_bytes(raw)
        };
        Some(macho_cputype_to_arch(cputype))
    } else {
        None
    };

    Some(BinaryHeaderSummary {
        format: BinaryFormat::MachO64,
        arch_hint,
        pointer_width_bits: Some(64),
        magic_hex: magic_hex.to_string(),
    })
}

fn macho_cputype_to_arch(cputype: u32) -> String {
    match cputype {
        0x0100_0007 => "x86_64".to_string(),
        0x0100_000C => "aarch64".to_string(),
        0x0100_0012 => "powerpc64".to_string(),
        other => format!("macho-cputype-0x{other:08x}"),
    }
}

fn try_parse_macho_universal(bytes: &[u8], magic_hex: &str) -> Option<BinaryHeaderSummary> {
    if bytes.len() < 8 {
        return None;
    }
    let stride = match &bytes[0..4] {
        [0xCA, 0xFE, 0xBA, 0xBE] => 20usize,
        [0xCA, 0xFE, 0xBA, 0xBF] => 32usize,
        _ => return None,
    };
    let nfat_arch = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    // Distinguish Mach-O universal binaries (small arch count) from Java class files
    // whose bytes 4..8 carry minor/major version (major >= 45 -> u32 >= 45).
    if nfat_arch == 0 || nfat_arch > 32 {
        return None;
    }

    let mut slice_archs = Vec::new();
    for idx in 0..(nfat_arch as usize) {
        let offset = 8 + idx * stride;
        if offset + 4 <= bytes.len() {
            let cputype = u32::from_be_bytes([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
            ]);
            slice_archs.push(macho_cputype_to_arch(cputype));
        }
    }

    let arch_hint = if slice_archs.is_empty() {
        Some("universal".to_string())
    } else {
        Some(format!("universal({})", slice_archs.join(",")))
    };

    Some(BinaryHeaderSummary {
        format: BinaryFormat::MachOUniversal,
        arch_hint,
        pointer_width_bits: Some(64),
        magic_hex: magic_hex.to_string(),
    })
}

fn try_parse_pe64(bytes: &[u8], magic_hex: &str) -> Option<BinaryHeaderSummary> {
    if bytes.len() < 0x40 || &bytes[0..2] != b"MZ" {
        return None;
    }
    let e_lfanew = u32::from_le_bytes([bytes[0x3C], bytes[0x3D], bytes[0x3E], bytes[0x3F]]) as usize;
    let pe_machine_end = e_lfanew.checked_add(6)?;
    if pe_machine_end > bytes.len() || &bytes[e_lfanew..e_lfanew + 4] != b"PE\0\0" {
        return None;
    }

    let machine = u16::from_le_bytes([bytes[e_lfanew + 4], bytes[e_lfanew + 5]]);
    let optional_magic = e_lfanew
        .checked_add(26)
        .filter(|&end| end <= bytes.len())
        .map(|_| u16::from_le_bytes([bytes[e_lfanew + 24], bytes[e_lfanew + 25]]));

    let is_64 = match optional_magic {
        Some(0x020B) => true,
        Some(0x010B) => false,
        _ => matches!(machine, 0x8664 | 0xAA64 | 0x5064),
    };

    let arch_hint = match machine {
        0x8664 => "x86_64".to_string(),
        0xAA64 => "aarch64".to_string(),
        0x5064 => "riscv64".to_string(),
        0x014C => "x86".to_string(),
        other => format!("pe-machine-0x{other:04x}"),
    };

    if is_64 {
        Some(BinaryHeaderSummary {
            format: BinaryFormat::Pe64,
            arch_hint: Some(arch_hint),
            pointer_width_bits: Some(64),
            magic_hex: magic_hex.to_string(),
        })
    } else {
        Some(BinaryHeaderSummary {
            format: BinaryFormat::Unknown,
            arch_hint: Some(arch_hint),
            pointer_width_bits: Some(32),
            magic_hex: magic_hex.to_string(),
        })
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;

    fn make_elf64(machine_le: u16) -> Vec<u8> {
        let mut buf = vec![0u8; 64];
        buf[0..4].copy_from_slice(b"\x7fELF");
        buf[4] = 2; // 64-bit
        buf[5] = 1; // little-endian
        buf[18..20].copy_from_slice(&machine_le.to_le_bytes());
        buf
    }

    fn make_macho64_le(cputype: u32) -> Vec<u8> {
        let mut buf = vec![0u8; 32];
        buf[0..4].copy_from_slice(&[0xCF, 0xFA, 0xED, 0xFE]);
        buf[4..8].copy_from_slice(&cputype.to_le_bytes());
        buf
    }

    fn make_pe64(machine: u16) -> Vec<u8> {
        let mut buf = vec![0u8; 0xB0];
        buf[0..2].copy_from_slice(b"MZ");
        let pe_off: u32 = 0x80;
        buf[0x3C..0x40].copy_from_slice(&pe_off.to_le_bytes());
        buf[0x80..0x84].copy_from_slice(b"PE\0\0");
        buf[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
        buf[0x98..0x9A].copy_from_slice(&0x020Bu16.to_le_bytes());
        buf
    }

    #[test]
    fn inspects_elf64_macho64_universal_pe64_wasm_and_scripts() {
        let elf_x86 = inspect_binary_header(&make_elf64(0x003E));
        assert_eq!(elf_x86.format, BinaryFormat::Elf64);
        assert_eq!(elf_x86.arch_hint.as_deref(), Some("x86_64"));
        assert_eq!(elf_x86.pointer_width_bits, Some(64));

        let elf_arm = inspect_binary_header(&make_elf64(0x00B7));
        assert_eq!(elf_arm.format, BinaryFormat::Elf64);
        assert_eq!(elf_arm.arch_hint.as_deref(), Some("aarch64"));
        assert_eq!(elf_arm.pointer_width_bits, Some(64));

        let macho_arm = inspect_binary_header(&make_macho64_le(0x0100_000C));
        assert_eq!(macho_arm.format, BinaryFormat::MachO64);
        assert_eq!(macho_arm.arch_hint.as_deref(), Some("aarch64"));
        assert_eq!(macho_arm.pointer_width_bits, Some(64));

        let macho_x86 = inspect_binary_header(&make_macho64_le(0x0100_0007));
        assert_eq!(macho_x86.format, BinaryFormat::MachO64);
        assert_eq!(macho_x86.arch_hint.as_deref(), Some("x86_64"));
        assert_eq!(macho_x86.pointer_width_bits, Some(64));

        let mut fat = vec![0u8; 48];
        fat[0..4].copy_from_slice(&[0xCA, 0xFE, 0xBA, 0xBE]);
        fat[4..8].copy_from_slice(&2u32.to_be_bytes());
        fat[8..12].copy_from_slice(&0x0100_000Cu32.to_be_bytes());
        fat[28..32].copy_from_slice(&0x0100_0007u32.to_be_bytes());
        let universal = inspect_binary_header(&fat);
        assert_eq!(universal.format, BinaryFormat::MachOUniversal);
        assert_eq!(
            universal.arch_hint.as_deref(),
            Some("universal(aarch64,x86_64)")
        );

        let pe_x86 = inspect_binary_header(&make_pe64(0x8664));
        assert_eq!(pe_x86.format, BinaryFormat::Pe64);
        assert_eq!(pe_x86.arch_hint.as_deref(), Some("x86_64"));
        assert_eq!(pe_x86.pointer_width_bits, Some(64));

        let wasm = inspect_binary_header(&[0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00]);
        assert_eq!(wasm.format, BinaryFormat::Wasm);
        assert_eq!(wasm.arch_hint.as_deref(), Some("wasm32"));
        assert_eq!(wasm.pointer_width_bits, Some(32));

        let script = inspect_binary_header(b"#!/usr/bin/env bash\necho hi\n");
        assert_eq!(script.format, BinaryFormat::Script);
        assert_eq!(script.arch_hint, None);
        assert_eq!(script.pointer_width_bits, None);

        let unknown = inspect_binary_header(b"plain text file");
        assert_eq!(unknown.format, BinaryFormat::Unknown);
    }

    #[test]
    fn detect_binary_format_covers_elf64_macho64_le_be_and_pe64() {
        assert_eq!(detect_binary_format(&make_elf64(0x003E)), BinaryFormat::Elf64);
        assert_eq!(
            detect_binary_format(&make_macho64_le(0x0100_000C)),
            BinaryFormat::MachO64
        );

        let mut macho_be = vec![0u8; 32];
        macho_be[0..4].copy_from_slice(&[0xFE, 0xED, 0xFA, 0xCF]);
        macho_be[4..8].copy_from_slice(&0x0100_0012u32.to_be_bytes());
        assert_eq!(detect_binary_format(&macho_be), BinaryFormat::MachO64);
        assert_eq!(
            inspect_binary_header(&macho_be).arch_hint.as_deref(),
            Some("powerpc64")
        );

        assert_eq!(detect_binary_format(&make_pe64(0x8664)), BinaryFormat::Pe64);
        assert_eq!(detect_binary_format(b""), BinaryFormat::Unknown);
        assert_eq!(BinaryFormat::Elf64.as_str(), "elf64");
        assert_eq!(BinaryFormat::MachO64.as_str(), "macho64");
        assert_eq!(BinaryFormat::Pe64.as_str(), "pe64");
    }

    #[test]
    fn inspects_real_nix_store_jq_binary_if_present() {
        let store = Path::new("/nix/store");
        if !store.is_dir() {
            return;
        }
        let Ok(entries) = fs::read_dir(store) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.contains("-jq-") {
                continue;
            }
            let candidate = entry.path().join("bin/jq");
            if let Ok(bytes) = fs::read(&candidate) {
                let summary = inspect_binary_header(&bytes);
                assert!(
                    matches!(
                        summary.format,
                        BinaryFormat::Elf64 | BinaryFormat::MachO64 | BinaryFormat::MachOUniversal
                    ),
                    "unexpected format for {}: {:?}",
                    candidate.display(),
                    summary
                );
                assert_eq!(summary.pointer_width_bits, Some(64));
                assert!(summary.arch_hint.is_some());
                return;
            }
        }
    }
}
