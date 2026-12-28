//! Nix-exact derivation instantiation (`derivationStrict`'s back half).
//!
//! The evaluator-facing builtin in [`crate::builtins`] collects a
//! [`DerivationSpec`] from the argument attribute set; this module turns it
//! into a `nix_derivation::ValidatedDerivation` with real SHA-256 output and
//! `.drv` paths, records it (with its unmasked modulo hash) in
//! [`KnownDerivations`], and expands string context into `inputDrvs` /
//! `inputSrcs` exactly like Nix, including the full filesystem closure for
//! whole-derivation (`=`) context.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use nix_derivation::CAHash;
use nix_derivation::DerivationBuilder;
use nix_derivation::HashDerivationError;
use nix_derivation::NixHash;
use nix_derivation::Output;
use nix_derivation::StorePath;
use nix_derivation::StructuredAttrs;
use nix_derivation::ValidatedDerivation;
use nix_derivation::store_path::output_path_name;
use snix_eval::ErrorKind;
use snix_eval::NixContext;
use snix_eval::NixContextElement;

use crate::eval_io::VirtualStore;

/// Everything `derivationStrict` gathered from its arguments.
#[derive(Debug, Default)]
pub struct DerivationSpec {
    /// Derivation name.
    pub name: String,
    /// `builder` attribute.
    pub builder: String,
    /// `system` attribute.
    pub system: String,
    /// `args` attribute.
    pub arguments: Vec<String>,
    /// Environment (empty apart from outputs under structured attributes).
    pub environment: BTreeMap<String, Vec<u8>>,
    /// Output names in declaration order (defaults to `out`).
    pub outputs: Vec<String>,
    /// `__structuredAttrs` JSON object, when enabled.
    pub structured: Option<BTreeMap<String, serde_json::Value>>,
    /// Union of all string contexts seen in the arguments.
    pub context: NixContext,
    /// Fixed-output content address, when `outputHash` was given.
    pub fixed_output: Option<CAHash>,
}

/// A derivation instantiated during evaluation.
#[derive(Clone, Debug)]
pub struct KnownDerivation {
    /// The validated derivation (output paths filled in).
    pub derivation: ValidatedDerivation,
    /// Canonical ATerm bytes (cached once for both `.drv` path hashing and export).
    pub aterm_bytes: Vec<u8>,
    /// Unmasked `hashDerivationModulo`, as consumed by dependants.
    pub modulo_hash: [u8; 32],
}

/// All derivations instantiated so far, keyed by `.drv` store path.
#[derive(Debug, Default)]
pub struct KnownDerivations {
    by_path: BTreeMap<StorePath, KnownDerivation>,
}

/// Output path and `.drv` path of a freshly instantiated derivation.
#[derive(Debug)]
pub struct InstantiatedPaths {
    /// The `.drv` store path.
    pub drv_path: StorePath,
    /// Output name → output store path.
    pub outputs: BTreeMap<String, StorePath>,
}

fn abort(message: impl Into<String>) -> ErrorKind {
    ErrorKind::Abort(message.into())
}

fn parse_store_path(text: &str) -> Result<StorePath, ErrorKind> {
    StorePath::from_absolute_path(text.as_bytes())
        .map_err(|error| abort(format!("string context refers to an invalid store path {text:?}: {error}")))
}

fn hash_error(error: HashDerivationError<String>) -> ErrorKind {
    match error {
        HashDerivationError::Derivation(error) => abort(format!("invalid derivation: {error}")),
        HashDerivationError::Resolve { path, error } => abort(format!(
            "derivation input {} was not instantiated by this evaluation: {error}",
            path.to_absolute_path()
        )),
    }
}

impl KnownDerivations {
    /// Looks up a derivation by `.drv` path.
    pub fn get(&self, drv_path: &StorePath) -> Option<&KnownDerivation> {
        self.by_path.get(drv_path)
    }

    /// Number of instantiated derivations.
    pub fn len(&self) -> usize {
        self.by_path.len()
    }

    /// Whether nothing was instantiated.
    pub fn is_empty(&self) -> bool {
        self.by_path.is_empty()
    }

    /// Every instantiated derivation.
    pub fn iter(&self) -> impl Iterator<Item = (&StorePath, &KnownDerivation)> {
        self.by_path.iter()
    }

    /// The `.drv` closure of `root` over `inputDrvs` (including `root`).
    pub fn drv_closure(&self, root: &StorePath) -> Result<BTreeSet<StorePath>, ErrorKind> {
        let mut seen = BTreeSet::new();
        let mut queue = vec![root.clone()];
        while let Some(path) = queue.pop() {
            if !seen.insert(path.clone()) {
                continue;
            }
            let known =
                self.get(&path).ok_or_else(|| abort(format!("derivation {} is unknown", path.to_absolute_path())))?;
            queue.extend(known.derivation.input_derivations().keys().cloned());
        }
        Ok(seen)
    }

