//! Schema-agnostic JSON Schema 2020-12 attribute validator for ProseMirror nodes and marks.
//!
//! Compiles exported JSON Schema objects (such as those produced by ArkType's `.toJsonSchema()`)
//! once at schema load time and validates node/mark attributes at both edit time and atomic
//! replay time without running JavaScript.

use std::fmt;

use regress::Regex;
use rustc_hash::FxHashMap;
use tarnish::js::stack;
use tarnish::{Error, Result, Value, json};

/// Whether a validated schema entry belongs to a ProseMirror node type or mark type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeKind {
    Node,
    Mark,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JsonType {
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

    fn matches(self, value: &Value) -> bool {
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
}

enum AdditionalProperties {
    Allow,
    Deny,
    Schema(Box<CompiledSchema>),
}

struct CompiledPattern {
    source: String,
    regex: Regex,
}

impl fmt::Debug for CompiledPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledPattern")
            .field("source", &self.source)
            .finish()
    }
}

/// A compiled JSON Schema node ready for fast repeated validation.
#[derive(Debug)]
pub struct CompiledSchema {
    types: Vec<JsonType>,
    enum_values: Option<Vec<Value>>,
    const_value: Option<Value>,
    any_of: Option<Vec<CompiledSchema>>,
    one_of: Option<Vec<CompiledSchema>>,
    all_of: Option<Vec<CompiledSchema>>,
    not: Option<Box<CompiledSchema>>,
    properties: Option<FxHashMap<String, CompiledSchema>>,
    required: Vec<String>,
    additional_properties: AdditionalProperties,
    items: Option<Box<CompiledSchema>>,
    minimum: Option<f64>,
    maximum: Option<f64>,
    exclusive_minimum: Option<f64>,
    exclusive_maximum: Option<f64>,
    multiple_of: Option<f64>,
    min_length: Option<usize>,
    max_length: Option<usize>,
    min_items: Option<usize>,
    max_items: Option<usize>,
    pattern: Option<CompiledPattern>,
    error_message: Option<String>,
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

impl CompiledSchema {
    /// Compile a JSON Schema value (object or boolean).
    pub fn compile(value: &Value) -> Result<Self> {
        stack::grow(|| Self::compile_inner(value))
    }

