//! Imperative shells for Wave 1 of Mantle's local dev-loop build singularity,
//! governed by the single-source Verus `--no-cheating` formally verified state
//! machines in `crunch_rust_cache_core::build_singularity`:
//! 1. Rust ABI Early-Cutoff Engine (`compute_rust_abi_cutoff_digest`, `AbiCutoffCache`,
//!    `run_abi_cutoff_check`).
//! 2. In-Memory Linux `inotify` Watch DAG (`WatchDagEngine`, `run_watch_query_cold`).
//! 3. Zero-Copy `FICLONE` / Hardlink / Deferred Materialization Engine
//!    (`materialize_tree_zero_copy`).

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::ffi::CString;
use std::fs;
use std::io::Read as _;
use std::io::Write as _;
use std::mem;
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Instant;

use crunch_rust_cache_core::build_singularity::AbiCutoffAction;
use crunch_rust_cache_core::build_singularity::AbiCutoffDigest;
use crunch_rust_cache_core::build_singularity::MAX_WATCH_NODES;
use crunch_rust_cache_core::build_singularity::MaterializeStrategy;
use crunch_rust_cache_core::build_singularity::WatchAction;
use crunch_rust_cache_core::build_singularity::WatchDagState;
use crunch_rust_cache_core::build_singularity::decide_abi_early_cutoff;
use crunch_rust_cache_core::build_singularity::decide_materialize_strategy;
use crunch_rust_cache_core::build_singularity::decide_watch_dag_action;
use crunch_rust_cache_core::determinism_proof::AbiItemFlags;
use crunch_rust_cache_core::determinism_proof::BodyRetentionDecision;
use crunch_rust_cache_core::determinism_proof::decide_abi_body_retention_strict;
use crunch_rust_cache_core::determinism_proof::should_mark_watch_overflow;
use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;

const ABI_CUTOFF_DISK_SCHEMA: &str = "mantle.abi-cutoff.v1";
const DEFERRED_MANIFEST_SCHEMA: &str = "mantle.deferred-materialize.v1";
const DEFERRED_MANIFEST_FILENAME: &str = ".mantle-deferred.json";
const INOTIFY_READ_BUF_BYTES: usize = 16 * 1024;
const MAX_WALK_DEPTH: usize = 64;

#[cfg(target_os = "linux")]
const FICLONE_IOCTL: libc::Ioctl = 0x4004_9409 as libc::Ioctl;

#[cfg(target_os = "linux")]
const INOTIFY_WATCH_MASK: u32 = libc::IN_MODIFY
    | libc::IN_CLOSE_WRITE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF
    | libc::IN_ATTRIB;

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);
static REFLINK_SUPPORT_BY_DEV: OnceLock<Mutex<HashMap<u64, bool>>> = OnceLock::new();

fn split_hash_u128(hash: &blake3::Hash) -> (u128, u128) {
    let bytes = hash.as_bytes();
    let mut hi = [0_u8; 16];
    let mut lo = [0_u8; 16];
    hi.copy_from_slice(&bytes[..16]);
    lo.copy_from_slice(&bytes[16..]);
    (u128::from_be_bytes(hi), u128::from_be_bytes(lo))
}

fn xdg_cache_root() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("mantle");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".cache").join("mantle");
    }
    PathBuf::from("/tmp/mantle-cache")
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), RunError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| RunError::Internal(format!("creating directory {}: {err}", parent.display())))?;
    }
    let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = match path.file_name().and_then(|n| n.to_str()) {
        Some(name) => format!(".{name}.tmp.{}.{seq}", std::process::id()),
        None => format!(".mantle.tmp.{}.{seq}", std::process::id()),
    };
    let tmp = path.with_file_name(tmp_name);
    {
        let mut f = fs::File::create(&tmp)
            .map_err(|err| RunError::Internal(format!("creating temp file {}: {err}", tmp.display())))?;
        f.write_all(bytes)
            .map_err(|err| RunError::Internal(format!("writing temp file {}: {err}", tmp.display())))?;
    }
    fs::rename(&tmp, path).map_err(|err| {
        let _ = fs::remove_file(&tmp);
        RunError::Internal(format!("renaming {} -> {}: {err}", tmp.display(), path.display()))
    })
}

fn is_skipped_dir_name(name: &str) -> bool {
    matches!(name, ".git" | "target" | "node_modules")
}

// ---------------------------------------------------------------------------
// 1. ABI Early-Cutoff Engine (`syn::parse_file` + `quote::ToTokens` AST Canonicalizer)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default)]
struct FnAttrFlags {
    is_inline: bool,
    is_explicit_inline_never: bool,
    is_macro: bool,
}

fn meta_last_ident_is(path: &syn::Path, name: &str) -> bool {
    path.segments.last().is_some_and(|seg| seg.ident == name)
}

fn tokens_contain_ident(tokens: &impl quote::ToTokens, needle: &str) -> bool {
    let text = tokens.to_token_stream().to_string();
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').any(|tok| tok == needle)
}

fn classify_meta(meta: &syn::Meta, flags: &mut FnAttrFlags, conditional: bool) {
    let path = meta.path();
    if meta_last_ident_is(path, "inline") {
        match meta {
            syn::Meta::Path(_) | syn::Meta::NameValue(_) => {
                flags.is_inline = true;
            }
            syn::Meta::List(list) => {
                let is_never = syn::parse2::<syn::Ident>(list.tokens.clone()).is_ok_and(|id| id == "never");
                if is_never {
                    if !conditional {
                        flags.is_explicit_inline_never = true;
                    }
                } else {
                    flags.is_inline = true;
                }
            }
        }
    } else if meta_last_ident_is(path, "macro_export") {
        flags.is_macro = true;
    } else if meta_last_ident_is(path, "cfg_attr")
        && let syn::Meta::List(list) = meta
    {
        if let Ok(args) =
            list.parse_args_with(syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated)
        {
            for sub_meta in args.iter().skip(1) {
                classify_meta(sub_meta, flags, true);
            }
        } else {
            if tokens_contain_ident(&list.tokens, "inline") {
                flags.is_inline = true;
            }
            if tokens_contain_ident(&list.tokens, "macro_export") {
                flags.is_macro = true;
            }
        }
    }
}

fn classify_fn_attrs(attrs: &[syn::Attribute]) -> FnAttrFlags {
    let mut flags = FnAttrFlags::default();
    for attr in attrs {
        classify_meta(&attr.meta, &mut flags, false);
    }
    flags
}

fn empty_block() -> syn::Block {
    syn::Block {
        brace_token: Default::default(),
        stmts: Vec::new(),
    }
}

fn strip_doc_attrs(attrs: &mut Vec<syn::Attribute>) {
    attrs.retain(|attr| !attr.path().is_ident("doc"));
}

fn strip_doc_attrs_in_sig(sig: &mut syn::Signature) {
    for input in &mut sig.inputs {
        match input {
            syn::FnArg::Receiver(receiver) => strip_doc_attrs(&mut receiver.attrs),
            syn::FnArg::Typed(pat_type) => strip_doc_attrs(&mut pat_type.attrs),
        }
    }
}

fn strip_doc_attrs_in_fields(fields: &mut syn::Fields) {
    match fields {
        syn::Fields::Named(named) => {
            for field in &mut named.named {
                strip_doc_attrs(&mut field.attrs);
            }
        }
        syn::Fields::Unnamed(unnamed) => {
            for field in &mut unnamed.unnamed {
                strip_doc_attrs(&mut field.attrs);
            }
        }
        syn::Fields::Unit => {}
    }
}

