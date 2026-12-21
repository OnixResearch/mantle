//! Offline SLSA-4 `.note.mantle.provenance` signing, constant-memory ELF64 stamping,
//! and fail-closed quorum verification for self-verifying Mantle binaries.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs::File;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;
use std::path::PathBuf;

use data_encoding::HEXLOWER;
use ed25519_dalek::Signature;
use ed25519_dalek::Signer;
use ed25519_dalek::SigningKey;
use ed25519_dalek::VerifyingKey;
use serde::Deserialize;
use serde::Serialize;

use crate::elf_shrinkwrap::ElfStampReport;
use crate::elf_shrinkwrap::PROVENANCE_NOTE_SECTION;
use crate::elf_shrinkwrap::read_elf_provenance_constant_memory;
use crate::elf_shrinkwrap::stamp_elf_provenance_constant_memory;
use crate::errors::RunError;

/// Legacy schema identifier for unbound v1 [`MantleProvenanceClaims`] records.
pub const SLSA_PROVENANCE_SCHEMA_V1: &str = "mantle.slsa-provenance.v1";

/// Schema identifier for ELF `PT_LOAD`-bound v2 [`MantleProvenanceClaims`] records.
pub const SLSA_PROVENANCE_SCHEMA_V2: &str = "mantle-slsa-provenance-v2";

/// Domain separation prefix for Ed25519 signatures over provenance claims.
pub const SLSA_SIGNING_DOMAIN: &str = "mantle.slsa-provenance.sig.v1";

const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ELF64_EHDR_SIZE: usize = 64;
const ELF64_PHDR_SIZE: usize = 56;
const ELF64_SHDR_SIZE: usize = 64;
const MAX_PROGRAMS: usize = 4_096;
const MAX_SECTIONS: usize = 65_535;
const MAX_SHSTRTAB_BYTES: usize = 16 * 1024 * 1024;
const PT_LOAD: u32 = 1;
const SHN_XINDEX: u16 = 0xffff;
const PT_LOAD_HASH_DOMAIN: &[u8] = b"mantle.elf64.pt-load.v2\0";
const PT_LOAD_STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Resolves deterministic build timestamp from `SOURCE_DATE_EPOCH`, defaulting to `0` when unset.
#[must_use]
pub fn resolve_deterministic_built_at_unix_s() -> u64 {
    std::env::var("SOURCE_DATE_EPOCH").ok().and_then(|raw| raw.trim().parse::<u64>().ok()).unwrap_or(0)
}

/// A single builder/verifier quorum signature over canonical provenance claims.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QuorumSignatureEntry {
    pub signer_id: String,
    pub pubkey_hex: String,
    pub signature_hex: String,
}

/// Canonical SLSA-4 build provenance claims embedded into an ELF64 binary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MantleProvenanceClaims {
    pub schema: String,
    pub action_digest: String,
    pub sandbox_profile_hash: String,
    pub source_blake3: String,
    pub output_name: String,
    pub builder_endpoint_id: String,
    pub built_at_unix_s: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub elf_load_segments_blake3: String,
}

/// Signed provenance envelope stored inside `.note.mantle.provenance`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SignedBinaryProvenance {
    pub claims: MantleProvenanceClaims,
    pub claims_blake3: String,
    pub quorum_signatures: Vec<QuorumSignatureEntry>,
}

/// Offline verification policy enforced against a binary's embedded provenance.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BinaryVerifyPolicy {
    pub trusted_pubkeys_hex: Vec<String>,
    pub min_quorum: usize,
    pub expected_sandbox_hash: Option<String>,
    pub expected_source_blake3: Option<String>,
}

/// Extra verification knobs; defaults to strict fail-closed v2 enforcement.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BinaryVerifyOptions {
    /// Explicit opt-in to accept legacy unbound `mantle.slsa-provenance.v1` notes.
    pub allow_legacy_v1: bool,
}

/// Structured result of offline `.note.mantle.provenance` verification.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BinaryVerifyReport {
    pub elf_path: PathBuf,
    pub verified: bool,
    pub claims: Option<MantleProvenanceClaims>,
    pub valid_trusted_signers: Vec<String>,
    pub rejected_signatures: Vec<String>,
    pub failure_reasons: Vec<String>,
}

fn is_valid_blake3_hex(hex: &str) -> bool {
    hex.len() == 64 && HEXLOWER.decode(hex.as_bytes()).is_ok_and(|bytes| bytes.len() == 32)
}

fn read_u16_le(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([bytes[offset], bytes[offset + 1], bytes[offset + 2], bytes[offset + 3]])
}

fn read_u64_le(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ])
}

fn find_provenance_note_file_range(
    file: &mut File,
    ehdr: &[u8; ELF64_EHDR_SIZE],
    file_len: u64,
) -> Result<Option<(u64, u64)>, RunError> {
    let e_shoff = read_u64_le(ehdr, 40);
    let e_shentsize = read_u16_le(ehdr, 58);
    let e_shnum = read_u16_le(ehdr, 60);
    let e_shstrndx = read_u16_le(ehdr, 62);

    if e_shoff == 0 || e_shnum == 0 {
        return Ok(None);
    }
    if usize::from(e_shentsize) != ELF64_SHDR_SIZE || usize::from(e_shnum) > MAX_SECTIONS {
        return Err(RunError::Internal("invalid ELF64 section header table".to_string()));
    }
    if e_shstrndx == SHN_XINDEX || e_shstrndx >= e_shnum {
        return Ok(None);
    }
    let shdr_len = u64::from(e_shnum)
        .checked_mul(ELF64_SHDR_SIZE as u64)
        .ok_or_else(|| RunError::Internal("section header table size overflow".to_string()))?;
    let shdr_end = e_shoff
        .checked_add(shdr_len)
        .ok_or_else(|| RunError::Internal("section header table offset overflow".to_string()))?;
    if shdr_end > file_len {
        return Err(RunError::Internal("ELF64 section header table truncated".to_string()));
    }

    let mut shdr_bytes = vec![0u8; usize::from(e_shnum) * ELF64_SHDR_SIZE];
    file.seek(SeekFrom::Start(e_shoff))
        .and_then(|_| file.read_exact(&mut shdr_bytes))
        .map_err(|err| RunError::Internal(format!("failed to read ELF64 section headers: {err}")))?;

    let shstr_base = usize::from(e_shstrndx) * ELF64_SHDR_SIZE;
    let shstr_off = read_u64_le(&shdr_bytes, shstr_base + 24);
    let shstr_size_u64 = read_u64_le(&shdr_bytes, shstr_base + 32);
    let shstr_size = usize::try_from(shstr_size_u64)
        .map_err(|_| RunError::Internal(".shstrtab size exceeds addressable range".to_string()))?;
    if shstr_size > MAX_SHSTRTAB_BYTES {
        return Err(RunError::Internal(format!(".shstrtab size {shstr_size} exceeds limit {MAX_SHSTRTAB_BYTES}")));
    }
    let shstr_end = shstr_off
        .checked_add(shstr_size_u64)
        .ok_or_else(|| RunError::Internal(".shstrtab offset overflow".to_string()))?;
    if shstr_end > file_len {
        return Err(RunError::Internal(".shstrtab truncated".to_string()));
    }

    let mut shstrtab = vec![0u8; shstr_size];
    file.seek(SeekFrom::Start(shstr_off))
        .and_then(|_| file.read_exact(&mut shstrtab))
        .map_err(|err| RunError::Internal(format!("failed to read .shstrtab: {err}")))?;

    for idx in 0..usize::from(e_shnum) {
        let base = idx * ELF64_SHDR_SIZE;
        let name_off = usize::try_from(read_u32_le(&shdr_bytes, base)).unwrap_or(usize::MAX);
        if name_off >= shstrtab.len() {
            continue;
        }
        let tail = &shstrtab[name_off..];
        let nul_pos = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
        if &tail[..nul_pos] == PROVENANCE_NOTE_SECTION.as_bytes() {
            let note_off = read_u64_le(&shdr_bytes, base + 24);
            let note_size = read_u64_le(&shdr_bytes, base + 32);
            let note_end = note_off
                .checked_add(note_size)
                .ok_or_else(|| RunError::Internal("provenance note section range overflow".to_string()))?;
            return Ok(Some((note_off, note_end)));
        }
    }
    Ok(None)
}

