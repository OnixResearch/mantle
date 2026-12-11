//! Nickel 1.18 symbolic string (`tag-s%"..."%`) deserialization and lowering.
//!
//! Nickel 1.18 evaluates a symbolic string such as `drv-s%"%{dep}/bin/tool --flag"%`
//! to the record:
//! ```nickel
//! { tag = 'SymbolicString, prefix = 'drv, fragments = [ dep, "/bin/tool --flag" ] }
//! ```
//!
//! This module deserializes both plain strings and Nickel symbolic strings
//! (from direct `Expr::to_serde()` or JSON export), lowers embedded `Input`
//! fragments into a derivation's `inputs` vector with deterministic internal
//! markers, and substitutes those markers with resolved store paths or
//! placeholders during `convert()`.

use std::fmt;

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde::de;
use serde::de::EnumAccess;
use serde::de::MapAccess;
use serde::de::SeqAccess;
use serde::de::Visitor;
use serde::de::value::MapAccessDeserializer;
use serde::ser::SerializeMap;

use crate::error::Error;
use crate::nickel_string::NickelString;
use crate::types::Input;
use crate::types::deserialize_input_enum;

/// Upper bound on the number of fragments accepted in a single symbolic string.
pub const MAX_SYMBOLIC_FRAGMENTS: usize = 256;

/// Internal marker prefix written into lowered `builder`/`args`/`env` strings
/// to reference an index in `CrunchDerivation::inputs`.
pub(crate) const SYMBOLIC_INPUT_MARKER_PREFIX: &str = "{{mantle-symbolic-input:";

const SYMBOLIC_STRING_TAG: &str = "SymbolicString";

/// A single fragment inside a Nickel symbolic string.
#[derive(Debug, Clone)]
pub enum SymbolicFragment {
    /// Literal text segment.
    Text(String),
    /// Embedded build input (derivation, selected output, store path, plan output, or file ref).
    Input(Box<Input>),
}

/// A deserialized Nickel 1.18 symbolic string record.
#[derive(Debug, Clone)]
pub struct SymbolicString {
    pub prefix: String,
    pub fragments: Vec<SymbolicFragment>,
}

/// Either a plain string or a Nickel 1.18 symbolic string with embedded inputs.
#[derive(Debug, Clone)]
pub enum StringOrSymbolic {
    Plain(String),
    Symbolic(SymbolicString),
}

impl StringOrSymbolic {
    /// Return the plain string slice if this value is not symbolic.
    pub fn as_plain(&self) -> Option<&str> {
        match self {
            Self::Plain(value) => Some(value.as_str()),
            Self::Symbolic(_) => None,
        }
    }

    /// Return true when a plain string is empty or a symbolic string has no fragments.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Plain(value) => value.is_empty(),
            Self::Symbolic(symbolic) => symbolic.fragments.is_empty(),
        }
    }
}

impl From<String> for StringOrSymbolic {
    fn from(value: String) -> Self {
        Self::Plain(value)
    }
}

impl From<&str> for StringOrSymbolic {
    fn from(value: &str) -> Self {
        Self::Plain(value.to_owned())
    }
}

/// Resolution result for one entry of `CrunchDerivation::inputs` when referenced
/// from a symbolic string marker during `convert()`.
#[derive(Debug, Clone)]
pub(crate) enum SymbolicInputResolution {
    /// Concrete store path or placeholder string to splice into the rendered value.
    Path(String),
    /// Input succeeded for normal dependency registration but cannot be spliced as a path.
    Unavailable(String),
}

impl Serialize for SymbolicFragment {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Text(text) => serializer.serialize_str(text),
            Self::Input(input) => input.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for SymbolicFragment {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FragmentVisitor;

        impl<'de> Visitor<'de> for FragmentVisitor {
            type Value = SymbolicFragment;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string fragment or an embedded build input")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(SymbolicFragment::Text(value.to_owned()))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(SymbolicFragment::Text(value))
            }

            fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
                let input = deserialize_input_enum(data)?;
                Ok(SymbolicFragment::Input(Box::new(input)))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                let input = Input::deserialize(MapAccessDeserializer::new(map))?;
                Ok(SymbolicFragment::Input(Box::new(input)))
            }
        }

        deserializer.deserialize_any(FragmentVisitor)
    }
}

impl Serialize for SymbolicString {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(3))?;
        map.serialize_entry("tag", SYMBOLIC_STRING_TAG)?;
        map.serialize_entry("prefix", &self.prefix)?;
        map.serialize_entry("fragments", &self.fragments)?;
        map.end()
    }
}

struct BoundedFragments(Vec<SymbolicFragment>);

impl<'de> Deserialize<'de> for BoundedFragments {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FragmentsVisitor;

        impl<'de> Visitor<'de> for FragmentsVisitor {
            type Value = BoundedFragments;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an array of symbolic string fragments")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut fragments = Vec::new();
                while let Some(fragment) = seq.next_element::<SymbolicFragment>()? {
                    if fragments.len() >= MAX_SYMBOLIC_FRAGMENTS {
                        return Err(de::Error::custom(format!(
                            "symbolic string fragment count exceeds limit of {MAX_SYMBOLIC_FRAGMENTS}"
                        )));
                    }
                    fragments.push(fragment);
                }
                Ok(BoundedFragments(fragments))
            }
        }

        deserializer.deserialize_seq(FragmentsVisitor)
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum SymbolicStringField {
    Tag,
    Prefix,
    Fragments,
}

