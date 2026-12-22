//! Schema-agnostic JSON Schema 2020-12 attribute validator for ProseMirror nodes and marks.
//!
//! Compiles exported JSON Schema objects (such as those produced by ArkType's `.toJsonSchema()`)
//! once at schema load time and validates node/mark attributes at both edit time and atomic
//! replay time without running JavaScript.

mod validate;

use std::fmt;

use regress::{Flags, Regex};
use rustc_hash::FxHashMap;
use tarnish::js::stack;
use tarnish::{Error, Result, Value};

const ALLOWED_KEYWORDS: &[&str] = &[
    "type",
    "enum",
    "const",
    "anyOf",
    "oneOf",
    "allOf",
    "not",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
    "pattern",
    // Pure metadata / annotations.
    "$schema",
    "title",
    "description",
    "$comment",
    "default",
    "examples",
    "x-error-message",
];

/// Error returned when a node or mark attribute value violates its compiled JSON Schema.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationError {
    message: String,
}

impl ValidationError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// The human-readable validation failure description.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ValidationError {}

/// Whether a validated schema entry belongs to a ProseMirror node type or mark type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TypeKind {
    Node,
    Mark,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum JsonType {
    String,
    Number,
    Integer,
    Boolean,
    Null,
    Object,
    Array,
}

impl JsonType {
    fn from_name(name: &str) -> Result<Self> {
        match name {
            "string" => Ok(Self::String),
            "number" => Ok(Self::Number),
            "integer" => Ok(Self::Integer),
            "boolean" => Ok(Self::Boolean),
            "null" => Ok(Self::Null),
            "object" => Ok(Self::Object),
            "array" => Ok(Self::Array),
            other => Err(Error::Type(format!(
                "unsupported JSON Schema type: {other}"
            ))),
        }
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Number => "number",
            Self::Integer => "integer",
            Self::Boolean => "boolean",
            Self::Null => "null",
            Self::Object => "object",
            Self::Array => "array",
        }
    }

    fn of_value(value: &Value) -> Self {
        match value {
            Value::String(_) => Self::String,
            Value::Bool(_) => Self::Boolean,
            Value::Null => Self::Null,
            Value::Object(_) => Self::Object,
            Value::Array(_) => Self::Array,
            Value::Number(num) => {
                let f = num.as_f64();
                if f.is_finite() && f.fract() == 0.0 {
                    Self::Integer
                } else {
                    Self::Number
                }
            }
        }
    }

    pub(super) fn matches(self, value: &Value) -> bool {
        match (self, value) {
            (Self::String, Value::String(_)) => true,
            (Self::Boolean, Value::Bool(_)) => true,
            (Self::Null, Value::Null) => true,
            (Self::Object, Value::Object(_)) => true,
            (Self::Array, Value::Array(_)) => true,
            (Self::Number, Value::Number(num)) => num.as_f64().is_finite(),
            (Self::Integer, Value::Number(num)) => {
                let float = num.as_f64();
                float.is_finite() && float.fract() == 0.0
            }
            _ => false,
        }
    }

    pub(super) fn matches_object(self) -> bool {
        matches!(self, Self::Object)
    }
}

#[derive(Clone, Default)]
pub(super) enum AdditionalProperties {
    #[default]
    Allow,
    Deny,
    Schema(Box<CompiledSchema>),
}

impl fmt::Debug for AdditionalProperties {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Allow => f.write_str("Allow"),
            Self::Deny => f.write_str("Deny"),
            Self::Schema(schema) => f.debug_tuple("Schema").field(schema).finish(),
        }
    }
}

#[derive(Clone)]
pub(super) struct CompiledPattern {
    pub(super) source: Box<str>,
    pub(super) regex: Regex,
}

impl fmt::Debug for CompiledPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledPattern")
            .field("source", &self.source)
            .finish()
    }
}