/// Mask `e_shoff` (`40..48`) and `e_shnum` (`60..62`) in file-offset view `0..64` so
/// stamping `.note.mantle.provenance` at EOF leaves the `PT_LOAD` hash invariant when
/// the first `PT_LOAD` segment begins at file offset `0`.
fn mask_section_table_header_fields(file_offset: u64, buf: &mut [u8]) {
    let buf_end = file_offset.saturating_add(buf.len() as u64);
    for (field_start, field_end) in [(40u64, 48u64), (60u64, 62u64)] {
        let overlap_start = file_offset.max(field_start);
        let overlap_end = buf_end.min(field_end);
        if overlap_start < overlap_end {
            let start_idx = usize::try_from(overlap_start - file_offset).unwrap_or(0);
            let end_idx = usize::try_from(overlap_end - file_offset).unwrap_or(buf.len());
            buf[start_idx..end_idx].fill(0);
        }
    }
}

/// Streams and computes the 64-hex BLAKE3 binding digest over an ELF64 little-endian binary's
/// `e_machine || e_entry || sorted PT_LOAD headers & segment bytes` in O(1) memory.
///
/// Rejects ELF binaries with zero `PT_LOAD` segments or any `PT_LOAD` segment whose file range
/// overlaps `.note.mantle.provenance`.
pub fn compute_elf_load_segments_blake3(elf_path: &Path) -> Result<String, RunError> {
    let mut file = File::open(elf_path).map_err(|err| {
        RunError::Internal(format!("failed to open ELF binary {} for PT_LOAD hashing: {err}", elf_path.display()))
    })?;
    let file_len = file
        .metadata()
        .map_err(|err| RunError::Internal(format!("failed to stat ELF binary {}: {err}", elf_path.display())))?
        .len();
    if file_len < ELF64_EHDR_SIZE as u64 {
        return Err(RunError::Internal(format!(
            "ELF binary {} is truncated before 64-byte header",
            elf_path.display()
        )));
    }

    let mut ehdr = [0u8; ELF64_EHDR_SIZE];
    file.read_exact(&mut ehdr)
        .map_err(|err| RunError::Internal(format!("failed to read ELF64 header of {}: {err}", elf_path.display())))?;
    if ehdr[0..4] != ELF_MAGIC || ehdr[4] != ELFCLASS64 || ehdr[5] != ELFDATA2LSB {
        return Err(RunError::Internal(format!("{} is not a little-endian ELF64 binary", elf_path.display())));
    }

    let e_machine = read_u16_le(&ehdr, 18);
    let e_entry = read_u64_le(&ehdr, 24);
    let e_phoff = read_u64_le(&ehdr, 32);
    let e_phentsize = read_u16_le(&ehdr, 54);
    let e_phnum = read_u16_le(&ehdr, 56);

    if e_phoff == 0
        || e_phnum == 0
        || usize::from(e_phentsize) != ELF64_PHDR_SIZE
        || usize::from(e_phnum) > MAX_PROGRAMS
    {
        return Err(RunError::Internal(format!(
            "ELF binary {} has no valid program header table (phoff={e_phoff}, phnum={e_phnum}, phentsize={e_phentsize})",
            elf_path.display()
        )));
    }
    let ph_len = u64::from(e_phnum)
        .checked_mul(ELF64_PHDR_SIZE as u64)
        .ok_or_else(|| RunError::Internal("program header table size overflow".to_string()))?;
    let ph_end = e_phoff
        .checked_add(ph_len)
        .ok_or_else(|| RunError::Internal("program header table offset overflow".to_string()))?;
    if ph_end > file_len {
        return Err(RunError::Internal(format!(
            "ELF binary {} program header table extends past EOF",
            elf_path.display()
        )));
    }

    let note_range = find_provenance_note_file_range(&mut file, &ehdr, file_len)?;
    if let Some((note_start, note_end)) = note_range
        && note_end > note_start
        && e_phoff < note_end
        && note_start < ph_end
    {
        return Err(RunError::Internal(format!(
            "program header table [{e_phoff}..{ph_end}) overlaps {PROVENANCE_NOTE_SECTION} [{note_start}..{note_end}) in {}",
            elf_path.display()
        )));
    }

    let mut phdr_bytes = vec![0u8; usize::from(e_phnum) * ELF64_PHDR_SIZE];
    file.seek(SeekFrom::Start(e_phoff)).and_then(|_| file.read_exact(&mut phdr_bytes)).map_err(|err| {
        RunError::Internal(format!("failed to read ELF64 program headers of {}: {err}", elf_path.display()))
    })?;

    #[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
    struct PtLoadEntry {
        p_vaddr: u64,
        p_offset: u64,
        p_filesz: u64,
        p_memsz: u64,
        p_flags: u32,
        p_align: u64,
        p_paddr: u64,
        raw: [u8; ELF64_PHDR_SIZE],
    }

    let mut pt_loads = Vec::new();
    for idx in 0..usize::from(e_phnum) {
        let base = idx * ELF64_PHDR_SIZE;
        let p_type = read_u32_le(&phdr_bytes, base);
        if p_type != PT_LOAD {
            continue;
        }
        let p_flags = read_u32_le(&phdr_bytes, base + 4);
        let p_offset = read_u64_le(&phdr_bytes, base + 8);
        let p_vaddr = read_u64_le(&phdr_bytes, base + 16);
        let p_paddr = read_u64_le(&phdr_bytes, base + 24);
        let p_filesz = read_u64_le(&phdr_bytes, base + 32);
        let p_memsz = read_u64_le(&phdr_bytes, base + 40);
        let p_align = read_u64_le(&phdr_bytes, base + 48);

        let seg_end = p_offset
            .checked_add(p_filesz)
            .ok_or_else(|| RunError::Internal("PT_LOAD segment offset overflow".to_string()))?;
        if seg_end > file_len {
            return Err(RunError::Internal(format!(
                "PT_LOAD segment [{p_offset}..{seg_end}) in {} extends past EOF ({file_len})",
                elf_path.display()
            )));
        }
        if let Some((note_start, note_end)) = note_range
            && note_end > note_start
            && p_filesz > 0
            && p_offset < note_end
            && note_start < seg_end
        {
            return Err(RunError::Internal(format!(
                "PT_LOAD segment [{p_offset}..{seg_end}) overlaps {PROVENANCE_NOTE_SECTION} [{note_start}..{note_end}) in {}",
                elf_path.display()
            )));
        }

        let mut raw = [0u8; ELF64_PHDR_SIZE];
        raw.copy_from_slice(&phdr_bytes[base..base + ELF64_PHDR_SIZE]);
        pt_loads.push(PtLoadEntry {
            p_vaddr,
            p_offset,
            p_filesz,
            p_memsz,
            p_flags,
            p_align,
            p_paddr,
            raw,
        });
    }

    if pt_loads.is_empty() {
        return Err(RunError::Internal(format!("ELF binary {} has zero PT_LOAD segments", elf_path.display())));
    }

    pt_loads.sort();

    let mut hasher = blake3::Hasher::new();
    hasher.update(PT_LOAD_HASH_DOMAIN);
    hasher.update(&e_machine.to_le_bytes());
    hasher.update(&e_entry.to_le_bytes());
    hasher.update(&e_phoff.to_le_bytes());
    hasher.update(&e_phentsize.to_le_bytes());
    hasher.update(&e_phnum.to_le_bytes());
    hasher.update(&phdr_bytes);
    hasher.update(&(pt_loads.len() as u64).to_le_bytes());

    let mut chunk_buf = [0u8; PT_LOAD_STREAM_CHUNK_BYTES];
    for seg in &pt_loads {
        hasher.update(&seg.raw);
        file.seek(SeekFrom::Start(seg.p_offset)).map_err(|err| {
            RunError::Internal(format!(
                "failed to seek to PT_LOAD offset {} in {}: {err}",
                seg.p_offset,
                elf_path.display()
            ))
        })?;
        let mut remaining = seg.p_filesz;
        let mut cur_offset = seg.p_offset;
        while remaining > 0 {
            let to_read =
                usize::try_from(remaining.min(PT_LOAD_STREAM_CHUNK_BYTES as u64)).unwrap_or(PT_LOAD_STREAM_CHUNK_BYTES);
            file.read_exact(&mut chunk_buf[..to_read]).map_err(|err| {
                RunError::Internal(format!(
                    "failed to read PT_LOAD bytes at offset {cur_offset} in {}: {err}",
                    elf_path.display()
                ))
            })?;
            if cur_offset < ELF64_EHDR_SIZE as u64 {
                mask_section_table_header_fields(cur_offset, &mut chunk_buf[..to_read]);
            }
            hasher.update(&chunk_buf[..to_read]);
            remaining -= to_read as u64;
            cur_offset += to_read as u64;
        }
    }

    Ok(hasher.finalize().to_hex().to_string())
}