impl<'de> Deserialize<'de> for SymbolicString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SymbolicStringVisitor;

        impl<'de> Visitor<'de> for SymbolicStringVisitor {
            type Value = SymbolicString;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a Nickel symbolic string record { tag, prefix, fragments }")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut tag: Option<NickelString> = None;
                let mut prefix: Option<NickelString> = None;
                let mut fragments: Option<BoundedFragments> = None;

                while let Some(field) = map.next_key::<SymbolicStringField>()? {
                    match field {
                        SymbolicStringField::Tag => {
                            if tag.is_some() {
                                return Err(de::Error::duplicate_field("tag"));
                            }
                            tag = Some(map.next_value()?);
                        }
                        SymbolicStringField::Prefix => {
                            if prefix.is_some() {
                                return Err(de::Error::duplicate_field("prefix"));
                            }
                            prefix = Some(map.next_value()?);
                        }
                        SymbolicStringField::Fragments => {
                            if fragments.is_some() {
                                return Err(de::Error::duplicate_field("fragments"));
                            }
                            fragments = Some(map.next_value()?);
                        }
                    }
                }

                let tag = tag.ok_or_else(|| de::Error::missing_field("tag"))?;
                if tag.0 != SYMBOLIC_STRING_TAG {
                    return Err(de::Error::custom(format!(
                        "expected symbolic string tag '{SYMBOLIC_STRING_TAG}', got '{}'",
                        tag.0
                    )));
                }
                let prefix = prefix.ok_or_else(|| de::Error::missing_field("prefix"))?;
                if prefix.0.is_empty() {
                    return Err(de::Error::custom("symbolic string prefix must not be empty"));
                }
                let fragments = fragments.ok_or_else(|| de::Error::missing_field("fragments"))?.0;
                debug_assert!(fragments.len() <= MAX_SYMBOLIC_FRAGMENTS);
                Ok(SymbolicString {
                    prefix: prefix.0,
                    fragments,
                })
            }
        }

        deserializer.deserialize_map(SymbolicStringVisitor)
    }
}

impl Serialize for StringOrSymbolic {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Plain(value) => serializer.serialize_str(value),
            Self::Symbolic(symbolic) => symbolic.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for StringOrSymbolic {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StringOrSymbolicVisitor;

        impl<'de> Visitor<'de> for StringOrSymbolicVisitor {
            type Value = StringOrSymbolic;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a plain string or a Nickel symbolic string record")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(StringOrSymbolic::Plain(value.to_owned()))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(StringOrSymbolic::Plain(value))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                let symbolic = SymbolicString::deserialize(MapAccessDeserializer::new(map))?;
                Ok(StringOrSymbolic::Symbolic(symbolic))
            }
        }

        deserializer.deserialize_any(StringOrSymbolicVisitor)
    }
}

/// Lower a `StringOrSymbolic` into a rendered string while appending any
/// embedded `Input` fragments into `inputs`.
///
/// - Plain strings pass through unchanged.
/// - `Input::PlanOutput` fragments are deduplicated by binding name and render as
///   `{{mantle-plan-output:<name>}}`.
/// - All other `Input` fragments are appended to `inputs` and render as
///   `{{mantle-symbolic-input:<index>}}` for resolution in `convert()`.
pub(crate) fn lower_string_or_symbolic(value: StringOrSymbolic, inputs: &mut Vec<Input>) -> Result<String, String> {
    match value {
        StringOrSymbolic::Plain(plain) => Ok(plain),
        StringOrSymbolic::Symbolic(symbolic) => {
            if symbolic.fragments.len() > MAX_SYMBOLIC_FRAGMENTS {
                return Err(format!("symbolic string fragment count exceeds limit of {MAX_SYMBOLIC_FRAGMENTS}"));
            }
            let mut rendered = String::new();
            for fragment in symbolic.fragments {
                match fragment {
                    SymbolicFragment::Text(text) => {
                        if text.contains(SYMBOLIC_INPUT_MARKER_PREFIX) {
                            return Err("symbolic string text fragment may not contain internal marker".to_string());
                        }
                        rendered.push_str(&text);
                    }
                    SymbolicFragment::Input(input) => match *input {
                        Input::PlanOutput(plan_ref) => {
                            let name = plan_ref.name.clone();
                            let existing = inputs.iter().find_map(|existing| match existing {
                                Input::PlanOutput(existing_ref) if existing_ref.name == name => Some(existing_ref),
                                _ => None,
                            });
                            if let Some(existing_ref) = existing {
                                if existing_ref.plan_output != plan_ref.plan_output
                                    || existing_ref.root != plan_ref.root
                                    || existing_ref.unit_output != plan_ref.unit_output
                                    || existing_ref.producer.name != plan_ref.producer.name
                                {
                                    return Err(format!("conflicting symbolic plan-output reference '{name}'"));
                                }
                            } else {
                                inputs.push(Input::PlanOutput(plan_ref));
                            }
                            rendered.push_str("{{mantle-plan-output:");
                            rendered.push_str(&name);
                            rendered.push_str("}}");
                        }
                        other => {
                            let index = inputs.len();
                            inputs.push(other);
                            rendered.push_str(SYMBOLIC_INPUT_MARKER_PREFIX);
                            rendered.push_str(&index.to_string());
                            rendered.push_str("}}");
                        }
                    },
                }
            }
            Ok(rendered)
        }
    }
}