/// A compiled JSON Schema node ready for fast repeated validation.
#[derive(Clone, Debug, Default)]
pub struct CompiledSchema {
    pub(super) types: Box<[JsonType]>,
    pub(super) enum_values: Option<Box<[Value]>>,
    pub(super) const_value: Option<Value>,
    pub(super) any_of: Option<Box<[CompiledSchema]>>,
    pub(super) one_of: Option<Box<[CompiledSchema]>>,
    pub(super) all_of: Option<Box<[CompiledSchema]>>,
    pub(super) not: Option<Box<CompiledSchema>>,
    pub(super) properties: Option<FxHashMap<String, CompiledSchema>>,
    pub(super) required: Box<[Box<str>]>,
    pub(super) additional_properties: AdditionalProperties,
    pub(super) items: Option<Box<CompiledSchema>>,
    pub(super) minimum: Option<f64>,
    pub(super) maximum: Option<f64>,
    pub(super) exclusive_minimum: Option<f64>,
    pub(super) exclusive_maximum: Option<f64>,
    pub(super) multiple_of: Option<f64>,
    pub(super) min_length: Option<usize>,
    pub(super) max_length: Option<usize>,
    pub(super) min_items: Option<usize>,
    pub(super) max_items: Option<usize>,
    pub(super) pattern: Option<CompiledPattern>,
    pub(super) error_message: Option<Box<str>>,
    pub(super) default_value: Option<Value>,
}

#[derive(Default)]
struct TypeSummary {
    has_string: bool,
    has_non_string_value: bool,
    unconstrained: bool,
}

impl TypeSummary {
    fn merge(&mut self, other: Self) {
        self.has_string |= other.has_string;
        self.has_non_string_value |= other.has_non_string_value;
        self.unconstrained |= other.unconstrained;
    }

    fn record_type(&mut self, kind: JsonType) {
        match kind {
            JsonType::String => self.has_string = true,
            JsonType::Null => {}
            JsonType::Number
            | JsonType::Integer
            | JsonType::Boolean
            | JsonType::Object
            | JsonType::Array => self.has_non_string_value = true,
        }
    }
}

impl CompiledSchema {
    /// Compile a JSON Schema value (object or boolean). Fails closed on unsupported keywords or
    /// mistyped constraints.
    pub fn compile(value: &Value) -> Result<Self> {
        stack::grow(|| Self::compile_inner(value))
    }