/// Computes the canonical `blake3:<64-hex>` digest of `claims`.
pub fn compute_claims_blake3(claims: &MantleProvenanceClaims) -> Result<String, RunError> {
    let canonical_json = serde_json::to_vec(claims)
        .map_err(|err| RunError::Internal(format!("failed to serialize provenance claims canonically: {err}")))?;
    Ok(format!("blake3:{}", blake3::hash(&canonical_json).to_hex()))
}

fn domain_signing_message(claims_blake3: &str) -> Vec<u8> {
    let mut msg = Vec::with_capacity(SLSA_SIGNING_DOMAIN.len() + 1 + claims_blake3.len());
    msg.extend_from_slice(SLSA_SIGNING_DOMAIN.as_bytes());
    msg.push(0);
    msg.extend_from_slice(claims_blake3.as_bytes());
    msg
}

fn validate_claims_for_signing(claims: &MantleProvenanceClaims) -> Result<(), RunError> {
    if claims.schema != SLSA_PROVENANCE_SCHEMA_V2 {
        return Err(RunError::Internal(format!(
            "unsupported provenance schema `{}` (expected `{SLSA_PROVENANCE_SCHEMA_V2}`)",
            claims.schema
        )));
    }
    if !is_valid_blake3_hex(&claims.elf_load_segments_blake3) {
        return Err(RunError::Internal(format!(
            "invalid elf_load_segments_blake3 `{}` (expected 64 lowercase hex characters)",
            claims.elf_load_segments_blake3
        )));
    }
    Ok(())
}

/// Signs [`MantleProvenanceClaims`] with one or more Ed25519 signers using
/// domain-separated signatures bound to the canonical claims BLAKE3 digest.
pub fn sign_provenance_claims(
    claims: &MantleProvenanceClaims,
    signers: &[(&str, &SigningKey)],
) -> Result<SignedBinaryProvenance, RunError> {
    validate_claims_for_signing(claims)?;
    if signers.is_empty() {
        return Err(RunError::Internal(
            "at least one Ed25519 signer is required to sign provenance claims".to_string(),
        ));
    }

    let claims_blake3 = compute_claims_blake3(claims)?;
    let signing_msg = domain_signing_message(&claims_blake3);

    let mut quorum_signatures = Vec::with_capacity(signers.len());
    for &(signer_id, signing_key) in signers {
        if signer_id.trim().is_empty() {
            return Err(RunError::Internal("signer_id must not be empty".to_string()));
        }
        let verifying_key = signing_key.verifying_key();
        let signature = signing_key.sign(&signing_msg);
        quorum_signatures.push(QuorumSignatureEntry {
            signer_id: signer_id.to_string(),
            pubkey_hex: HEXLOWER.encode(verifying_key.as_bytes()),
            signature_hex: HEXLOWER.encode(&signature.to_bytes()),
        });
    }

    Ok(SignedBinaryProvenance {
        claims: claims.clone(),
        claims_blake3,
        quorum_signatures,
    })
}

/// Signs [`MantleProvenanceClaims`] using a Mantle [`crunch_build::KeyPair`]
/// (`nix_compat::narinfo::SigningKey` + `VerifyingKey`) without exposing raw secret bytes.
pub fn sign_provenance_claims_with_narinfo_keypair(
    claims: &MantleProvenanceClaims,
    keypair: &crunch_build::KeyPair,
) -> Result<SignedBinaryProvenance, RunError> {
    validate_claims_for_signing(claims)?;
    let signer_id = keypair.verifying_key.name();
    if signer_id.trim().is_empty() {
        return Err(RunError::Internal("signing keypair name must not be empty".to_string()));
    }
    let claims_blake3 = compute_claims_blake3(claims)?;
    let signing_msg = domain_signing_message(&claims_blake3);
    let signature_ref = keypair.signing_key.sign(&signing_msg);
    let pubkey_bytes = keypair.verifying_key.public_key_bytes();
    let quorum_signatures = vec![QuorumSignatureEntry {
        signer_id: signer_id.to_string(),
        pubkey_hex: HEXLOWER.encode(&pubkey_bytes),
        signature_hex: HEXLOWER.encode(signature_ref.bytes()),
    }];
    Ok(SignedBinaryProvenance {
        claims: claims.clone(),
        claims_blake3,
        quorum_signatures,
    })
}