fn strip_doc_attrs_in_block(block: &mut syn::Block) {
    for stmt in &mut block.stmts {
        match stmt {
            syn::Stmt::Local(local) => strip_doc_attrs(&mut local.attrs),
            syn::Stmt::Item(item) => normalize_item(item, false),
            syn::Stmt::Expr(_, _) | syn::Stmt::Macro(_) => {}
        }
    }
}

fn return_type_contains_impl_trait(ret: &syn::ReturnType) -> bool {
    match ret {
        syn::ReturnType::Default => false,
        syn::ReturnType::Type(_, ty) => type_contains_impl_trait(ty),
    }
}

fn type_param_bound_contains_impl_trait(bound: &syn::TypeParamBound) -> bool {
    match bound {
        syn::TypeParamBound::Trait(tb) => path_contains_impl_trait(&tb.path),
        _ => false,
    }
}

fn path_contains_impl_trait(path: &syn::Path) -> bool {
    path.segments.iter().any(|seg| match &seg.arguments {
        syn::PathArguments::None => false,
        syn::PathArguments::AngleBracketed(ab) => ab.args.iter().any(|arg| match arg {
            syn::GenericArgument::Type(ty) => type_contains_impl_trait(ty),
            syn::GenericArgument::AssocType(assoc) => type_contains_impl_trait(&assoc.ty),
            syn::GenericArgument::Constraint(constraint) => {
                constraint.bounds.iter().any(type_param_bound_contains_impl_trait)
            }
            _ => false,
        }),
        syn::PathArguments::Parenthesized(p) => {
            p.inputs.iter().any(type_contains_impl_trait) || return_type_contains_impl_trait(&p.output)
        }
    })
}

fn type_contains_impl_trait(ty: &syn::Type) -> bool {
    match ty {
        syn::Type::ImplTrait(_) => true,
        syn::Type::Array(t) => type_contains_impl_trait(&t.elem),
        syn::Type::BareFn(t) => {
            t.inputs.iter().any(|arg| type_contains_impl_trait(&arg.ty)) || return_type_contains_impl_trait(&t.output)
        }
        syn::Type::Group(t) => type_contains_impl_trait(&t.elem),
        syn::Type::Paren(t) => type_contains_impl_trait(&t.elem),
        syn::Type::Ptr(t) => type_contains_impl_trait(&t.elem),
        syn::Type::Reference(t) => type_contains_impl_trait(&t.elem),
        syn::Type::Slice(t) => type_contains_impl_trait(&t.elem),
        syn::Type::Tuple(t) => t.elems.iter().any(type_contains_impl_trait),
        syn::Type::Path(t) => {
            t.qself.as_ref().is_some_and(|qs| type_contains_impl_trait(&qs.ty)) || path_contains_impl_trait(&t.path)
        }
        syn::Type::TraitObject(t) => t.bounds.iter().any(type_param_bound_contains_impl_trait),
        _ => false,
    }
}

fn sig_is_generic(sig: &syn::Signature) -> bool {
    if !sig.generics.params.is_empty() || sig.generics.where_clause.is_some() {
        return true;
    }
    let inputs_generic = sig.inputs.iter().any(|arg| match arg {
        syn::FnArg::Receiver(receiver) => type_contains_impl_trait(&receiver.ty),
        syn::FnArg::Typed(pat_type) => type_contains_impl_trait(&pat_type.ty),
    });
    inputs_generic || return_type_contains_impl_trait(&sig.output)
}

#[derive(Debug, Clone, Copy)]
struct FnScope {
    is_pub: bool,
    enclosing_is_generic: bool,
    is_trait_default: bool,
    allow_strip_bodies: bool,
}

fn normalize_fn_body(
    attrs: &mut Vec<syn::Attribute>,
    sig: &mut syn::Signature,
    block: &mut syn::Block,
    scope: FnScope,
) {
    let attr_flags = classify_fn_attrs(attrs);
    strip_doc_attrs(attrs);
    strip_doc_attrs_in_sig(sig);
    if !scope.allow_strip_bodies {
        strip_doc_attrs_in_block(block);
        return;
    }
    let flags = AbiItemFlags {
        is_pub: scope.is_pub,
        is_generic: scope.enclosing_is_generic || sig_is_generic(sig),
        is_inline: attr_flags.is_inline,
        is_const_fn: sig.constness.is_some(),
        is_macro: attr_flags.is_macro,
        is_trait_default: scope.is_trait_default,
    };
    match decide_abi_body_retention_strict(flags, attr_flags.is_explicit_inline_never) {
        BodyRetentionDecision::StripBodyFromInterface => *block = empty_block(),
        BodyRetentionDecision::PreserveBodyInInterface => strip_doc_attrs_in_block(block),
    }
}

fn normalize_item(item: &mut syn::Item, allow_strip_bodies: bool) {
    match item {
        syn::Item::Fn(item_fn) => {
            normalize_fn_body(&mut item_fn.attrs, &mut item_fn.sig, &mut item_fn.block, FnScope {
                is_pub: !matches!(item_fn.vis, syn::Visibility::Inherited),
                enclosing_is_generic: false,
                is_trait_default: false,
                allow_strip_bodies,
            });
        }
        syn::Item::Impl(item_impl) => {
            strip_doc_attrs(&mut item_impl.attrs);
            let impl_is_generic = !item_impl.generics.params.is_empty() || item_impl.generics.where_clause.is_some();
            let is_trait_impl = item_impl.trait_.is_some();
            for impl_item in &mut item_impl.items {
                match impl_item {
                    syn::ImplItem::Fn(impl_fn) => {
                        normalize_fn_body(&mut impl_fn.attrs, &mut impl_fn.sig, &mut impl_fn.block, FnScope {
                            is_pub: is_trait_impl || !matches!(impl_fn.vis, syn::Visibility::Inherited),
                            enclosing_is_generic: impl_is_generic,
                            is_trait_default: false,
                            allow_strip_bodies,
                        });
                    }
                    syn::ImplItem::Const(c) => strip_doc_attrs(&mut c.attrs),
                    syn::ImplItem::Type(t) => strip_doc_attrs(&mut t.attrs),
                    syn::ImplItem::Macro(m) => strip_doc_attrs(&mut m.attrs),
                    _ => {}
                }
            }
        }
        syn::Item::Trait(item_trait) => {
            strip_doc_attrs(&mut item_trait.attrs);
            let trait_is_generic = !item_trait.generics.params.is_empty() || item_trait.generics.where_clause.is_some();
            for trait_item in &mut item_trait.items {
                match trait_item {
                    syn::TraitItem::Fn(trait_fn) => {
                        if let Some(ref mut block) = trait_fn.default {
                            normalize_fn_body(&mut trait_fn.attrs, &mut trait_fn.sig, block, FnScope {
                                is_pub: true,
                                enclosing_is_generic: trait_is_generic,
                                is_trait_default: true,
                                allow_strip_bodies,
                            });
                        } else {
                            strip_doc_attrs(&mut trait_fn.attrs);
                            strip_doc_attrs_in_sig(&mut trait_fn.sig);
                        }
                    }
                    syn::TraitItem::Const(c) => strip_doc_attrs(&mut c.attrs),
                    syn::TraitItem::Type(t) => strip_doc_attrs(&mut t.attrs),
                    syn::TraitItem::Macro(m) => strip_doc_attrs(&mut m.attrs),
                    _ => {}
                }
            }
        }
        syn::Item::Mod(item_mod) => {
            strip_doc_attrs(&mut item_mod.attrs);
            if let Some((_, ref mut items)) = item_mod.content {
                for sub_item in items {
                    normalize_item(sub_item, allow_strip_bodies);
                }
            }
        }
        syn::Item::Struct(item_struct) => {
            strip_doc_attrs(&mut item_struct.attrs);
            strip_doc_attrs_in_fields(&mut item_struct.fields);
        }
        syn::Item::Enum(item_enum) => {
            strip_doc_attrs(&mut item_enum.attrs);
            for variant in &mut item_enum.variants {
                strip_doc_attrs(&mut variant.attrs);
                strip_doc_attrs_in_fields(&mut variant.fields);
            }
        }
        syn::Item::Union(item_union) => {
            strip_doc_attrs(&mut item_union.attrs);
            for field in &mut item_union.fields.named {
                strip_doc_attrs(&mut field.attrs);
            }
        }
        syn::Item::Type(item_type) => strip_doc_attrs(&mut item_type.attrs),
        syn::Item::Const(item_const) => strip_doc_attrs(&mut item_const.attrs),
        syn::Item::Static(item_static) => strip_doc_attrs(&mut item_static.attrs),
        syn::Item::Use(item_use) => strip_doc_attrs(&mut item_use.attrs),
        syn::Item::ExternCrate(item_extern) => strip_doc_attrs(&mut item_extern.attrs),
        syn::Item::ForeignMod(foreign_mod) => {
            strip_doc_attrs(&mut foreign_mod.attrs);
            for foreign_item in &mut foreign_mod.items {
                match foreign_item {
                    syn::ForeignItem::Fn(f) => {
                        strip_doc_attrs(&mut f.attrs);
                        strip_doc_attrs_in_sig(&mut f.sig);
                    }
                    syn::ForeignItem::Static(s) => strip_doc_attrs(&mut s.attrs),
                    syn::ForeignItem::Type(t) => strip_doc_attrs(&mut t.attrs),
                    syn::ForeignItem::Macro(m) => strip_doc_attrs(&mut m.attrs),
                    _ => {}
                }
            }
        }
        syn::Item::TraitAlias(item_alias) => strip_doc_attrs(&mut item_alias.attrs),
        syn::Item::Macro(item_macro) => strip_doc_attrs(&mut item_macro.attrs),
        _ => {}
    }
}