    fn compile_inner(value: &Value) -> Result<Self> {
        if let Some(allowed) = value.as_bool() {
            return Ok(Self {
                not: if allowed {
                    None
                } else {
                    Some(Box::new(Self::default()))
                },
                ..Self::default()
            });
        }

        let obj = value
            .as_object()
            .ok_or_else(|| Error::Type("JSON Schema must be an object or boolean".into()))?;

        for key in obj.keys() {
            if !ALLOWED_KEYWORDS.contains(&key.as_str()) {
                return Err(Error::Syntax(format!(
                    "unsupported JSON Schema keyword: {key:?}"
                )));
            }
        }

        let mut types = Vec::new();
        if let Some(type_val) = obj.get("type") {
            if let Some(name) = type_val.as_str() {
                types.push(JsonType::from_name(name)?);
            } else if let Some(list) = type_val.as_array() {
                if list.is_empty() {
                    return Err(Error::Type(
                        "JSON Schema \"type\" array cannot be empty".into(),
                    ));
                }
                for item in list {
                    let name = item.as_str().ok_or_else(|| {
                        Error::Type("JSON Schema type list entries must be strings".into())
                    })?;
                    types.push(JsonType::from_name(name)?);
                }
            } else {
                return Err(Error::Type(
                    "JSON Schema \"type\" must be a string or array of strings".into(),
                ));
            }
        }

        let enum_values = match obj.get("enum") {
            None => None,
            Some(val) => {
                let arr = val
                    .as_array()
                    .ok_or_else(|| Error::Type("JSON Schema \"enum\" must be an array".into()))?;
                Some(arr.clone().into_boxed_slice())
            }
        };
        let const_value = obj.get("const").cloned();
        let any_of = compile_subschema_list("anyOf", obj.get("anyOf"))?;
        let one_of = compile_subschema_list("oneOf", obj.get("oneOf"))?;
        let all_of = compile_subschema_list("allOf", obj.get("allOf"))?;
        let not = match obj.get("not") {
            Some(sub) => Some(Box::new(Self::compile(sub)?)),
            None => None,
        };

        let properties = match obj.get("properties") {
            None => None,
            Some(val) => {
                let props = val.as_object().ok_or_else(|| {
                    Error::Type("JSON Schema \"properties\" must be an object".into())
                })?;
                let mut map = FxHashMap::with_capacity_and_hasher(props.len(), Default::default());
                for (key, sub) in props {
                    map.insert(key.to_string(), Self::compile(sub)?);
                }
                Some(map)
            }
        };

        let required = match obj.get("required") {
            None => Box::new([]) as Box<[Box<str>]>,
            Some(val) => {
                let list = val.as_array().ok_or_else(|| {
                    Error::Type("JSON Schema \"required\" must be an array of strings".into())
                })?;
                let mut out = Vec::with_capacity(list.len());
                for item in list {
                    let name = item.as_str().ok_or_else(|| {
                        Error::Type("JSON Schema \"required\" entries must be strings".into())
                    })?;
                    out.push(name.into());
                }
                out.into_boxed_slice()
            }
        };

        let additional_properties = match obj.get("additionalProperties") {
            None | Some(Value::Bool(true)) => AdditionalProperties::Allow,
            Some(Value::Bool(false)) => AdditionalProperties::Deny,
            Some(sub) => AdditionalProperties::Schema(Box::new(Self::compile(sub)?)),
        };

        let items = match obj.get("items") {
            Some(sub) => Some(Box::new(Self::compile(sub)?)),
            None => None,
        };

        let pattern = match obj.get("pattern") {
            None => None,
            Some(val) => {
                let source = val.as_str().ok_or_else(|| {
                    Error::Type("JSON Schema \"pattern\" must be a string".into())
                })?;
                let flags = Flags {
                    unicode: true,
                    ..Flags::default()
                };
                let regex = Regex::with_flags(source, flags).map_err(|err| {
                    Error::Syntax(format!("invalid JSON Schema pattern {source:?}: {err}"))
                })?;
                Some(CompiledPattern {
                    source: source.into(),
                    regex,
                })
            }
        };

        let multiple_of = parse_optional_f64("multipleOf", obj.get("multipleOf"))?;
        if let Some(divisor) = multiple_of
            && divisor <= 0.0
        {
            return Err(Error::Range(
                "JSON Schema \"multipleOf\" must be strictly positive".into(),
            ));
        }

        let error_message = match obj.get("x-error-message") {
            None => None,
            Some(val) => Some(
                val.as_str()
                    .ok_or_else(|| {
                        Error::Type("JSON Schema \"x-error-message\" must be a string".into())
                    })?
                    .into(),
            ),
        };

        Ok(Self {
            types: types.into_boxed_slice(),
            enum_values,
            const_value,
            any_of,
            one_of,
            all_of,
            not,
            properties,
            required,
            additional_properties,
            items,
            minimum: parse_optional_f64("minimum", obj.get("minimum"))?,
            maximum: parse_optional_f64("maximum", obj.get("maximum"))?,
            exclusive_minimum: parse_optional_f64("exclusiveMinimum", obj.get("exclusiveMinimum"))?,
            exclusive_maximum: parse_optional_f64("exclusiveMaximum", obj.get("exclusiveMaximum"))?,
            multiple_of,
            min_length: parse_optional_usize("minLength", obj.get("minLength"))?,
            max_length: parse_optional_usize("maxLength", obj.get("maxLength"))?,
            min_items: parse_optional_usize("minItems", obj.get("minItems"))?,
            max_items: parse_optional_usize("maxItems", obj.get("maxItems"))?,
            pattern,
            error_message,
            default_value: obj.get("default").cloned(),
        })
    }

    /// Whether this schema only allows strings (and optionally `null`), with no numeric, boolean,
    /// array, or object variants. Used to decode XML attributes verbatim without JSON-guessing.
    #[must_use]
    pub fn is_string_only(&self) -> bool {
        let summary = self.summarize_types();
        summary.has_string && !summary.has_non_string_value && !summary.unconstrained
    }

    fn summarize_types(&self) -> TypeSummary {
        stack::grow(|| {
            let mut summary = TypeSummary::default();
            if !self.types.is_empty() {
                for &kind in &self.types {
                    summary.record_type(kind);
                }
                return summary;
            }
            if let Some(const_val) = &self.const_value {
                summary.record_type(JsonType::of_value(const_val));
                return summary;
            }
            if let Some(enum_vals) = &self.enum_values {
                for val in enum_vals {
                    summary.record_type(JsonType::of_value(val));
                }
                return summary;
            }
            if let Some(branches) = self.any_of.as_deref().or(self.one_of.as_deref()) {
                for branch in branches {
                    summary.merge(branch.summarize_types());
                }
                return summary;
            }
            if let Some(branches) = &self.all_of {
                for branch in branches {
                    let sub = branch.summarize_types();
                    if sub.has_string || sub.has_non_string_value {
                        return sub;
                    }
                }
            }
            summary.unconstrained = true;
            summary
        })
    }
}