/// Stamps a [`SignedBinaryProvenance`] JSON envelope into an ELF64 binary's
/// `.note.mantle.provenance` section in O(1) memory relative to binary size.
pub fn stamp_signed_provenance_on_elf(
    elf_path: &Path,
    provenance: &SignedBinaryProvenance,
) -> Result<ElfStampReport, RunError> {
    let payload = serde_json::to_vec(provenance)
        .map_err(|err| RunError::Internal(format!("failed to encode signed provenance JSON: {err}")))?;
    stamp_elf_provenance_constant_memory(elf_path, &payload)
}

/// Verifies an ELF64 binary's `.note.mantle.provenance` section completely offline
/// in O(1) memory relative to binary size, failing closed on v1 unbound notes and
/// verifying `elf_load_segments_blake3` against the ELF's `PT_LOAD` segments.
pub fn verify_elf_provenance_offline(
    elf_path: &Path,
    policy: &BinaryVerifyPolicy,
) -> Result<BinaryVerifyReport, RunError> {
    verify_elf_provenance_offline_with_options(elf_path, policy, BinaryVerifyOptions::default())
}

/// Verifies an ELF64 binary's `.note.mantle.provenance` section completely offline
/// with explicit [`BinaryVerifyOptions`].
///
/// Fails closed on missing/corrupt notes, schema mismatch, unbound v1 notes (unless
/// `options.allow_legacy_v1` is explicitly enabled), `PT_LOAD` digest mismatch or note overlap,
/// tampered claims, untrusted keys, invalid or malleable Ed25519 signatures, sybil duplicate
/// signatures from the same public key, insufficient quorum, or sandbox/source
/// digest mismatches.
pub fn verify_elf_provenance_offline_with_options(
    elf_path: &Path,
    policy: &BinaryVerifyPolicy,
    options: BinaryVerifyOptions,
) -> Result<BinaryVerifyReport, RunError> {
    let Some(raw_note) = read_elf_provenance_constant_memory(elf_path)? else {
        return Ok(BinaryVerifyReport {
            elf_path: elf_path.to_path_buf(),
            verified: false,
            claims: None,
            valid_trusted_signers: Vec::new(),
            rejected_signatures: Vec::new(),
            failure_reasons: vec![format!("missing {PROVENANCE_NOTE_SECTION} ELF note section")],
        });
    };

    let provenance: SignedBinaryProvenance = match serde_json::from_slice(&raw_note) {
        Ok(parsed) => parsed,
        Err(err) => {
            return Ok(BinaryVerifyReport {
                elf_path: elf_path.to_path_buf(),
                verified: false,
                claims: None,
                valid_trusted_signers: Vec::new(),
                rejected_signatures: Vec::new(),
                failure_reasons: vec![format!("invalid provenance JSON payload: {err}")],
            });
        }
    };

    let mut failure_reasons = Vec::new();
    let mut valid_trusted_signers = Vec::new();
    let mut rejected_signatures = Vec::new();

    match provenance.claims.schema.as_str() {
        SLSA_PROVENANCE_SCHEMA_V2 => {
            if !is_valid_blake3_hex(&provenance.claims.elf_load_segments_blake3) {
                failure_reasons.push(format!(
                    "invalid elf_load_segments_blake3 `{}` (expected 64 lowercase hex characters)",
                    provenance.claims.elf_load_segments_blake3
                ));
            } else {
                match compute_elf_load_segments_blake3(elf_path) {
                    Ok(actual_elf_digest) => {
                        if actual_elf_digest != provenance.claims.elf_load_segments_blake3 {
                            failure_reasons.push(format!(
                                "elf_load_segments_blake3 mismatch: recorded `{}` != computed `{actual_elf_digest}`",
                                provenance.claims.elf_load_segments_blake3
                            ));
                        }
                    }
                    Err(err) => {
                        failure_reasons.push(format!("failed to hash ELF PT_LOAD segments: {err}"));
                    }
                }
            }
        }
        SLSA_PROVENANCE_SCHEMA_V1 => {
            if !options.allow_legacy_v1 {
                failure_reasons.push(format!(
                    "legacy unbound provenance schema `{SLSA_PROVENANCE_SCHEMA_V1}` rejected (requires `{SLSA_PROVENANCE_SCHEMA_V2}` bound to ELF PT_LOAD segments)"
                ));
            }
        }
        other => {
            failure_reasons
                .push(format!("unexpected provenance schema `{other}` (expected `{SLSA_PROVENANCE_SCHEMA_V2}`)"));
        }
    }

    let recomputed_blake3 = compute_claims_blake3(&provenance.claims)?;
    if provenance.claims_blake3 != recomputed_blake3 {
        failure_reasons.push(format!(
            "claims_blake3 mismatch: recorded `{}` != recomputed `{recomputed_blake3}`",
            provenance.claims_blake3
        ));
    }

    if policy.min_quorum == 0 {
        failure_reasons.push("policy min_quorum must be at least 1".to_string());
    }

    if let Some(expected_sandbox) = &policy.expected_sandbox_hash
        && provenance.claims.sandbox_profile_hash != *expected_sandbox
    {
        failure_reasons.push(format!(
            "sandbox_profile_hash mismatch: got `{}` != expected `{expected_sandbox}`",
            provenance.claims.sandbox_profile_hash
        ));
    }

    if let Some(expected_source) = &policy.expected_source_blake3
        && provenance.claims.source_blake3 != *expected_source
    {
        failure_reasons.push(format!(
            "source_blake3 mismatch: got `{}` != expected `{expected_source}`",
            provenance.claims.source_blake3
        ));
    }

    let trusted_keys: BTreeSet<String> = policy
        .trusted_pubkeys_hex
        .iter()
        .map(|k| k.trim().to_ascii_lowercase())
        .filter(|k| !k.is_empty())
        .collect();

    let signing_msg = domain_signing_message(&recomputed_blake3);
    let mut seen_trusted_pubkeys: BTreeSet<String> = BTreeSet::new();

    for entry in &provenance.quorum_signatures {
        let pubkey_norm = entry.pubkey_hex.trim().to_ascii_lowercase();
        if !trusted_keys.contains(&pubkey_norm) {
            rejected_signatures.push(format!("{}: untrusted public key `{pubkey_norm}`", entry.signer_id));
            continue;
        }
        if seen_trusted_pubkeys.contains(&pubkey_norm) {
            rejected_signatures.push(format!(
                "{}: duplicate signature from public key `{pubkey_norm}` (sybil rejected)",
                entry.signer_id
            ));
            continue;
        }

        let verifying_key = match decode_verifying_key(&pubkey_norm) {
            Ok(vk) => vk,
            Err(reason) => {
                rejected_signatures.push(format!("{}: {reason}", entry.signer_id));
                continue;
            }
        };

        let signature = match decode_signature(&entry.signature_hex) {
            Ok(sig) => sig,
            Err(reason) => {
                rejected_signatures.push(format!("{}: {reason}", entry.signer_id));
                continue;
            }
        };

        if let Err(err) = verifying_key.verify_strict(&signing_msg, &signature) {
            rejected_signatures.push(format!("{}: Ed25519 signature verification failed ({err})", entry.signer_id));
            continue;
        }

        seen_trusted_pubkeys.insert(pubkey_norm);
        valid_trusted_signers.push(entry.signer_id.clone());
    }

    if valid_trusted_signers.len() < policy.min_quorum {
        failure_reasons.push(format!(
            "quorum not met: {} distinct trusted signer(s) verified, {} required",
            valid_trusted_signers.len(),
            policy.min_quorum
        ));
    }

    let verified = failure_reasons.is_empty();
    Ok(BinaryVerifyReport {
        elf_path: elf_path.to_path_buf(),
        verified,
        claims: Some(provenance.claims),
        valid_trusted_signers,
        rejected_signatures,
        failure_reasons,
    })
}