/// Replace all `{{mantle-symbolic-input:<index>}}` markers in `value` with their
/// resolved store paths or placeholders.
pub(crate) fn substitute_symbolic_input_markers(
    value: &str,
    resolutions: &[SymbolicInputResolution],
) -> Result<String, Error> {
    if !value.contains(SYMBOLIC_INPUT_MARKER_PREFIX) {
        return Ok(value.to_owned());
    }
    let mut result = String::new();
    result
        .try_reserve(value.len())
        .map_err(|error| Error::InvalidSymbolicString(format!("reserving substituted string: {error}")))?;
    let mut remainder = value;
    // Each iteration consumes at least one marker, so `value.len()` bounds iterations.
    for _ in 0..value.len() {
        let Some(start) = remainder.find(SYMBOLIC_INPUT_MARKER_PREFIX) else {
            result.push_str(remainder);
            debug_assert!(!result.contains(SYMBOLIC_INPUT_MARKER_PREFIX));
            return Ok(result);
        };
        result.push_str(&remainder[..start]);
        let following = remainder[start..]
            .strip_prefix(SYMBOLIC_INPUT_MARKER_PREFIX)
            .ok_or_else(|| Error::InvalidSymbolicString("malformed symbolic-input marker".to_string()))?;
        let (index_text, tail) = following
            .split_once("}}")
            .ok_or_else(|| Error::InvalidSymbolicString("unterminated symbolic-input marker".to_string()))?;
        let index: usize = index_text
            .parse()
            .map_err(|_| Error::InvalidSymbolicString(format!("invalid symbolic-input index '{index_text}'")))?;
        let resolution = resolutions.get(index).ok_or_else(|| {
            Error::InvalidSymbolicString(format!(
                "symbolic-input index {index} is out of bounds (inputs len {})",
                resolutions.len()
            ))
        })?;
        match resolution {
            SymbolicInputResolution::Path(path) => result.push_str(path),
            SymbolicInputResolution::Unavailable(reason) => {
                return Err(Error::InvalidSymbolicString(reason.clone()));
            }
        }
        remainder = tail;
    }
    Err(Error::InvalidSymbolicString("symbolic-input marker substitution exceeded its bound".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_string_deserializes_and_serializes_as_plain() {
        let parsed: StringOrSymbolic = serde_json::from_str(r#""/bin/sh""#).unwrap();
        assert_eq!(parsed.as_plain(), Some("/bin/sh"));
        assert_eq!(serde_json::to_string(&parsed).unwrap(), r#""/bin/sh""#);
    }

    #[test]
    fn symbolic_string_deserializes_from_json_with_embedded_drv() {
        let json = r#"{
            "tag": "SymbolicString",
            "prefix": "drv",
            "fragments": [
                { "name": "tool", "builder": "/bin/sh", "addressing_mode": "input-addressed" },
                "/bin/tool --flag"
            ]
        }"#;
        let parsed: StringOrSymbolic = serde_json::from_str(json).unwrap();
        match parsed {
            StringOrSymbolic::Symbolic(sym) => {
                assert_eq!(sym.prefix, "drv");
                assert_eq!(sym.fragments.len(), 2);
                assert!(
                    matches!(&sym.fragments[0], SymbolicFragment::Input(input) if matches!(input.as_ref(), Input::Derivation(d) if d.name == "tool"))
                );
                assert!(matches!(&sym.fragments[1], SymbolicFragment::Text(text) if text == "/bin/tool --flag"));
            }
            StringOrSymbolic::Plain(other) => panic!("expected symbolic string, got plain: {other}"),
        }
    }

    #[test]
    fn symbolic_string_rejects_wrong_tag() {
        let json = r#"{ "tag": "Other", "prefix": "drv", "fragments": ["hi"] }"#;
        let err = serde_json::from_str::<StringOrSymbolic>(json).unwrap_err().to_string();
        assert!(err.contains("SymbolicString"), "unexpected error: {err}");
    }

    #[test]
    fn symbolic_string_rejects_fragments_above_limit() {
        let fragments = vec!["x"; MAX_SYMBOLIC_FRAGMENTS + 1];
        let json = serde_json::json!({
            "tag": "SymbolicString",
            "prefix": "drv",
            "fragments": fragments,
        });
        let err = serde_json::from_value::<StringOrSymbolic>(json).unwrap_err().to_string();
        assert!(err.contains("exceeds limit"), "unexpected error: {err}");
    }
}