/// Per-node and per-mark compiled JSON Schemas for attribute validation.
#[derive(Clone, Debug, Default)]
pub struct AttrSchemas {
    nodes: FxHashMap<String, CompiledSchema>,
    marks: FxHashMap<String, CompiledSchema>,
}

impl AttrSchemas {
    /// Compile an `attrSchemas` JSON value shaped as `{ "nodes": { ... }, "marks": { ... } }`.
    pub fn from_json(value: Option<&Value>) -> Result<Self> {
        let Some(val) = value else {
            return Ok(Self::default());
        };
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Type("attrSchemas must be an object".into()))?;
        let nodes = compile_schema_map("nodes", obj.get("nodes"))?;
        let marks = compile_schema_map("marks", obj.get("marks"))?;
        Ok(Self { nodes, marks })
    }

    /// Whether no node or mark schemas are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty() && self.marks.is_empty()
    }

    /// Look up the compiled attribute schema for a node or mark type, if declared.
    #[must_use]
    pub fn get(&self, kind: TypeKind, name: &str) -> Option<&CompiledSchema> {
        match kind {
            TypeKind::Node => self.nodes.get(name),
            TypeKind::Mark => self.marks.get(name),
        }
    }

    /// Whether attribute `attr_name` on `(kind, type_name)` has a compiled schema that only allows
    /// strings (and optionally `null`), so XML attribute values should be decoded verbatim.
    #[must_use]
    pub fn is_string_only_attr(&self, kind: TypeKind, type_name: &str, attr_name: &str) -> bool {
        self.get(kind, type_name)
            .and_then(|schema| schema.properties.as_ref())
            .and_then(|props| props.get(attr_name))
            .is_some_and(CompiledSchema::is_string_only)
    }
}

fn compile_schema_map(
    field: &str,
    value: Option<&Value>,
) -> Result<FxHashMap<String, CompiledSchema>> {
    let Some(val) = value else {
        return Ok(FxHashMap::default());
    };
    let obj = val
        .as_object()
        .ok_or_else(|| Error::Type(format!("attrSchemas.{field} must be an object")))?;
    let mut out = FxHashMap::with_capacity_and_hasher(obj.len(), Default::default());
    for (name, schema_val) in obj {
        out.insert(name.to_string(), CompiledSchema::compile(schema_val)?);
    }
    Ok(out)
}

fn compile_subschema_list(
    keyword: &str,
    value: Option<&Value>,
) -> Result<Option<Box<[CompiledSchema]>>> {
    let Some(val) = value else {
        return Ok(None);
    };
    let list = val
        .as_array()
        .ok_or_else(|| Error::Type(format!("JSON Schema \"{keyword}\" must be an array")))?;
    let mut compiled = Vec::with_capacity(list.len());
    for item in list {
        compiled.push(CompiledSchema::compile(item)?);
    }
    Ok(Some(compiled.into_boxed_slice()))
}

fn parse_optional_f64(keyword: &str, value: Option<&Value>) -> Result<Option<f64>> {
    let Some(val) = value else {
        return Ok(None);
    };
    let float = val
        .as_f64()
        .ok_or_else(|| Error::Type(format!("JSON Schema \"{keyword}\" must be a number")))?;
    if !float.is_finite() {
        return Err(Error::Range(format!(
            "JSON Schema \"{keyword}\" must be finite"
        )));
    }
    Ok(Some(float))
}

fn parse_optional_usize(keyword: &str, value: Option<&Value>) -> Result<Option<usize>> {
    let Some(val) = value else {
        return Ok(None);
    };
    let float = val.as_f64().ok_or_else(|| {
        Error::Type(format!(
            "JSON Schema \"{keyword}\" must be a non-negative integer"
        ))
    })?;
    if !float.is_finite() || float < 0.0 || float.fract() != 0.0 || float >= (usize::MAX as f64) {
        return Err(Error::Range(format!(
            "JSON Schema \"{keyword}\" must be a non-negative integer"
        )));
    }
    Ok(Some(float as usize))
}