/// Renders a human-readable verification report with optional ANSI colors.
pub fn render_binary_verify_report(report: &BinaryVerifyReport, color: bool) -> String {
    let (green, red, yellow, dim, reset) = if color {
        ("\x1b[32;1m", "\x1b[31;1m", "\x1b[33m", "\x1b[2m", "\x1b[0m")
    } else {
        ("", "", "", "", "")
    };

    let mut out = String::new();
    let badge = if report.verified {
        format!("{green}VERIFIED{reset}")
    } else {
        format!("{red}FAILED{reset}")
    };
    let _ = writeln!(out, "[{badge}] {}", report.elf_path.display());

    if let Some(claims) = &report.claims {
        let _ = writeln!(out, "  {dim}schema:{reset}          {}", claims.schema);
        let _ = writeln!(out, "  {dim}output:{reset}          {}", claims.output_name);
        let _ = writeln!(out, "  {dim}action_digest:{reset}   {}", claims.action_digest);
        let _ = writeln!(out, "  {dim}sandbox_profile:{reset} {}", claims.sandbox_profile_hash);
        let _ = writeln!(out, "  {dim}source_blake3:{reset}   {}", claims.source_blake3);
        if !claims.elf_load_segments_blake3.is_empty() {
            let _ = writeln!(out, "  {dim}elf_pt_load:{reset}     {}", claims.elf_load_segments_blake3);
        }
        let _ = writeln!(
            out,
            "  {dim}builder:{reset}         {} (built_at={})",
            claims.builder_endpoint_id, claims.built_at_unix_s
        );
    }

    if report.valid_trusted_signers.is_empty() {
        let _ = writeln!(out, "  {dim}trusted_signers:{reset} none");
    } else {
        let _ = writeln!(
            out,
            "  {dim}trusted_signers:{reset} {} ({})",
            report.valid_trusted_signers.len(),
            report.valid_trusted_signers.join(", ")
        );
    }

    for rejected in &report.rejected_signatures {
        let _ = writeln!(out, "  {yellow}rejected_sig:{reset}    {rejected}");
    }
    for reason in &report.failure_reasons {
        let _ = writeln!(out, "  {red}failure:{reset}         {reason}");
    }

    out
}

fn decode_verifying_key(pubkey_hex: &str) -> Result<VerifyingKey, String> {
    let bytes = HEXLOWER.decode(pubkey_hex.as_bytes()).map_err(|err| format!("invalid hex pubkey: {err}"))?;
    let array: [u8; 32] = bytes.try_into().map_err(|_| "pubkey must be exactly 32 bytes".to_string())?;
    VerifyingKey::from_bytes(&array).map_err(|err| format!("invalid Ed25519 pubkey: {err}"))
}