    /// Builds, validates, and records the derivation described by `spec`.
    pub fn instantiate(&mut self, spec: DerivationSpec, store: &VirtualStore) -> Result<InstantiatedPaths, ErrorKind> {
        let mut builder = DerivationBuilder::new(&spec.name, &spec.system, &spec.builder);
        *builder.arguments_mut() = spec.arguments;
        *builder.environment_mut() = spec.environment;
        if let Some(structured) = &spec.structured {
            let json = serde_json::to_vec(structured).map_err(|error| abort(error.to_string()))?;
            let attrs = StructuredAttrs::from_json_bytes(json)
                .map_err(|error| abort(format!("invalid structured attributes: {error}")))?;
            builder = builder.structured_attrs(attrs);
        }
        match spec.fixed_output {
            Some(ca) => {
                if spec.outputs != ["out"] {
                    return Err(abort(format!(
                        "derivation '{}': multiple outputs are not supported in fixed-output derivations",
                        spec.name
                    )));
                }
                builder.outputs_mut().insert("out".to_owned(), Output::Fixed { ca });
            }
            None => {
                for output in &spec.outputs {
                    let name = output_path_name(&spec.name, output)
                        .map_err(|error| abort(format!("derivation '{}': {error}", spec.name)))?;
                    let pending = StorePath::from_parts([0; 20], &name).map_err(|error| abort(error.to_string()))?;
                    builder.outputs_mut().insert(output.clone(), Output::InputAddressed { path: pending });
                }
            }
        }
        self.add_context_inputs(&spec.context, &mut builder, store)?;
        let resolve = |path: &StorePath| -> Result<[u8; 32], String> {
            self.get(path).map(|known| known.modulo_hash).ok_or_else(|| "unknown input derivation".to_owned())
        };
        let derivation = builder.try_build_with_input_hashes(resolve).map_err(hash_error)?;
        let aterm_bytes = derivation.to_aterm_bytes();
        let references: Vec<String> = derivation
            .input_derivations()
            .keys()
            .chain(derivation.input_sources().iter())
            .map(StorePath::to_absolute_path)
            .collect();
        let drv_path = nix_derivation::store_path::build_text_path(
            &format!("{}.drv", spec.name),
            &aterm_bytes,
            references.iter().map(String::as_str),
        )
        .map_err(|error| abort(format!("derivation '{}': {error}", spec.name)))?;
        let outputs = derivation
            .resolved_outputs()
            .into_iter()
            .filter_map(|(name, output)| output.path.map(|path| (name, path)))
            .collect();
        if !self.by_path.contains_key(&drv_path) {
            let modulo_hash = derivation.try_hash_derivation_modulo(false, resolve).map_err(hash_error)?;
            self.by_path.insert(drv_path.clone(), KnownDerivation {
                derivation,
                aterm_bytes,
                modulo_hash,
            });
        }
        Ok(InstantiatedPaths { drv_path, outputs })
    }

    /// Expands string context into derivation inputs, as Nix's
    /// `derivationStrict` does.
    fn add_context_inputs(
        &self,
        context: &NixContext,
        builder: &mut DerivationBuilder,
        store: &VirtualStore,
    ) -> Result<(), ErrorKind> {
        for element in context.iter() {
            match element {
                NixContextElement::Plain(path) => {
                    builder.input_sources_mut().insert(parse_store_path(path)?);
                }
                NixContextElement::Single { name, derivation } => {
                    builder
                        .input_derivations_mut()
                        .entry(parse_store_path(derivation)?)
                        .or_default()
                        .insert_output(name.clone());
                }
                NixContextElement::Derivation(drv_path) => {
                    self.add_fs_closure(parse_store_path(drv_path)?, builder, store)?;
                }
            }
        }
        Ok(())
    }

    /// Nix's `computeFSClosure` for `=`-context: every path reachable from
    /// the `.drv` file becomes an input source, and every `.drv` in that
    /// closure an input derivation with all of its outputs.
    fn add_fs_closure(
        &self,
        root: StorePath,
        builder: &mut DerivationBuilder,
        store: &VirtualStore,
    ) -> Result<(), ErrorKind> {
        let mut seen = BTreeSet::new();
        let mut queue = vec![root];
        while let Some(path) = queue.pop() {
            if !seen.insert(path.clone()) {
                continue;
            }
            builder.input_sources_mut().insert(path.clone());
            if path.is_derivation() {
                let known = self
                    .get(&path)
                    .ok_or_else(|| abort(format!("derivation {} is unknown", path.to_absolute_path())))?;
                let input = builder.input_derivations_mut().entry(path.clone()).or_default();
                for output in known.derivation.outputs().keys() {
                    input.insert_output(output.clone());
                }
                queue.extend(known.derivation.input_derivations().keys().cloned());
                queue.extend(known.derivation.input_sources().iter().cloned());
            } else {
                for reference in store.references_of(&path) {
                    queue.push(parse_store_path(&reference)?);
                }
            }
        }
        Ok(())
    }
}