/// Extracts canonical ABI-relevant interface bytes from Rust source code using `syn::parse_file`
/// and `quote::ToTokens`, governed by Verus-verified `decide_abi_body_retention_strict`:
/// - Fails closed on non-UTF-8 or unparseable syntax by returning `source_bytes.to_vec()`
///   unchanged.
/// - Strips comments and `#[doc = ...]` attributes recursively so documentation edits never trigger
///   downstream invalidation.
/// - Consults `decide_abi_body_retention_strict(flags, is_explicit_inline_never)` on every function
///   body (`Item::Fn`, `ImplItem::Fn`, `TraitItem::Fn`), replacing stripped bodies with `{}` while
///   preserving cross-crate inlinable, generic, const, trait-default, macro, and
///   non-`inline(never)` public items verbatim.
fn canonicalize_rust_interface(source_bytes: &[u8]) -> Vec<u8> {
    let Ok(src) = std::str::from_utf8(source_bytes) else {
        return source_bytes.to_vec();
    };
    let Ok(mut file) = syn::parse_file(src) else {
        return source_bytes.to_vec();
    };
    strip_doc_attrs(&mut file.attrs);
    for item in &mut file.items {
        normalize_item(item, true);
    }
    quote::ToTokens::into_token_stream(&file).to_string().into_bytes()
}

/// Computes the Verus-verified [`AbiCutoffDigest`] alongside `(interface_blake3_hex,
/// artifact_blake3_hex)` for Rust source bytes and compiler/flag salt.
pub(crate) fn compute_rust_abi_cutoff_digest(
    source_bytes: &[u8],
    flags_salt: &str,
) -> (AbiCutoffDigest, String, String) {
    let mut art_hasher = blake3::Hasher::new();
    art_hasher.update(source_bytes);
    art_hasher.update(b"\0");
    art_hasher.update(flags_salt.as_bytes());
    let artifact_hash = art_hasher.finalize();

    let canonical_interface = canonicalize_rust_interface(source_bytes);
    let mut iface_hasher = blake3::Hasher::new();
    iface_hasher.update(&canonical_interface);
    iface_hasher.update(b"\0");
    iface_hasher.update(flags_salt.as_bytes());
    let interface_hash = iface_hasher.finalize();

    let (interface_hi, interface_lo) = split_hash_u128(&interface_hash);
    let (artifact_hi, artifact_lo) = split_hash_u128(&artifact_hash);

    let digest = AbiCutoffDigest {
        interface_hi,
        interface_lo,
        artifact_hi,
        artifact_lo,
    };
    (digest, interface_hash.to_hex().to_string(), artifact_hash.to_hex().to_string())
}

#[derive(Debug, Serialize, Deserialize)]
struct DiskAbiCutoffEntry {
    schema: String,
    target_key: String,
    interface_hi: u128,
    interface_lo: u128,
    artifact_hi: u128,
    artifact_lo: u128,
    interface_blake3: String,
    artifact_blake3: String,
}

/// In-memory ABI early-cutoff digest cache (stored inside `fast-daemon`) paired with
/// `~/.cache/mantle/abi-cutoff/<key>.json` disk persistence for cold CLI invocations.
pub(crate) struct AbiCutoffCache {
    pub(crate) entries: Mutex<HashMap<String, AbiCutoffDigest>>,
}

impl AbiCutoffCache {
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn disk_path(target_key: &str) -> PathBuf {
        let safe = !target_key.is_empty()
            && target_key.len() <= 96
            && target_key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        let filename = if safe {
            format!("{target_key}.json")
        } else {
            format!("{}.json", blake3::hash(target_key.as_bytes()).to_hex())
        };
        xdg_cache_root().join("abi-cutoff").join(filename)
    }

    fn load_disk(target_key: &str) -> Option<AbiCutoffDigest> {
        let path = Self::disk_path(target_key);
        let raw = fs::read(&path).ok()?;
        let entry: DiskAbiCutoffEntry = serde_json::from_slice(&raw).ok()?;
        if entry.schema != ABI_CUTOFF_DISK_SCHEMA {
            return None;
        }
        Some(AbiCutoffDigest {
            interface_hi: entry.interface_hi,
            interface_lo: entry.interface_lo,
            artifact_hi: entry.artifact_hi,
            artifact_lo: entry.artifact_lo,
        })
    }