fn decode_signature(sig_hex: &str) -> Result<Signature, String> {
    let normalized = sig_hex.trim().to_ascii_lowercase();
    let bytes = HEXLOWER.decode(normalized.as_bytes()).map_err(|err| format!("invalid hex signature: {err}"))?;
    let array: [u8; 64] = bytes.try_into().map_err(|_| "signature must be exactly 64 bytes".to_string())?;
    Ok(Signature::from_bytes(&array))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    use super::*;

    fn find_real_nix_jq() -> PathBuf {
        if let Ok(output) = Command::new("which").arg("jq").output()
            && output.status.success()
        {
            let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if let Ok(canon) = fs::canonicalize(raw)
                && canon.to_string_lossy().starts_with("/nix/store/")
            {
                return canon;
            }
        }
        // Scan /nix/store/*-jq-*/bin/jq directly if `jq` is not on PATH.
        if let Ok(entries) = fs::read_dir("/nix/store") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.contains("-jq-") {
                    let candidate = entry.path().join("bin/jq");
                    if candidate.is_file() {
                        return candidate;
                    }
                }
            }
        }
        std::env::current_exe().expect("fallback to current test executable")
    }

    fn copy_executable(src: &Path, dst: &Path) {
        fs::copy(src, dst).expect("copy ELF binary");
        let mut perms = fs::metadata(dst).expect("metadata").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(dst, perms).expect("chmod 0755");
    }

    fn sample_claims_for_elf(elf_path: &Path) -> MantleProvenanceClaims {
        MantleProvenanceClaims {
            schema: SLSA_PROVENANCE_SCHEMA_V2.to_string(),
            action_digest: "blake3:1111111111111111111111111111111111111111111111111111111111111111".to_string(),
            sandbox_profile_hash: "blake3:2222222222222222222222222222222222222222222222222222222222222222".to_string(),
            source_blake3: "blake3:3333333333333333333333333333333333333333333333333333333333333333".to_string(),
            output_name: "bin/jq".to_string(),
            builder_endpoint_id: "builder-node-alpha".to_string(),
            built_at_unix_s: 1_760_000_000,
            elf_load_segments_blake3: compute_elf_load_segments_blake3(elf_path).expect("compute ELF PT_LOAD blake3"),
        }
    }

    fn key_hex(key: &SigningKey) -> String {
        HEXLOWER.encode(key.verifying_key().as_bytes())
    }

    #[test]
    fn real_elf64_stamped_with_two_independent_keys_verifies_and_executes_cleanly() {
        let src_jq = find_real_nix_jq();
        let tmp = tempfile::tempdir().expect("tempdir");
        let dst_jq = tmp.path().join("jq-verified");
        copy_executable(&src_jq, &dst_jq);

        let key_a = SigningKey::from_bytes(&[0x11u8; 32]);
        let key_b = SigningKey::from_bytes(&[0x22u8; 32]);
        let claims = sample_claims_for_elf(&dst_jq);

        let signed = sign_provenance_claims(&claims, &[("builder-a", &key_a), ("builder-b", &key_b)])
            .expect("sign provenance claims");
        let stamp_report = stamp_signed_provenance_on_elf(&dst_jq, &signed).expect("stamp ELF provenance");
        assert_eq!(stamp_report.section_name, PROVENANCE_NOTE_SECTION);
        assert!(stamp_report.file_size_after > stamp_report.file_size_before);

        let policy = BinaryVerifyPolicy {
            trusted_pubkeys_hex: vec![key_hex(&key_a), key_hex(&key_b)],
            min_quorum: 2,
            expected_sandbox_hash: Some(claims.sandbox_profile_hash.clone()),
            expected_source_blake3: Some(claims.source_blake3.clone()),
        };

        let report = verify_elf_provenance_offline(&dst_jq, &policy).expect("verify stamped binary");
        assert!(report.verified, "expected verified report: {report:?}");
        assert_eq!(report.valid_trusted_signers, vec!["builder-a", "builder-b"]);
        assert!(report.rejected_signatures.is_empty());
        assert!(report.failure_reasons.is_empty());
        assert_eq!(report.claims.as_ref(), Some(&claims));

        let rendered_plain = render_binary_verify_report(&report, false);
        assert!(rendered_plain.contains("[VERIFIED]"));
        assert!(rendered_plain.contains("builder-a, builder-b"));
        assert!(rendered_plain.contains("elf_pt_load:"));
        let rendered_color = render_binary_verify_report(&report, true);
        assert!(rendered_color.contains("\x1b[32;1mVERIFIED\x1b[0m"));

        // Verify the stamped ELF64 binary STILL executes cleanly!
        let output = Command::new(&dst_jq).arg("--version").output().expect("execute stamped jq");
        assert!(
            output.status.success(),
            "stamped binary failed to execute: status={:?}, stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn patching_single_byte_in_pt_load_fails_closed() {
        let src_jq = find_real_nix_jq();
        let tmp = tempfile::tempdir().expect("tempdir");
        let dst_jq = tmp.path().join("jq-patched-pt-load");
        copy_executable(&src_jq, &dst_jq);

        let key_a = SigningKey::from_bytes(&[0x15u8; 32]);
        let claims = sample_claims_for_elf(&dst_jq);
        let signed = sign_provenance_claims(&claims, &[("builder-a", &key_a)]).expect("sign v2 claims");
        stamp_signed_provenance_on_elf(&dst_jq, &signed).expect("stamp ELF");

        let policy = BinaryVerifyPolicy {
            trusted_pubkeys_hex: vec![key_hex(&key_a)],
            min_quorum: 1,
            expected_sandbox_hash: None,
            expected_source_blake3: None,
        };
        assert!(verify_elf_provenance_offline(&dst_jq, &policy).expect("pre-patch verify").verified);

        // Locate an executable PT_LOAD segment and flip 1 byte inside it.
        let mut bytes = fs::read(&dst_jq).expect("read stamped ELF");
        let e_phoff = usize::try_from(read_u64_le(&bytes, 32)).expect("e_phoff");
        let e_phnum = usize::from(read_u16_le(&bytes, 56));
        let mut patch_offset = None;
        for idx in 0..e_phnum {
            let base = e_phoff + idx * ELF64_PHDR_SIZE;
            if read_u32_le(&bytes, base) == PT_LOAD {
                let p_offset = usize::try_from(read_u64_le(&bytes, base + 8)).expect("p_offset");
                let p_filesz = usize::try_from(read_u64_le(&bytes, base + 32)).expect("p_filesz");
                if p_filesz > 128 {
                    patch_offset = Some(p_offset + 96);
                    break;
                }
            }
        }
        let offset = patch_offset.expect("ELF must have a PT_LOAD segment > 128 bytes");
        bytes[offset] ^= 0xff;
        fs::write(&dst_jq, &bytes).expect("write patched ELF");

        let report = verify_elf_provenance_offline(&dst_jq, &policy).expect("verify patched ELF");
        assert!(!report.verified, "patching 1 byte in PT_LOAD must fail closed");
        assert!(
            report.failure_reasons.iter().any(|r| r.contains("elf_load_segments_blake3 mismatch")),
            "expected elf_load_segments_blake3 mismatch, got: {:?}",
            report.failure_reasons
        );
    }

    #[test]
    fn transplanting_provenance_note_onto_another_elf_fails_closed() {
        let src_jq = find_real_nix_jq();
        let other_elf = std::env::current_exe().expect("current test executable");
        let tmp = tempfile::tempdir().expect("tempdir");
        let legit_elf = tmp.path().join("legit-jq");
        let trojan_elf = tmp.path().join("trojan-bin");
        copy_executable(&src_jq, &legit_elf);
        if fs::canonicalize(&other_elf).ok() == fs::canonicalize(&src_jq).ok() {
            // Ensure trojan_elf differs in PT_LOAD content even if jq wasn't found and fallback was
            // current_exe.
            copy_executable(&src_jq, &trojan_elf);
            let mut bytes = fs::read(&trojan_elf).expect("read trojan copy");
            let e_phoff = usize::try_from(read_u64_le(&bytes, 32)).expect("e_phoff");
            let p_offset = usize::try_from(read_u64_le(&bytes, e_phoff + 8)).expect("p_offset");
            bytes[p_offset + 96] ^= 0x42;
            fs::write(&trojan_elf, &bytes).expect("mutate trojan");
        } else {
            copy_executable(&other_elf, &trojan_elf);
        }

        let key_a = SigningKey::from_bytes(&[0x19u8; 32]);
        let claims = sample_claims_for_elf(&legit_elf);
        let signed = sign_provenance_claims(&claims, &[("builder-a", &key_a)]).expect("sign v2 claims");
        stamp_signed_provenance_on_elf(&legit_elf, &signed).expect("stamp legit ELF");

        // Extract the signed `.note.mantle.provenance` from legit_elf and transplant it onto trojan_elf.
        let stolen_note =
            read_elf_provenance_constant_memory(&legit_elf).expect("read stolen note").expect("note exists");
        stamp_elf_provenance_constant_memory(&trojan_elf, &stolen_note).expect("transplant note");

        let policy = BinaryVerifyPolicy {
            trusted_pubkeys_hex: vec![key_hex(&key_a)],
            min_quorum: 1,
            expected_sandbox_hash: None,
            expected_source_blake3: None,
        };
        let report = verify_elf_provenance_offline(&trojan_elf, &policy).expect("verify transplanted ELF");
        assert!(!report.verified, "transplanted provenance note must fail closed");
        assert!(
            report.failure_reasons.iter().any(|r| r.contains("elf_load_segments_blake3 mismatch")),
            "expected elf_load_segments_blake3 mismatch, got: {:?}",
            report.failure_reasons
        );
    }

    #[test]
    fn legacy_v1_unbound_provenance_note_fails_closed_by_default() {
        let src_jq = find_real_nix_jq();
        let tmp = tempfile::tempdir().expect("tempdir");
        let dst_jq = tmp.path().join("jq-v1-legacy");
        copy_executable(&src_jq, &dst_jq);

        let key_a = SigningKey::from_bytes(&[0x25u8; 32]);
        let v1_claims = MantleProvenanceClaims {
            schema: SLSA_PROVENANCE_SCHEMA_V1.to_string(),
            action_digest: "blake3:1111111111111111111111111111111111111111111111111111111111111111".to_string(),
            sandbox_profile_hash: "blake3:2222222222222222222222222222222222222222222222222222222222222222".to_string(),
            source_blake3: "blake3:3333333333333333333333333333333333333333333333333333333333333333".to_string(),
            output_name: "bin/jq".to_string(),
            builder_endpoint_id: "legacy-builder".to_string(),
            built_at_unix_s: 0,
            elf_load_segments_blake3: String::new(),
        };
        let claims_blake3 = compute_claims_blake3(&v1_claims).expect("v1 claims blake3");
        let sig_msg = domain_signing_message(&claims_blake3);
        let sig = key_a.sign(&sig_msg);
        let legacy_signed = SignedBinaryProvenance {
            claims: v1_claims,
            claims_blake3,
            quorum_signatures: vec![QuorumSignatureEntry {
                signer_id: "legacy-a".to_string(),
                pubkey_hex: key_hex(&key_a),
                signature_hex: HEXLOWER.encode(&sig.to_bytes()),
            }],
        };
        stamp_signed_provenance_on_elf(&dst_jq, &legacy_signed).expect("stamp legacy v1");

        let policy = BinaryVerifyPolicy {
            trusted_pubkeys_hex: vec![key_hex(&key_a)],
            min_quorum: 1,
            expected_sandbox_hash: None,
            expected_source_blake3: None,
        };
        let report_default = verify_elf_provenance_offline(&dst_jq, &policy).expect("verify default");
        assert!(!report_default.verified, "legacy v1 note must fail closed by default");
        assert!(report_default.failure_reasons.iter().any(|r| r.contains("legacy unbound provenance schema")));

        let report_opt_in =
            verify_elf_provenance_offline_with_options(&dst_jq, &policy, BinaryVerifyOptions { allow_legacy_v1: true })
                .expect("verify legacy opt-in");
        assert!(report_opt_in.verified, "explicit allow_legacy_v1 should accept valid v1 note: {report_opt_in:?}");
    }

    #[test]
    fn sybil_duplicate_signature_from_same_key_fails_closed() {
        let src_jq = find_real_nix_jq();
        let tmp = tempfile::tempdir().expect("tempdir");
        let dst_jq = tmp.path().join("jq-sybil");
        copy_executable(&src_jq, &dst_jq);

        let key_a = SigningKey::from_bytes(&[0x33u8; 32]);
        let key_b = SigningKey::from_bytes(&[0x44u8; 32]);
        let claims = sample_claims_for_elf(&dst_jq);

        // Same key signs twice under two different signer_ids to attempt a sybil quorum!
        let signed = sign_provenance_claims(&claims, &[("builder-a-1", &key_a), ("builder-a-2", &key_a)])
            .expect("sign sybil provenance");
        stamp_signed_provenance_on_elf(&dst_jq, &signed).expect("stamp ELF");

        let policy = BinaryVerifyPolicy {
            trusted_pubkeys_hex: vec![key_hex(&key_a), key_hex(&key_b)],
            min_quorum: 2,
            expected_sandbox_hash: None,
            expected_source_blake3: None,
        };

        let report = verify_elf_provenance_offline(&dst_jq, &policy).expect("verify sybil");
        assert!(!report.verified, "sybil duplicate key must fail closed");
        assert_eq!(report.valid_trusted_signers, vec!["builder-a-1"]);
        assert_eq!(report.rejected_signatures.len(), 1);
        assert!(report.rejected_signatures[0].contains("sybil rejected"));
        assert!(report.failure_reasons.iter().any(|r| r.contains("quorum not met")));
    }

    #[test]
    fn tampered_provenance_untrusted_key_and_wrong_sandbox_hash_fail_closed() {
        let src_jq = find_real_nix_jq();
        let tmp = tempfile::tempdir().expect("tempdir");

        let key_trusted = SigningKey::from_bytes(&[0x55u8; 32]);
        let key_rogue = SigningKey::from_bytes(&[0x66u8; 32]);

        // 1. Tampered claims after signing -> fails closed.
        let tampered_elf = tmp.path().join("jq-tampered");
        copy_executable(&src_jq, &tampered_elf);
        let claims = sample_claims_for_elf(&tampered_elf);
        let mut tampered = sign_provenance_claims(&claims, &[("trusted-1", &key_trusted)]).expect("sign");
        tampered.claims.output_name = "bin/evil".to_string();
        stamp_signed_provenance_on_elf(&tampered_elf, &tampered).expect("stamp tampered");

        let policy = BinaryVerifyPolicy {
            trusted_pubkeys_hex: vec![key_hex(&key_trusted)],
            min_quorum: 1,
            expected_sandbox_hash: None,
            expected_source_blake3: None,
        };
        let report_tampered = verify_elf_provenance_offline(&tampered_elf, &policy).expect("verify tampered");
        assert!(!report_tampered.verified);
        assert!(report_tampered.failure_reasons.iter().any(|r| r.contains("claims_blake3 mismatch")));
        assert!(report_tampered.valid_trusted_signers.is_empty());

        // 2. Untrusted key -> fails closed.
        let rogue_elf = tmp.path().join("jq-rogue");
        copy_executable(&src_jq, &rogue_elf);
        let rogue_signed = sign_provenance_claims(&claims, &[("rogue-builder", &key_rogue)]).expect("sign rogue");
        stamp_signed_provenance_on_elf(&rogue_elf, &rogue_signed).expect("stamp rogue");

        let report_rogue = verify_elf_provenance_offline(&rogue_elf, &policy).expect("verify rogue");
        assert!(!report_rogue.verified);
        assert!(report_rogue.valid_trusted_signers.is_empty());
        assert!(report_rogue.rejected_signatures.iter().any(|r| r.contains("untrusted public key")));

        // 3. Valid signature, wrong expected_sandbox_hash -> fails closed.
        let good_elf = tmp.path().join("jq-good");
        copy_executable(&src_jq, &good_elf);
        let good_signed = sign_provenance_claims(&claims, &[("trusted-1", &key_trusted)]).expect("sign good");
        stamp_signed_provenance_on_elf(&good_elf, &good_signed).expect("stamp good");

        let strict_policy = BinaryVerifyPolicy {
            trusted_pubkeys_hex: vec![key_hex(&key_trusted)],
            min_quorum: 1,
            expected_sandbox_hash: Some("blake3:deadbeef".to_string()),
            expected_source_blake3: None,
        };
        let report_wrong_sb = verify_elf_provenance_offline(&good_elf, &strict_policy).expect("verify wrong sb");
        assert!(!report_wrong_sb.verified);
        assert!(report_wrong_sb.failure_reasons.iter().any(|r| r.contains("sandbox_profile_hash mismatch")));

        let rendered_fail = render_binary_verify_report(&report_wrong_sb, false);
        assert!(rendered_fail.contains("[FAILED]"));
        assert!(rendered_fail.contains("sandbox_profile_hash mismatch"));

        // 4. Unstamped ELF -> fails closed cleanly.
        let unstamped_elf = tmp.path().join("jq-unstamped");
        copy_executable(&src_jq, &unstamped_elf);
        let report_unstamped = verify_elf_provenance_offline(&unstamped_elf, &policy).expect("verify unstamped");
        assert!(!report_unstamped.verified);
        assert!(report_unstamped.claims.is_none());
        assert!(report_unstamped.failure_reasons.iter().any(|r| r.contains("missing .note.mantle.provenance")));
    }

    #[test]
    fn relocating_phoff_or_injecting_pt_interp_fails_closed() {
        // Build a synthetic ELF64 LE whose sole PT_LOAD starts at p_offset = 128 (>= 64,
        // NOT covering bytes 0..64 of the ELF header).
        let shstrtab: &[u8] = b"\0.shstrtab\0";
        let ehdr_len = 64usize;
        let phoff = 64usize;
        let phentsize = 56usize;
        let phnum = 1usize;
        let load_off = 128usize; // >= 64
        let load_bytes: &[u8] = &[0x90, 0x90, 0x90, 0xc3, 0x00, 0x00, 0x00, 0x00];
        let shstrtab_off = load_off + load_bytes.len();
        let shoff = (shstrtab_off + shstrtab.len() + 7) & !7;
        let shentsize = 64usize;
        let shnum = 2usize;
        let mut buf = vec![0u8; shoff + shnum * shentsize];

        buf[0..4].copy_from_slice(&ELF_MAGIC);
        buf[4] = ELFCLASS64;
        buf[5] = ELFDATA2LSB;
        buf[6] = 1;
        buf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        buf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
        buf[20..24].copy_from_slice(&1u32.to_le_bytes());
        buf[24..32].copy_from_slice(&0x400000u64.to_le_bytes()); // e_entry
        buf[32..40].copy_from_slice(&(phoff as u64).to_le_bytes()); // e_phoff
        buf[40..48].copy_from_slice(&(shoff as u64).to_le_bytes());
        buf[52..54].copy_from_slice(&(ehdr_len as u16).to_le_bytes());
        buf[54..56].copy_from_slice(&(phentsize as u16).to_le_bytes());
        buf[56..58].copy_from_slice(&(phnum as u16).to_le_bytes());
        buf[58..60].copy_from_slice(&(shentsize as u16).to_le_bytes());
        buf[60..62].copy_from_slice(&(shnum as u16).to_le_bytes());
        buf[62..64].copy_from_slice(&1u16.to_le_bytes());

        // Original PT_LOAD phdr
        buf[phoff..phoff + 4].copy_from_slice(&PT_LOAD.to_le_bytes());
        buf[phoff + 4..phoff + 8].copy_from_slice(&5u32.to_le_bytes());
        buf[phoff + 8..phoff + 16].copy_from_slice(&(load_off as u64).to_le_bytes());
        buf[phoff + 16..phoff + 24].copy_from_slice(&0x400000u64.to_le_bytes());
        buf[phoff + 24..phoff + 32].copy_from_slice(&0x400000u64.to_le_bytes());
        buf[phoff + 32..phoff + 40].copy_from_slice(&(load_bytes.len() as u64).to_le_bytes());
        buf[phoff + 40..phoff + 48].copy_from_slice(&(load_bytes.len() as u64).to_le_bytes());
        buf[phoff + 48..phoff + 56].copy_from_slice(&0x1000u64.to_le_bytes());

        buf[load_off..load_off + load_bytes.len()].copy_from_slice(load_bytes);
        buf[shstrtab_off..shstrtab_off + shstrtab.len()].copy_from_slice(shstrtab);
        let sh1 = shoff + shentsize;
        buf[sh1..sh1 + 4].copy_from_slice(&1u32.to_le_bytes());
        buf[sh1 + 4..sh1 + 8].copy_from_slice(&3u32.to_le_bytes()); // SHT_STRTAB
        buf[sh1 + 24..sh1 + 32].copy_from_slice(&(shstrtab_off as u64).to_le_bytes());
        buf[sh1 + 32..sh1 + 40].copy_from_slice(&(shstrtab.len() as u64).to_le_bytes());
        buf[sh1 + 48..sh1 + 56].copy_from_slice(&1u64.to_le_bytes());

        let tmp = tempfile::tempdir().expect("tempdir");
        let elf_path = tmp.path().join("synth-offset128.elf");
        fs::write(&elf_path, &buf).expect("write synth elf");

        let key = SigningKey::from_bytes(&[0x77u8; 32]);
        let claims = sample_claims_for_elf(&elf_path);
        let signed = sign_provenance_claims(&claims, &[("builder-synth", &key)]).expect("sign synth");
        stamp_signed_provenance_on_elf(&elf_path, &signed).expect("stamp synth");

        let policy = BinaryVerifyPolicy {
            trusted_pubkeys_hex: vec![key_hex(&key)],
            min_quorum: 1,
            expected_sandbox_hash: None,
            expected_source_blake3: None,
        };
        assert!(verify_elf_provenance_offline(&elf_path, &policy).expect("verify pre-attack").verified);

        // Attack: relocate e_phoff to a crafted 2-entry phdr table at EOF that keeps the exact
        // same PT_LOAD entry AND injects a PT_INTERP (p_type = 3) entry pointing to "/tmp/evil.so"!
        let mut attacked = fs::read(&elf_path).expect("read stamped synth elf");
        let evil_interp = b"/tmp/evil-loader.so\0";
        let interp_off = attacked.len();
        attacked.extend_from_slice(evil_interp);
        while !attacked.len().is_multiple_of(8) {
            attacked.push(0);
        }
        let new_phoff = attacked.len();
        let orig_pt_load = attacked[phoff..phoff + phentsize].to_vec();
        attacked.extend_from_slice(&orig_pt_load);
        let mut pt_interp = [0u8; 56];
        pt_interp[0..4].copy_from_slice(&3u32.to_le_bytes()); // PT_INTERP
        pt_interp[4..8].copy_from_slice(&4u32.to_le_bytes()); // PF_R
        pt_interp[8..16].copy_from_slice(&(interp_off as u64).to_le_bytes());
        pt_interp[32..40].copy_from_slice(&(evil_interp.len() as u64).to_le_bytes());
        pt_interp[40..48].copy_from_slice(&(evil_interp.len() as u64).to_le_bytes());
        pt_interp[48..56].copy_from_slice(&1u64.to_le_bytes());
        attacked.extend_from_slice(&pt_interp);

        // Patch e_phoff and e_phnum = 2 in ELF header without touching PT_LOAD bytes.
        attacked[32..40].copy_from_slice(&(new_phoff as u64).to_le_bytes());
        attacked[56..58].copy_from_slice(&2u16.to_le_bytes());
        fs::write(&elf_path, &attacked).expect("write attacked elf");

        let report = verify_elf_provenance_offline(&elf_path, &policy).expect("verify attacked elf");
        assert!(!report.verified, "relocating e_phoff / injecting PT_INTERP must fail closed");
        assert!(
            report.failure_reasons.iter().any(|r| r.contains("elf_load_segments_blake3 mismatch")),
            "expected elf_load_segments_blake3 mismatch, got: {:?}",
            report.failure_reasons
        );
    }
}