/// How `outputHashMode` ingests the fixed output.
fn content_address_method(mode: Option<&str>) -> Result<&'static str, ErrorKind> {
    match mode {
        None | Some("flat") => Ok("flat"),
        Some("recursive" | "nar") => Ok("nar"),
        Some("text") => Ok("text"),
        Some("git") => Ok("git"),
        Some(other) => Err(abort(format!("invalid value '{other}' for 'outputHashMode' attribute"))),
    }
}

fn zero_digest_len(algo: &str) -> Result<usize, ErrorKind> {
    match algo {
        "md5" => Ok(16),
        "sha1" => Ok(20),
        "sha256" => Ok(32),
        "sha512" => Ok(64),
        other => Err(abort(format!("unknown hash algorithm '{other}'"))),
    }
}

/// Normalizes extra trailing `=` padding on SRI base64 hashes (for example
/// upstream nixpkgs's `python313` hash `sha256-<43 chars>==`) to match C++
/// Nix's lenient base64 decoder, while staying fail-closed on wrong lengths.
fn normalize_sri_padding(hash: &str) -> std::borrow::Cow<'_, str> {
    let Some((algo, rest)) = hash.split_once('-') else {
        return std::borrow::Cow::Borrowed(hash);
    };
    if !rest.ends_with('=') {
        return std::borrow::Cow::Borrowed(hash);
    }
    let trimmed = rest.trim_end_matches('=');
    let canonical_pad = match (algo, trimmed.len()) {
        ("md5", 22) | ("sha512", 86) => "==",
        ("sha1", 27) | ("sha256", 43) => "=",
        _ => return std::borrow::Cow::Borrowed(hash),
    };
    if rest.len() == trimmed.len() + canonical_pad.len() {
        return std::borrow::Cow::Borrowed(hash);
    }
    std::borrow::Cow::Owned(format!("{algo}-{trimmed}{canonical_pad}"))
}

/// Parses `outputHash` / `outputHashAlgo` / `outputHashMode` like Nix,
/// accepting SRI, `algo:digest`, and bare digests (base16, nixbase32,
/// base64). An empty hash stands for the all-zero "fake" hash.
pub fn fixed_output_content_address(
    hash: Option<&str>,
    algo: Option<&str>,
    mode: Option<&str>,
) -> Result<Option<CAHash>, ErrorKind> {
    let Some(hash) = hash else {
        return Ok(None);
    };
    let algo = algo.filter(|algo| !algo.is_empty());
    let method = content_address_method(mode)?;
    let parsed = if hash.is_empty() {
        let algo = algo.unwrap_or("sha256");
        NixHash::from_algo_and_digest(algo, &vec![0; zero_digest_len(algo)?])
    } else if hash.contains('-') || hash.contains(':') {
        let normalized = normalize_sri_padding(hash);
        NixHash::parse(normalized.as_ref())
    } else {
        let algo = algo.ok_or_else(|| abort(format!("hash '{hash}' does not include a type")))?;
        NixHash::parse(&format!("{algo}:{hash}"))
    }
    .map_err(|error| ErrorKind::InvalidHash(format!("{hash}: {error}")))?;
    if let Some(algo) = algo
        && algo != parsed.algo()
    {
        return Err(ErrorKind::InvalidHash(format!("hash '{hash}' should have type '{algo}'")));
    }
    CAHash::from_parts(method, parsed.algo(), parsed.digest_as_bytes())
        .map(Some)
        .map_err(|error| ErrorKind::InvalidHash(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_output_accepts_sri_and_bare_hashes() {
        let sri = fixed_output_content_address(
            Some("sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="),
            None,
            Some("recursive"),
        )
        .expect("sri")
        .expect("fixed");
        assert_eq!(sri.method(), "nar");
        let bare = fixed_output_content_address(
            Some("0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73"),
            Some("sha256"),
            None,
        )
        .expect("bare")
        .expect("fixed");
        assert_eq!(bare.method(), "flat");
        assert!(fixed_output_content_address(None, Some("sha256"), None).expect("none").is_none());
        let fake = fixed_output_content_address(Some(""), None, None).expect("fake").expect("fixed");
        assert_eq!(fake.hash().digest_as_bytes(), &[0; 32]);
    }

    #[test]
    fn fixed_output_rejects_mismatched_algo() {
        assert!(
            fixed_output_content_address(
                Some("sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="),
                Some("sha1"),
                None
            )
            .is_err()
        );
    }

    #[test]
    fn fixed_output_normalizes_extra_sri_trailing_padding() {
        let canonical = fixed_output_content_address(
            Some("sha256-9LG/s8ebW7EbjSKKElBBY7TA2rTWeYKNj18mtstqs10="),
            None,
            Some("flat"),
        )
        .expect("canonical sri")
        .expect("fixed");
        let double_pad = fixed_output_content_address(
            Some("sha256-9LG/s8ebW7EbjSKKElBBY7TA2rTWeYKNj18mtstqs10=="),
            None,
            Some("flat"),
        )
        .expect("double-padded sri should match C++ Nix")
        .expect("fixed");
        assert_eq!(double_pad, canonical);
        assert!(fixed_output_content_address(Some("sha256-notvalid=="), None, Some("flat")).is_err());
    }
}