    fn save_disk(
        target_key: &str,
        digest: AbiCutoffDigest,
        interface_blake3: &str,
        artifact_blake3: &str,
    ) -> Result<(), RunError> {
        let path = Self::disk_path(target_key);
        let entry = DiskAbiCutoffEntry {
            schema: ABI_CUTOFF_DISK_SCHEMA.to_string(),
            target_key: target_key.to_string(),
            interface_hi: digest.interface_hi,
            interface_lo: digest.interface_lo,
            artifact_hi: digest.artifact_hi,
            artifact_lo: digest.artifact_lo,
            interface_blake3: interface_blake3.to_string(),
            artifact_blake3: artifact_blake3.to_string(),
        };
        let bytes = serde_json::to_vec(&entry)
            .map_err(|err| RunError::Internal(format!("serializing abi-cutoff cache entry: {err}")))?;
        atomic_write_bytes(&path, &bytes)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AbiCutoffSummary {
    pub(crate) status: String,
    pub(crate) target_key: String,
    pub(crate) action: String,
    pub(crate) interface_changed: bool,
    pub(crate) artifact_changed: bool,
    pub(crate) interface_blake3: String,
    pub(crate) artifact_blake3: String,
    pub(crate) elapsed_ms: f64,
}

/// Checks whether a Rust source file's public ABI changed since the previous build of `target_key`,
/// consulting `crunch_rust_cache_core::build_singularity::decide_abi_early_cutoff`.
pub(crate) fn run_abi_cutoff_check(
    target_key: &str,
    source_path: &Path,
    flags_salt: &str,
    mem_cache: Option<&Mutex<HashMap<String, AbiCutoffDigest>>>,
) -> Result<AbiCutoffSummary, RunError> {
    let started = Instant::now();
    let source_bytes = fs::read(source_path)
        .map_err(|err| RunError::Internal(format!("reading Rust source {}: {err}", source_path.display())))?;

    let (current, interface_blake3, artifact_blake3) = compute_rust_abi_cutoff_digest(&source_bytes, flags_salt);

    let prior_from_mem = mem_cache.and_then(|mc| mc.lock().ok()).and_then(|guard| guard.get(target_key).copied());
    let prior_opt = prior_from_mem.or_else(|| AbiCutoffCache::load_disk(target_key));

    let has_prior = prior_opt.is_some();
    let prior = prior_opt.unwrap_or(AbiCutoffDigest {
        interface_hi: 0,
        interface_lo: 0,
        artifact_hi: 0,
        artifact_lo: 0,
    });

    let decision = decide_abi_early_cutoff(has_prior, prior, current, true, false);
    let interface_changed =
        !has_prior || prior.interface_hi != current.interface_hi || prior.interface_lo != current.interface_lo;
    let artifact_changed =
        !has_prior || prior.artifact_hi != current.artifact_hi || prior.artifact_lo != current.artifact_lo;

    if let Some(mc) = mem_cache
        && let Ok(mut guard) = mc.lock()
    {
        guard.insert(target_key.to_string(), current);
    }
    if !has_prior || artifact_changed || mem_cache.is_none() {
        let _ = AbiCutoffCache::save_disk(target_key, current, &interface_blake3, &artifact_blake3);
    }

    let action = match decision {
        AbiCutoffAction::SkipDownstreamRebuilds => "skip_downstream",
        AbiCutoffAction::PropagateInvalidation => "propagate",
    };

    Ok(AbiCutoffSummary {
        status: "ok".to_string(),
        target_key: target_key.to_string(),
        action: action.to_string(),
        interface_changed,
        artifact_changed,
        interface_blake3,
        artifact_blake3,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

// ---------------------------------------------------------------------------
// 2. In-Memory Linux `inotify` Watch DAG
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct WatchQuerySummary {
    pub(crate) status: String,
    pub(crate) root: String,
    pub(crate) action: String,
    pub(crate) zero_stat: bool,
    pub(crate) epoch: u64,
    pub(crate) watched_files: usize,
    pub(crate) watched_dirs: usize,
    pub(crate) dirty_files: Vec<String>,
    pub(crate) overflowed: bool,
    pub(crate) elapsed_ms: f64,
}

#[cfg(target_os = "linux")]
#[repr(C, align(8))]
struct InotifyReadBuf([u8; INOTIFY_READ_BUF_BYTES]);

#[cfg(target_os = "linux")]
struct RootWatcher {
    root: PathBuf,
    fd: libc::c_int,
    wd_to_rel: HashMap<libc::c_int, PathBuf>,
    dirty: BTreeSet<String>,
    epoch: u64,
    watched_files: usize,
    watched_dirs: usize,
    overflowed: bool,
    initialized: bool,
}

#[cfg(target_os = "linux")]
impl Drop for RootWatcher {
    fn drop(&mut self) {
        if self.fd >= 0 {
            // SAFETY: `self.fd` is an owned descriptor returned by `libc::inotify_init1`.
            unsafe {
                libc::close(self.fd);
            }
            self.fd = -1;
        }
    }
}

#[cfg(target_os = "linux")]
impl RootWatcher {
    fn new(root: PathBuf) -> Result<Self, RunError> {
        let fd = Self::open_inotify_fd()?;
        Ok(Self {
            root,
            fd,
            wd_to_rel: HashMap::new(),
            dirty: BTreeSet::new(),
            epoch: 0,
            watched_files: 0,
            watched_dirs: 0,
            overflowed: false,
            initialized: false,
        })
    }

    fn open_inotify_fd() -> Result<libc::c_int, RunError> {
        // SAFETY: `inotify_init1` with valid flags has no memory safety preconditions.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            return Err(RunError::Internal(format!("inotify_init1 failed: {err}")));
        }
        Ok(fd)
    }

    fn state(&self) -> WatchDagState {
        WatchDagState {
            epoch: self.epoch,
            watched_files: self.watched_files,
            dirty_files: self.dirty.len(),
            overflowed: self.overflowed,
            initialized: self.initialized,
        }
    }

    fn add_dir_watch(&mut self, abs_dir: &Path, rel_dir: PathBuf) -> Result<(), RunError> {
        let Ok(c_path) = CString::new(abs_dir.as_os_str().as_bytes()) else {
            if should_mark_watch_overflow(0, MAX_WALK_DEPTH, false, true, false) {
                self.overflowed = true;
            }
            return Ok(());
        };
        // SAFETY: `self.fd` is a valid inotify fd and `c_path` is a NUL-terminated C string.
        let wd = unsafe { libc::inotify_add_watch(self.fd, c_path.as_ptr(), INOTIFY_WATCH_MASK) };
        if wd < 0 {
            let err = std::io::Error::last_os_error();
            let raw = err.raw_os_error();
            if matches!(raw, Some(libc::ENOSPC | libc::EMFILE | libc::ENOMEM)) {
                if should_mark_watch_overflow(0, MAX_WALK_DEPTH, false, true, false) {
                    self.overflowed = true;
                }
                return Ok(());
            }
            if matches!(raw, Some(libc::ENOENT | libc::ENOTDIR | libc::EACCES)) && !rel_dir.as_os_str().is_empty() {
                if should_mark_watch_overflow(0, MAX_WALK_DEPTH, false, true, false) {
                    self.overflowed = true;
                }
                return Ok(());
            }
            return Err(RunError::Internal(format!("inotify_add_watch({}) failed: {err}", abs_dir.display())));
        }
        if self.wd_to_rel.insert(wd, rel_dir).is_none() {
            self.watched_dirs = self.watched_dirs.saturating_add(1);
        }
        Ok(())
    }

    fn walk_and_watch(
        &mut self,
        abs_dir: &Path,
        rel_dir: &Path,
        depth: usize,
        mark_dirty: bool,
    ) -> Result<(), RunError> {
        if should_mark_watch_overflow(depth, MAX_WALK_DEPTH, false, false, self.overflowed) {
            self.overflowed = true;
            return Ok(());
        }
        if let Err(err) = self.add_dir_watch(abs_dir, rel_dir.to_path_buf()) {
            if !rel_dir.as_os_str().is_empty() {
                if should_mark_watch_overflow(depth, MAX_WALK_DEPTH, false, true, false) {
                    self.overflowed = true;
                }
                return Ok(());
            }
            return Err(err);
        }
        if self.overflowed {
            return Ok(());
        }
        let mut entries: Vec<fs::DirEntry> = match fs::read_dir(abs_dir) {
            Ok(rd) => {
                let mut collected = Vec::new();
                for item in rd {
                    match item {
                        Ok(entry) => collected.push(entry),
                        Err(_) => {
                            if should_mark_watch_overflow(depth, MAX_WALK_DEPTH, false, true, false) {
                                self.overflowed = true;
                            }
                            return Ok(());
                        }
                    }
                }
                collected
            }
            Err(_) if !rel_dir.as_os_str().is_empty() => {
                if should_mark_watch_overflow(depth, MAX_WALK_DEPTH, false, true, false) {
                    self.overflowed = true;
                }
                return Ok(());
            }
            Err(err) => {
                return Err(RunError::Internal(format!("reading directory {}: {err}", abs_dir.display())));
            }
        };
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let file_name = entry.file_name();
            if let Some(name_str) = file_name.to_str()
                && is_skipped_dir_name(name_str)
            {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                if should_mark_watch_overflow(depth, MAX_WALK_DEPTH, false, true, false) {
                    self.overflowed = true;
                }
                return Ok(());
            };
            let child_rel = if rel_dir.as_os_str().is_empty() {
                PathBuf::from(&file_name)
            } else {
                rel_dir.join(&file_name)
            };
            if ft.is_dir() {
                let child_abs = entry.path();
                self.walk_and_watch(&child_abs, &child_rel, depth + 1, mark_dirty)?;
                if self.overflowed {
                    return Ok(());
                }
            } else if ft.is_file() || ft.is_symlink() {
                self.watched_files = self.watched_files.saturating_add(1);
                if mark_dirty {
                    self.dirty.insert(child_rel.to_string_lossy().into_owned());
                }
                if self.watched_files > MAX_WATCH_NODES {
                    // Stop walking once above `MAX_WATCH_NODES` so `decide_watch_dag_action`
                    // routes cleanly to `FullRescanFallback`.
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    fn rebuild_watches(&mut self) -> Result<(), RunError> {
        let new_fd = Self::open_inotify_fd()?;
        if self.fd >= 0 {
            // SAFETY: closing previous owned inotify descriptor before replacing it.
            unsafe {
                libc::close(self.fd);
            }
        }
        self.fd = new_fd;
        self.wd_to_rel.clear();
        self.dirty.clear();
        self.watched_files = 0;
        self.watched_dirs = 0;
        self.overflowed = false;

        let root_clone = self.root.clone();
        self.walk_and_watch(&root_clone, Path::new(""), 0, false)?;
        self.initialized = true;
        self.epoch = self.epoch.saturating_add(1);
        Ok(())
    }

    fn drain_events(&mut self) {
        let mut buf = InotifyReadBuf([0_u8; INOTIFY_READ_BUF_BYTES]);
        let header_size = mem::size_of::<libc::inotify_event>();
        let mut newly_created_dirs: Vec<(PathBuf, PathBuf)> = Vec::new();

        loop {
            // SAFETY: `self.fd` is a valid non-blocking inotify fd and `buf.0` is writable for its length.
            let n = unsafe { libc::read(self.fd, buf.0.as_mut_ptr().cast::<libc::c_void>(), buf.0.len()) };
            if n < 0 {
                let raw = std::io::Error::last_os_error().raw_os_error();
                if raw == Some(libc::EAGAIN) {
                    break;
                }
                if raw == Some(libc::EINTR) {
                    continue;
                }
                if should_mark_watch_overflow(0, MAX_WALK_DEPTH, false, true, true) {
                    self.overflowed = true;
                }
                break;
            }
            if n == 0 {
                break;
            }
            let total = n as usize;
            let mut offset = 0usize;
            while offset.saturating_add(header_size) <= total {
                // SAFETY: `offset + header_size <= total <= buf.0.len()`.
                let ev = unsafe { std::ptr::read_unaligned(buf.0.as_ptr().add(offset).cast::<libc::inotify_event>()) };
                let name_len = ev.len as usize;
                let next_offset = offset.saturating_add(header_size).saturating_add(name_len);
                if next_offset > total {
                    break;
                }

                let queue_overflow = (ev.mask & (libc::IN_Q_OVERFLOW | libc::IN_UNMOUNT)) != 0;
                let self_removed_or_moved = (ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF)) != 0;
                if should_mark_watch_overflow(0, MAX_WALK_DEPTH, self_removed_or_moved, false, queue_overflow) {
                    self.overflowed = true;
                } else if (ev.mask & libc::IN_IGNORED) != 0 {
                    self.wd_to_rel.remove(&ev.wd);
                } else if let Some(dir_rel) = self.wd_to_rel.get(&ev.wd).cloned() {
                    let name_slice = &buf.0[offset + header_size..next_offset];
                    let nul_pos = name_slice.iter().position(|&b| b == 0).unwrap_or(name_slice.len());
                    let name_bytes = &name_slice[..nul_pos];
                    let name_str = String::from_utf8_lossy(name_bytes);

                    if !name_str.is_empty() && !is_skipped_dir_name(&name_str) {
                        let rel_path = if dir_rel.as_os_str().is_empty() {
                            PathBuf::from(name_str.as_ref())
                        } else {
                            dir_rel.join(name_str.as_ref())
                        };
                        if (ev.mask & libc::IN_ISDIR) != 0 {
                            let dir_removed_or_moved = (ev.mask
                                & (libc::IN_MOVED_FROM | libc::IN_DELETE | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF))
                                != 0;
                            if should_mark_watch_overflow(0, MAX_WALK_DEPTH, dir_removed_or_moved, false, false) {
                                self.overflowed = true;
                            } else if (ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO)) != 0 {
                                let abs_path = self.root.join(&rel_path);
                                newly_created_dirs.push((abs_path, rel_path));
                            }
                        } else {
                            if (ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO)) != 0 {
                                self.watched_files = self.watched_files.saturating_add(1);
                            } else if (ev.mask & (libc::IN_DELETE | libc::IN_MOVED_FROM)) != 0 {
                                self.watched_files = self.watched_files.saturating_sub(1);
                            }
                            self.dirty.insert(rel_path.to_string_lossy().into_owned());
                        }
                    }
                }

                offset = next_offset;
            }
        }

        newly_created_dirs.sort_by(|a, b| a.1.cmp(&b.1));
        for (abs_dir, rel_dir) in newly_created_dirs {
            let child_depth = rel_dir.components().count();
            if abs_dir.is_dir() {
                if self.walk_and_watch(&abs_dir, &rel_dir, child_depth, true).is_err()
                    && should_mark_watch_overflow(child_depth, MAX_WALK_DEPTH, false, true, false)
                {
                    self.overflowed = true;
                }
            } else if should_mark_watch_overflow(child_depth, MAX_WALK_DEPTH, true, false, false) {
                self.overflowed = true;
            }
        }
    }
}

/// Persistent thread-safe Linux `inotify` Watch DAG engine keyed by canonical workspace root.
/// Stored inside `fast-daemon` so repeated null-build queries complete in microseconds with
/// zero `stat()` calls on untouched files.
pub(crate) struct WatchDagEngine {
    #[cfg(target_os = "linux")]
    roots: Mutex<HashMap<PathBuf, RootWatcher>>,
}

impl WatchDagEngine {
    pub(crate) fn new() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            roots: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn query_root(&self, root: &Path, force_full: bool) -> Result<WatchQuerySummary, RunError> {
        let started = Instant::now();
        let canonical_root = fs::canonicalize(root)
            .map_err(|err| RunError::Internal(format!("canonicalizing watch root {}: {err}", root.display())))?;
        if !canonical_root.is_dir() {
            return Err(RunError::Internal(format!("watch root {} is not a directory", canonical_root.display())));
        }

        let mut map =
            self.roots.lock().map_err(|_| RunError::Internal("watch DAG engine mutex poisoned".to_string()))?;

        if let Some(watcher) = map.get_mut(&canonical_root) {
            watcher.drain_events();
            let action = decide_watch_dag_action(watcher.state(), force_full);
            match action {
                WatchAction::ZeroStatNullBuild => Ok(WatchQuerySummary {
                    status: "ok".to_string(),
                    root: canonical_root.to_string_lossy().into_owned(),
                    action: "zero_stat_null_build".to_string(),
                    zero_stat: true,
                    epoch: watcher.epoch,
                    watched_files: watcher.watched_files,
                    watched_dirs: watcher.watched_dirs,
                    dirty_files: Vec::new(),
                    overflowed: false,
                    elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                }),
                WatchAction::IncrementalDirtyFrontier => {
                    let dirty_files: Vec<String> = watcher.dirty.iter().cloned().collect();
                    watcher.dirty.clear();
                    watcher.epoch = watcher.epoch.saturating_add(1);
                    Ok(WatchQuerySummary {
                        status: "ok".to_string(),
                        root: canonical_root.to_string_lossy().into_owned(),
                        action: "incremental_dirty_frontier".to_string(),
                        zero_stat: false,
                        epoch: watcher.epoch,
                        watched_files: watcher.watched_files,
                        watched_dirs: watcher.watched_dirs,
                        dirty_files,
                        overflowed: false,
                        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                    })
                }
                WatchAction::FullRescanFallback => {
                    watcher.rebuild_watches()?;
                    Ok(WatchQuerySummary {
                        status: "ok".to_string(),
                        root: canonical_root.to_string_lossy().into_owned(),
                        action: "full_rescan_fallback".to_string(),
                        zero_stat: false,
                        epoch: watcher.epoch,
                        watched_files: watcher.watched_files,
                        watched_dirs: watcher.watched_dirs,
                        dirty_files: Vec::new(),
                        overflowed: watcher.overflowed,
                        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                    })
                }
            }
        } else {
            let mut watcher = RootWatcher::new(canonical_root.clone())?;
            // First query always routes through `decide_watch_dag_action` with `initialized = false`.
            let _ = decide_watch_dag_action(watcher.state(), force_full);
            watcher.rebuild_watches()?;
            let summary = WatchQuerySummary {
                status: "ok".to_string(),
                root: canonical_root.to_string_lossy().into_owned(),
                action: "full_rescan_fallback".to_string(),
                zero_stat: false,
                epoch: watcher.epoch,
                watched_files: watcher.watched_files,
                watched_dirs: watcher.watched_dirs,
                dirty_files: Vec::new(),
                overflowed: watcher.overflowed,
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            };
            map.insert(canonical_root, watcher);
            Ok(summary)
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn query_root(&self, root: &Path, _force_full: bool) -> Result<WatchQuerySummary, RunError> {
        run_watch_query_cold(root)
    }
}

fn walk_count_cold(
    dir: &Path,
    depth: usize,
    files: &mut usize,
    dirs: &mut usize,
    overflowed: &mut bool,
) -> Result<(), RunError> {
    if should_mark_watch_overflow(depth, MAX_WALK_DEPTH, false, false, *overflowed) {
        *overflowed = true;
        return Ok(());
    }
    *dirs = dirs.saturating_add(1);
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(dir)
        .map_err(|err| RunError::Internal(format!("reading directory {}: {err}", dir.display())))?
        .flatten()
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if let Some(name) = entry.file_name().to_str()
            && is_skipped_dir_name(name)
        {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            if should_mark_watch_overflow(depth, MAX_WALK_DEPTH, false, true, false) {
                *overflowed = true;
            }
            continue;
        };
        if ft.is_dir() {
            walk_count_cold(&entry.path(), depth + 1, files, dirs, overflowed)?;
        } else if ft.is_file() || ft.is_symlink() {
            *files = files.saturating_add(1);
        }
    }
    Ok(())
}

/// Cold CLI parity fallback for `mantle watch query <root>` when `fast-daemon` is not active.
pub(crate) fn run_watch_query_cold(root: &Path) -> Result<WatchQuerySummary, RunError> {
    let started = Instant::now();
    let canonical_root = fs::canonicalize(root)
        .map_err(|err| RunError::Internal(format!("canonicalizing watch root {}: {err}", root.display())))?;
    if !canonical_root.is_dir() {
        return Err(RunError::Internal(format!("watch root {} is not a directory", canonical_root.display())));
    }
    let cold_state = WatchDagState {
        epoch: 0,
        watched_files: 0,
        dirty_files: 0,
        overflowed: false,
        initialized: false,
    };
    let action = decide_watch_dag_action(cold_state, true);
    let mut watched_files = 0usize;
    let mut watched_dirs = 0usize;
    let mut overflowed = false;
    walk_count_cold(&canonical_root, 0, &mut watched_files, &mut watched_dirs, &mut overflowed)?;

    let action_str = match action {
        WatchAction::ZeroStatNullBuild => "zero_stat_null_build",
        WatchAction::IncrementalDirtyFrontier => "incremental_dirty_frontier",
        WatchAction::FullRescanFallback => "full_rescan_fallback",
    };

    Ok(WatchQuerySummary {
        status: "ok".to_string(),
        root: canonical_root.to_string_lossy().into_owned(),
        action: action_str.to_string(),
        zero_stat: false,
        epoch: 1,
        watched_files,
        watched_dirs,
        dirty_files: Vec::new(),
        overflowed,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

// ---------------------------------------------------------------------------
// 3. Zero-Copy Materialization Engine (FICLONE / Hardlink / Deferred)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MaterializeSummary {
    pub(crate) status: String,
    pub(crate) strategy: String,
    pub(crate) files: usize,
    pub(crate) bytes: u64,
    pub(crate) elapsed_ms: f64,
}

#[derive(Debug, Serialize, Deserialize)]
struct DeferredEntry {
    path: String,
    bytes: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct DeferredManifest {
    schema: String,
    src_dir: String,
    files: usize,
    bytes: u64,
    entries: Vec<DeferredEntry>,
}

fn strategy_label(strategy: MaterializeStrategy) -> &'static str {
    match strategy {
        MaterializeStrategy::DeferredCasHandle => "deferred_cas_handle",
        MaterializeStrategy::ReflinkZeroCopy => "reflink_zero_copy",
        MaterializeStrategy::HardlinkImmutable => "hardlink_immutable",
        MaterializeStrategy::StreamingCopyFallback => "streaming_copy_fallback",
    }
}

fn cached_dev_supports_reflink(dev: u64) -> bool {
    let map = REFLINK_SUPPORT_BY_DEV.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = map.lock()
        && let Some(&supported) = guard.get(&dev)
    {
        return supported;
    }
    true
}

fn set_dev_supports_reflink(dev: u64, supported: bool) {
    let map = REFLINK_SUPPORT_BY_DEV.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = map.lock() {
        guard.insert(dev, supported);
    }
}

fn hash_file_blake3(path: &Path) -> Result<(u64, blake3::Hash), std::io::Error> {
    let mut file = fs::File::open(path)?;
    let expected_len = file.metadata()?.len();
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0_u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    if total != expected_len {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("short read hashing {}: read {total} of {expected_len} bytes", path.display()),
        ));
    }
    Ok((total, hasher.finalize()))
}

fn verify_source_tree_blake3(
    src_dir: &Path,
    depth: usize,
    digests: &mut HashMap<PathBuf, (u64, blake3::Hash)>,
) -> Result<bool, RunError> {
    if depth > MAX_WALK_DEPTH {
        return Err(RunError::Build(format!("materialization depth limit ({MAX_WALK_DEPTH}) exceeded")));
    }
    let Ok(rd) = fs::read_dir(src_dir) else {
        return Ok(false);
    };
    let mut dir_entries = Vec::new();
    for entry in rd {
        let Ok(entry) = entry else {
            return Ok(false);
        };
        dir_entries.push(entry);
    }
    dir_entries.sort_by_key(|e| e.file_name());
    for entry in dir_entries {
        let Ok(ft) = entry.file_type() else {
            return Ok(false);
        };
        let path = entry.path();
        if ft.is_dir() {
            if !verify_source_tree_blake3(&path, depth + 1, digests)? {
                return Ok(false);
            }
        } else if ft.is_file() {
            match hash_file_blake3(&path) {
                Ok(entry_digest) => {
                    digests.insert(path, entry_digest);
                }
                Err(_) => return Ok(false),
            }
        }
    }
    Ok(true)
}

fn unlink_existing_dst_entry(dst_path: &Path) -> Result<(), RunError> {
    match fs::symlink_metadata(dst_path) {
        Ok(meta) => {
            if meta.file_type().is_dir() {
                fs::remove_dir_all(dst_path).map_err(|err| {
                    RunError::Internal(format!("removing existing directory {}: {err}", dst_path.display()))
                })?;
            } else {
                fs::remove_file(dst_path).map_err(|err| {
                    RunError::Internal(format!("removing existing destination {}: {err}", dst_path.display()))
                })?;
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(RunError::Internal(format!("lstat destination {}: {err}", dst_path.display()))),
    }
}

#[cfg(target_os = "linux")]
fn try_reflink_file(
    src_path: &Path,
    dst_path: &Path,
    expected: Option<(u64, blake3::Hash)>,
) -> Result<Option<u64>, RunError> {
    unlink_existing_dst_entry(dst_path)?;
    let src_file = fs::File::open(src_path)
        .map_err(|err| RunError::Internal(format!("opening source file {}: {err}", src_path.display())))?;
    let src_len = src_file
        .metadata()
        .map_err(|err| RunError::Internal(format!("stat source file {}: {err}", src_path.display())))?
        .len();
    let dst_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst_path)
        .map_err(|err| RunError::Internal(format!("creating destination file {}: {err}", dst_path.display())))?;
    // SAFETY: `dst_file` and `src_file` are open regular file descriptors and `FICLONE_IOCTL`
    // expects an integer fd argument.
    let rc = unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE_IOCTL, src_file.as_raw_fd()) };
    if rc == 0 {
        drop(dst_file);
        let (dst_len, dst_hash) = hash_file_blake3(dst_path).map_err(|err| {
            let _ = fs::remove_file(dst_path);
            RunError::Build(format!("verifying reflinked file {}: {err}", dst_path.display()))
        })?;
        let digest_ok =
            dst_len == src_len && expected.is_none_or(|(exp_len, exp_hash)| dst_len == exp_len && dst_hash == exp_hash);
        if !digest_ok {
            let _ = fs::remove_file(dst_path);
            return Err(RunError::Build(format!(
                "reflink BLAKE3/size verification failed for {} -> {}",
                src_path.display(),
                dst_path.display()
            )));
        }
        return Ok(Some(dst_len));
    }
    let err = std::io::Error::last_os_error();
    let raw = err.raw_os_error();
    drop(dst_file);
    let _ = fs::remove_file(dst_path);
    if matches!(raw, Some(libc::EOPNOTSUPP | libc::EXDEV | libc::EINVAL | libc::ENOTTY | libc::ENOSYS | libc::EPERM)) {
        return Ok(None);
    }
    Err(RunError::Internal(format!(
        "FICLONE {} -> {} failed: {err}",
        src_path.display(),
        dst_path.display()
    )))
}

#[cfg(not(target_os = "linux"))]
fn try_reflink_file(
    _src_path: &Path,
    _dst_path: &Path,
    _expected: Option<(u64, blake3::Hash)>,
) -> Result<Option<u64>, RunError> {
    Ok(None)
}

fn collect_deferred_entries(
    src_root: &Path,
    cur_dir: &Path,
    depth: usize,
    entries: &mut Vec<DeferredEntry>,
    total_bytes: &mut u64,
) -> Result<(), RunError> {
    if depth > MAX_WALK_DEPTH {
        return Err(RunError::Build(format!("materialization depth limit ({MAX_WALK_DEPTH}) exceeded")));
    }
    let rd = fs::read_dir(cur_dir)
        .map_err(|err| RunError::Internal(format!("reading directory {}: {err}", cur_dir.display())))?;
    let mut dir_entries = Vec::new();
    for entry in rd {
        let entry =
            entry.map_err(|err| RunError::Internal(format!("reading entry in {}: {err}", cur_dir.display())))?;
        dir_entries.push(entry);
    }
    dir_entries.sort_by_key(|e| e.file_name());
    for entry in dir_entries {
        let ft = entry
            .file_type()
            .map_err(|err| RunError::Internal(format!("file_type for {}: {err}", entry.path().display())))?;
        let path = entry.path();
        if ft.is_dir() {
            collect_deferred_entries(src_root, &path, depth + 1, entries, total_bytes)?;
        } else {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            let rel = path.strip_prefix(src_root).unwrap_or(&path).to_string_lossy().into_owned();
            *total_bytes = total_bytes.saturating_add(size);
            entries.push(DeferredEntry { path: rel, bytes: size });
        }
    }
    Ok(())
}

struct MaterializeCtx {
    same_filesystem: bool,
    supports_reflink: bool,
    immutable: bool,
    blake3_verified: bool,
    dst_dev: u64,
    strategy: MaterializeStrategy,
    src_digests: HashMap<PathBuf, (u64, blake3::Hash)>,
    files: usize,
    bytes: u64,
}

fn materialize_file(
    ctx: &mut MaterializeCtx,
    src_path: &Path,
    dst_path: &Path,
    size_hint: Option<u64>,
) -> Result<(), RunError> {
    let expected = ctx.src_digests.get(src_path).copied();
    loop {
        match ctx.strategy {
            MaterializeStrategy::ReflinkZeroCopy => match try_reflink_file(src_path, dst_path, expected)? {
                Some(cloned_bytes) => {
                    ctx.files = ctx.files.saturating_add(1);
                    ctx.bytes = ctx.bytes.saturating_add(cloned_bytes);
                    return Ok(());
                }
                None => {
                    ctx.supports_reflink = false;
                    set_dev_supports_reflink(ctx.dst_dev, false);
                    let next = decide_materialize_strategy(
                        true,
                        ctx.same_filesystem,
                        ctx.supports_reflink,
                        ctx.immutable,
                        ctx.blake3_verified,
                    )
                    .ok_or_else(|| {
                        RunError::Build("materialization strategy refused after reflink fallback".to_string())
                    })?;
                    ctx.strategy = next;
                }
            },
            MaterializeStrategy::HardlinkImmutable => {
                unlink_existing_dst_entry(dst_path)?;
                fs::hard_link(src_path, dst_path).map_err(|err| {
                    RunError::Internal(format!(
                        "hardlink {} -> {} failed: {err}",
                        src_path.display(),
                        dst_path.display()
                    ))
                })?;
                let file_bytes = expected
                    .map(|(len, _)| len)
                    .or(size_hint)
                    .unwrap_or_else(|| fs::metadata(src_path).map(|m| m.len()).unwrap_or(0));
                ctx.files = ctx.files.saturating_add(1);
                ctx.bytes = ctx.bytes.saturating_add(file_bytes);
                return Ok(());
            }
            MaterializeStrategy::StreamingCopyFallback => {
                unlink_existing_dst_entry(dst_path)?;
                let mut src_file = fs::File::open(src_path)
                    .map_err(|err| RunError::Internal(format!("opening source {}: {err}", src_path.display())))?;
                let src_meta = src_file
                    .metadata()
                    .map_err(|err| RunError::Internal(format!("stat source {}: {err}", src_path.display())))?;
                let mut dst_file =
                    fs::OpenOptions::new().write(true).create_new(true).open(dst_path).map_err(|err| {
                        RunError::Internal(format!("creating destination {}: {err}", dst_path.display()))
                    })?;
                let mut hasher = blake3::Hasher::new();
                let mut buf = [0_u8; 64 * 1024];
                let mut copied = 0_u64;
                loop {
                    let n = match src_file.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(err) => {
                            drop(dst_file);
                            let _ = fs::remove_file(dst_path);
                            return Err(RunError::Internal(format!("reading source {}: {err}", src_path.display())));
                        }
                    };
                    if let Err(err) = dst_file.write_all(&buf[..n]) {
                        drop(dst_file);
                        let _ = fs::remove_file(dst_path);
                        return Err(RunError::Internal(format!("writing destination {}: {err}", dst_path.display())));
                    }
                    hasher.update(&buf[..n]);
                    copied = copied.saturating_add(n as u64);
                }
                let actual_hash = hasher.finalize();
                let digest_ok = copied == src_meta.len()
                    && expected.is_none_or(|(exp_len, exp_hash)| copied == exp_len && actual_hash == exp_hash);
                if !digest_ok {
                    drop(dst_file);
                    let _ = fs::remove_file(dst_path);
                    return Err(RunError::Build(format!(
                        "copy BLAKE3/size verification failed for {} -> {}",
                        src_path.display(),
                        dst_path.display()
                    )));
                }
                let _ = dst_file.set_permissions(src_meta.permissions());
                ctx.files = ctx.files.saturating_add(1);
                ctx.bytes = ctx.bytes.saturating_add(copied);
                return Ok(());
            }
            MaterializeStrategy::DeferredCasHandle => {
                return Err(RunError::Internal("unexpected DeferredCasHandle during file materialization".to_string()));
            }
        }
    }
}

fn materialize_dir_recursive(
    ctx: &mut MaterializeCtx,
    src_dir: &Path,
    dst_dir: &Path,
    depth: usize,
) -> Result<(), RunError> {
    if depth > MAX_WALK_DEPTH {
        return Err(RunError::Build(format!("materialization depth limit ({MAX_WALK_DEPTH}) exceeded")));
    }
    let rd = fs::read_dir(src_dir)
        .map_err(|err| RunError::Internal(format!("reading source directory {}: {err}", src_dir.display())))?;
    let mut dir_entries = Vec::new();
    for entry in rd {
        let entry =
            entry.map_err(|err| RunError::Internal(format!("reading entry in {}: {err}", src_dir.display())))?;
        dir_entries.push(entry);
    }
    dir_entries.sort_by_key(|e| e.file_name());
    for entry in dir_entries {
        let ft = entry
            .file_type()
            .map_err(|err| RunError::Internal(format!("reading file type {}: {err}", entry.path().display())))?;
        let src_child = entry.path();
        let dst_child = dst_dir.join(entry.file_name());
        if ft.is_dir() {
            match fs::symlink_metadata(&dst_child) {
                Ok(meta) if !meta.file_type().is_dir() => {
                    fs::remove_file(&dst_child).map_err(|err| {
                        RunError::Internal(format!("removing non-directory {}: {err}", dst_child.display()))
                    })?;
                }
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(RunError::Internal(format!("lstat destination {}: {err}", dst_child.display())));
                }
            }
            fs::create_dir_all(&dst_child)
                .map_err(|err| RunError::Internal(format!("creating directory {}: {err}", dst_child.display())))?;
            materialize_dir_recursive(ctx, &src_child, &dst_child, depth + 1)?;
        } else if ft.is_symlink() {
            let link_target = fs::read_link(&src_child)
                .map_err(|err| RunError::Internal(format!("reading symlink {}: {err}", src_child.display())))?;
            unlink_existing_dst_entry(&dst_child)?;
            std::os::unix::fs::symlink(&link_target, &dst_child).map_err(|err| {
                RunError::Internal(format!(
                    "creating symlink {} -> {}: {err}",
                    dst_child.display(),
                    link_target.display()
                ))
            })?;
            ctx.files = ctx.files.saturating_add(1);
        } else if ft.is_file() {
            let size_hint = if matches!(ctx.strategy, MaterializeStrategy::HardlinkImmutable) {
                entry.metadata().ok().map(|m| m.len())
            } else {
                None
            };
            materialize_file(ctx, &src_child, &dst_child, size_hint)?;
        }
    }
    Ok(())
}

/// Recursively materializes `src_dir` into `dst_dir` using the Verus-verified
/// `decide_materialize_strategy` hierarchy:
/// `DeferredCasHandle` -> `ReflinkZeroCopy` (`FICLONE`) -> `HardlinkImmutable` ->
/// `StreamingCopyFallback`.
pub(crate) fn materialize_tree_zero_copy(
    src_dir: &Path,
    dst_dir: &Path,
    immutable: bool,
    deferred_only: bool,
) -> Result<MaterializeSummary, RunError> {
    let started = Instant::now();
    let src_meta = fs::metadata(src_dir)
        .map_err(|err| RunError::Internal(format!("stat source dir {}: {err}", src_dir.display())))?;
    if !src_meta.is_dir() {
        return Err(RunError::Internal(format!("source path {} is not a directory", src_dir.display())));
    }
    fs::create_dir_all(dst_dir)
        .map_err(|err| RunError::Internal(format!("creating destination dir {}: {err}", dst_dir.display())))?;
    let dst_meta = fs::metadata(dst_dir)
        .map_err(|err| RunError::Internal(format!("stat destination dir {}: {err}", dst_dir.display())))?;

    let mut src_digests = HashMap::new();
    let blake3_verified = verify_source_tree_blake3(src_dir, 0, &mut src_digests)?;

    let same_filesystem = src_meta.dev() == dst_meta.dev();
    let dst_dev = dst_meta.dev();
    let supports_reflink = same_filesystem && cached_dev_supports_reflink(dst_dev);

    let strategy =
        decide_materialize_strategy(!deferred_only, same_filesystem, supports_reflink, immutable, blake3_verified)
            .ok_or_else(|| RunError::Build("materialization refused: BLAKE3 verification failed".to_string()))?;

    if matches!(strategy, MaterializeStrategy::DeferredCasHandle) {
        let mut entries = Vec::new();
        let mut total_bytes = 0_u64;
        collect_deferred_entries(src_dir, src_dir, 0, &mut entries, &mut total_bytes)?;
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        let files = entries.len();
        let manifest = DeferredManifest {
            schema: DEFERRED_MANIFEST_SCHEMA.to_string(),
            src_dir: src_dir.to_string_lossy().into_owned(),
            files,
            bytes: total_bytes,
            entries,
        };
        let encoded = serde_json::to_vec(&manifest)
            .map_err(|err| RunError::Internal(format!("serializing deferred manifest: {err}")))?;
        atomic_write_bytes(&dst_dir.join(DEFERRED_MANIFEST_FILENAME), &encoded)?;
        return Ok(MaterializeSummary {
            status: "ok".to_string(),
            strategy: strategy_label(strategy).to_string(),
            files,
            bytes: total_bytes,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        });
    }

    let mut ctx = MaterializeCtx {
        same_filesystem,
        supports_reflink,
        immutable,
        blake3_verified,
        dst_dev,
        strategy,
        src_digests,
        files: 0,
        bytes: 0,
    };
    materialize_dir_recursive(&mut ctx, src_dir, dst_dir, 0)?;

    Ok(MaterializeSummary {
        status: "ok".to_string(),
        strategy: strategy_label(ctx.strategy).to_string(),
        files: ctx.files,
        bytes: ctx.bytes,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}