    fn compile_inner(value: &Value) -> Result<Self> {
        if let Some(allowed) = value.as_bool() {
            return Ok(Self {
                types: Vec::new(),
                enum_values: None,
                const_value: None,
                any_of: None,
                one_of: None,
                all_of: None,
                not: if allowed {
                    None
                } else {
                    Some(Box::new(Self::always_true()))
                },
                properties: None,
                required: Vec::new(),
                additional_properties: AdditionalProperties::Allow,
                items: None,
                minimum: None,
                maximum: None,
                exclusive_minimum: None,
                exclusive_maximum: None,
                multiple_of: None,
                min_length: None,
                max_length: None,
                min_items: None,
                max_items: None,
                pattern: None,
                error_message: None,
            });
        }

        let obj = value
            .as_object()
            .ok_or_else(|| Error::Type("JSON Schema must be an object or boolean".into()))?;

        let mut types = Vec::new();
        if let Some(type_val) = obj.get("type") {
            if let Some(name) = type_val.as_str() {
                types.push(JsonType::from_name(name)?);
            } else if let Some(list) = type_val.as_array() {
                for item in list {
                    let name = item.as_str().ok_or_else(|| {
                        Error::Type("JSON Schema type list entries must be strings".into())
                    })?;
                    types.push(JsonType::from_name(name)?);
                }
            }
        }

        let enum_values = obj.get("enum").and_then(Value::as_array).cloned();
        let const_value = obj.get("const").cloned();
        let any_of = compile_subschema_list(obj.get("anyOf"))?;
        let one_of = compile_subschema_list(obj.get("oneOf"))?;
        let all_of = compile_subschema_list(obj.get("allOf"))?;
        let not = match obj.get("not") {
            Some(sub) => Some(Box::new(Self::compile(sub)?)),
            None => None,
        };

        let properties = match obj.get("properties").and_then(Value::as_object) {
            Some(props) => {
                let mut map = FxHashMap::with_capacity_and_hasher(props.len(), Default::default());
                for (key, sub) in props {
                    map.insert(key.to_string(), Self::compile(sub)?);
                }
                Some(map)
            }
            None => None,
        };

        let required = obj
            .get("required")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        let additional_properties = match obj.get("additionalProperties") {
            None | Some(Value::Bool(true)) => AdditionalProperties::Allow,
            Some(Value::Bool(false)) => AdditionalProperties::Deny,
            Some(sub) => AdditionalProperties::Schema(Box::new(Self::compile(sub)?)),
        };

        let items = match obj.get("items") {
            Some(sub) => Some(Box::new(Self::compile(sub)?)),
            None => None,
        };

        let pattern = match obj.get("pattern").and_then(Value::as_str) {
            Some(source) => {
                let regex = Regex::new(source).map_err(|err| {
                    Error::Syntax(format!("invalid JSON Schema pattern {source:?}: {err}"))
                })?;
                Some(CompiledPattern {
                    source: source.to_owned(),
                    regex,
                })
            }
            None => None,
        };

        Ok(Self {
            types,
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
            minimum: obj.get("minimum").and_then(Value::as_f64),
            maximum: obj.get("maximum").and_then(Value::as_f64),
            exclusive_minimum: obj.get("exclusiveMinimum").and_then(Value::as_f64),
            exclusive_maximum: obj.get("exclusiveMaximum").and_then(Value::as_f64),
            multiple_of: obj.get("multipleOf").and_then(Value::as_f64),
            min_length: parse_non_negative_usize(obj.get("minLength")),
            max_length: parse_non_negative_usize(obj.get("maxLength")),
            min_items: parse_non_negative_usize(obj.get("minItems")),
            max_items: parse_non_negative_usize(obj.get("maxItems")),
            pattern,
            error_message: obj
                .get("x-error-message")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    fn always_true() -> Self {
        Self {
            types: Vec::new(),
            enum_values: None,
            const_value: None,
            any_of: None,
            one_of: None,
            all_of: None,
            not: None,
            properties: None,
            required: Vec::new(),
            additional_properties: AdditionalProperties::Allow,
            items: None,
            minimum: None,
            maximum: None,
            exclusive_minimum: None,
            exclusive_maximum: None,
            multiple_of: None,
            min_length: None,
            max_length: None,
            min_items: None,
            max_items: None,
            pattern: None,
            error_message: None,
        }
    }

    /// Validate `value` against this schema, returning a concise error description on failure.
    pub fn validate(&self, value: &Value, path: &str) -> std::result::Result<(), String> {
        stack::grow(|| self.validate_inner(value, path))
    }

    fn fail(&self, path: &str, default_message: String) -> String {
        if let Some(custom) = &self.error_message {
            if path.is_empty() {
                custom.clone()
            } else {
                format!("{path} {custom}")
            }
        } else {
            default_message
        }
    }

    fn validate_inner(&self, value: &Value, path: &str) -> std::result::Result<(), String> {
        if !self.types.is_empty() && !self.types.iter().any(|kind| kind.matches(value)) {
            return Err(self.fail(
                path,
                format!(
                    "{}has invalid type (expected {:?})",
                    prefix_path(path),
                    self.types
                ),
            ));
        }

        if let Some(const_val) = &self.const_value
            && value != const_val
        {
            return Err(self.fail(
                path,
                format!(
                    "{}must equal {}",
                    prefix_path(path),
                    json::to_string(const_val)
                ),
            ));
        }

        if let Some(allowed) = &self.enum_values
            && !allowed.iter().any(|candidate| candidate == value)
        {
            return Err(self.fail(
                path,
                format!("{}is not an allowed enum value", prefix_path(path)),
            ));
        }

        if let Some(branches) = &self.any_of
            && !branches
                .iter()
                .any(|branch| branch.validate(value, path).is_ok())
        {
            return Err(self.fail(
                path,
                format!("{}does not match any allowed schema", prefix_path(path)),
            ));
        }

        if let Some(branches) = &self.one_of {
            let matches = branches
                .iter()
                .filter(|branch| branch.validate(value, path).is_ok())
                .count();
            if matches != 1 {
                return Err(self.fail(
                    path,
                    format!(
                        "{}must match exactly one schema (matched {matches})",
                        prefix_path(path)
                    ),
                ));
            }
        }

        if let Some(branches) = &self.all_of {
            for branch in branches {
                branch.validate(value, path)?;
            }
        }

        if let Some(forbidden) = &self.not
            && forbidden.validate(value, path).is_ok()
        {
            return Err(self.fail(
                path,
                format!("{}matched disallowed schema", prefix_path(path)),
            ));
        }

        match value {
            Value::Number(num) => {
                let n = num.as_f64();
                if let Some(min) = self.minimum
                    && n < min
                {
                    return Err(self.fail(path, format!("{}must be >= {min}", prefix_path(path))));
                }
                if let Some(max) = self.maximum
                    && n > max
                {
                    return Err(self.fail(path, format!("{}must be <= {max}", prefix_path(path))));
                }
                if let Some(min) = self.exclusive_minimum
                    && n <= min
                {
                    return Err(self.fail(path, format!("{}must be > {min}", prefix_path(path))));
                }
                if let Some(max) = self.exclusive_maximum
                    && n >= max
                {
                    return Err(self.fail(path, format!("{}must be < {max}", prefix_path(path))));
                }
                if let Some(divisor) = self.multiple_of
                    && divisor != 0.0
                    && (n / divisor).fract() != 0.0
                {
                    return Err(self.fail(
                        path,
                        format!("{}must be a multiple of {divisor}", prefix_path(path)),
                    ));
                }
            }
            Value::String(text) => {
                if self.min_length.is_some() || self.max_length.is_some() {
                    let count = text.chars().count();
                    if let Some(min) = self.min_length
                        && count < min
                    {
                        return Err(self.fail(
                            path,
                            format!("{}must have at least {min} characters", prefix_path(path)),
                        ));
                    }
                    if let Some(max) = self.max_length
                        && count > max
                    {
                        return Err(self.fail(
                            path,
                            format!("{}must have at most {max} characters", prefix_path(path)),
                        ));
                    }
                }
                if let Some(pattern) = &self.pattern
                    && pattern.regex.find(text).is_none()
                {
                    return Err(self.fail(
                        path,
                        format!(
                            "{}does not match required pattern {:?}",
                            prefix_path(path),
                            pattern.source
                        ),
                    ));
                }
            }
            Value::Array(items) => {
                if let Some(min) = self.min_items
                    && items.len() < min
                {
                    return Err(self.fail(
                        path,
                        format!("{}must have at least {min} items", prefix_path(path)),
                    ));
                }
                if let Some(max) = self.max_items
                    && items.len() > max
                {
                    return Err(self.fail(
                        path,
                        format!("{}must have at most {max} items", prefix_path(path)),
                    ));
                }
                if let Some(item_schema) = &self.items {
                    for (index, item) in items.iter().enumerate() {
                        let child_path = if path.is_empty() {
                            format!("[{index}]")
                        } else {
                            format!("{path}[{index}]")
                        };
                        item_schema.validate(item, &child_path)?;
                    }
                }
            }
            Value::Object(map) => {
                for req in &self.required {
                    if !map.contains_key(req.as_str()) {
                        return Err(self.fail(
                            path,
                            format!("{}missing required property \"{req}\"", prefix_path(path)),
                        ));
                    }
                }
                for (key, val) in map {
                    let child_path = if path.is_empty() {
                        key.to_string()
                    } else {
                        format!("{path}.{key}")
                    };
                    if let Some(prop_schema) = self
                        .properties
                        .as_ref()
                        .and_then(|props| props.get(key.as_str()))
                    {
                        prop_schema.validate(val, &child_path)?;
                    } else {
                        match &self.additional_properties {
                            AdditionalProperties::Allow => {}
                            AdditionalProperties::Deny => {
                                return Err(self.fail(
                                    &child_path,
                                    format!("unexpected property \"{child_path}\""),
                                ));
                            }
                            AdditionalProperties::Schema(extra_schema) => {
                                extra_schema.validate(val, &child_path)?;
                            }
                        }
                    }
                }
            }
            Value::Null | Value::Bool(_) => {}
        }

        Ok(())
    }
}

/// Per-node and per-mark compiled JSON Schemas for attribute validation.
#[derive(Debug, Default)]
pub struct AttrSchemas {
    nodes: FxHashMap<String, CompiledSchema>,
    marks: FxHashMap<String, CompiledSchema>,
}

impl AttrSchemas {
    /// Compile an `attrSchemas` JSON value shaped as `{ "nodes": { ... }, "marks": { ... } }`.
    pub fn from_json(value: Option<&Value>) -> Result<Self> {
        let Some(obj) = value.and_then(Value::as_object) else {
            return Ok(Self::default());
        };
        let nodes = compile_schema_map(obj.get("nodes"))?;
        let marks = compile_schema_map(obj.get("marks"))?;
        Ok(Self { nodes, marks })
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty() && self.marks.is_empty()
    }

    #[must_use]
    pub fn get(&self, kind: TypeKind, name: &str) -> Option<&CompiledSchema> {
        match kind {
            TypeKind::Node => self.nodes.get(name),
            TypeKind::Mark => self.marks.get(name),
        }
    }

    /// Validate a `json::Map` of attributes against the schema for `(kind, name)`, if declared.
    pub fn validate_map(
        &self,
        kind: TypeKind,
        name: &str,
        attrs: &json::Map,
    ) -> std::result::Result<(), String> {
        let Some(schema) = self.get(kind, name) else {
            return Ok(());
        };
        let value = Value::Object(attrs.clone());
        schema
            .validate(&value, "")
            .map_err(|reason| format!("{name}: {reason}"))
    }

    /// Validate a `tarnish::Attrs` view against the schema for `(kind, name)`, if declared.
    pub fn validate_attrs(
        &self,
        kind: TypeKind,
        name: &str,
        attrs: &tarnish::Attrs<'_>,
    ) -> std::result::Result<(), String> {
        let Some(schema) = self.get(kind, name) else {
            return Ok(());
        };
        let value = Value::Object(attrs.to_map());
        schema
            .validate(&value, "")
            .map_err(|reason| format!("{name}: {reason}"))
    }
}

fn compile_schema_map(value: Option<&Value>) -> Result<FxHashMap<String, CompiledSchema>> {
    let Some(obj) = value.and_then(Value::as_object) else {
        return Ok(FxHashMap::default());
    };
    let mut out = FxHashMap::with_capacity_and_hasher(obj.len(), Default::default());
    for (name, schema_val) in obj {
        out.insert(name.to_string(), CompiledSchema::compile(schema_val)?);
    }
    Ok(out)
}

fn compile_subschema_list(value: Option<&Value>) -> Result<Option<Vec<CompiledSchema>>> {
    let Some(list) = value.and_then(Value::as_array) else {
        return Ok(None);
    };
    let mut compiled = Vec::with_capacity(list.len());
    for item in list {
        compiled.push(CompiledSchema::compile(item)?);
    }
    Ok(Some(compiled))
}

fn parse_non_negative_usize(value: Option<&Value>) -> Option<usize> {
    let float = value.and_then(Value::as_f64)?;
    if !float.is_finite() || float < 0.0 || float.fract() != 0.0 || float > (usize::MAX as f64) {
        return None;
    }
    Some(float as usize)
}

fn prefix_path(path: &str) -> String {
    if path.is_empty() {
        String::new()
    } else {
        format!("{path} ")
    }
}

#[cfg(test)]
mod tests {
    use tarnish::json;

    use super::{AttrSchemas, TypeKind};

    #[test]
    fn validates_heading_level_and_javascript_url_not_pattern() {
        let schemas = AttrSchemas::from_json(Some(&json::json!({
            "nodes": {
                "heading": {
                    "type": "object",
                    "properties": {
                        "level": { "type": "number", "enum": [1, 2, 3, 4] }
                    },
                    "required": ["level"]
                },
                "linkInline": {
                    "type": "object",
                    "properties": {
                        "url": {
                            "type": "string",
                            "not": {
                                "pattern": "^[\\u0000-\\u0020]*[jJ][\\t\\n\\r]*[aA][\\t\\n\\r]*[vV][\\t\\n\\r]*[aA][\\t\\n\\r]*[sS][\\t\\n\\r]*[cC][\\t\\n\\r]*[rR][\\t\\n\\r]*[iI][\\t\\n\\r]*[pP][\\t\\n\\r]*[tT][\\t\\n\\r]*:"
                            },
                            "x-error-message": "must not be a javascript: URL"
                        }
                    },
                    "required": ["url"]
                }
            },
            "marks": {
                "highlight": {
                    "type": "object",
                    "properties": {
                        "color": { "anyOf": [{ "type": "string" }, { "type": "null" }] }
                    },
                    "required": ["color"]
                }
            }
        })))
        .expect("compiles valid JSON Schemas");

        let ok_heading = json::json!({ "level": 2 })
            .as_object()
            .expect("map")
            .clone();
        assert!(
            schemas
                .validate_map(TypeKind::Node, "heading", &ok_heading)
                .is_ok()
        );

        let bad_heading = json::json!({ "level": 9 })
            .as_object()
            .expect("map")
            .clone();
        assert!(
            schemas
                .validate_map(TypeKind::Node, "heading", &bad_heading)
                .is_err()
        );

        for bad_url in [
            "javascript:alert(1)",
            "  \tJaVa\nScRiPt:alert(1)",
            "\u{0001}javascript:void(0)",
        ] {
            let map = json::json!({ "url": bad_url })
                .as_object()
                .expect("map")
                .clone();
            let err = schemas
                .validate_map(TypeKind::Node, "linkInline", &map)
                .expect_err("must reject javascript: URL");
            assert!(err.contains("must not be a javascript: URL"), "got: {err}");
        }

        for ok_url in [
            "https://example.com",
            "mailto:a@b.com",
            "/relative/path",
            "j avascript:x",
        ] {
            let map = json::json!({ "url": ok_url })
                .as_object()
                .expect("map")
                .clone();
            assert!(
                schemas
                    .validate_map(TypeKind::Node, "linkInline", &map)
                    .is_ok(),
                "should allow {ok_url}"
            );
        }

        let bad_mark = json::json!({ "color": 42 })
            .as_object()
            .expect("map")
            .clone();
        assert!(
            schemas
                .validate_map(TypeKind::Mark, "highlight", &bad_mark)
                .is_err()
        );
    }
}
