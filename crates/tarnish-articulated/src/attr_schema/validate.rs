//! Runtime validation for compiled JSON Schemas.

use tarnish::js::stack;
use tarnish::{Value, json};

use super::{AdditionalProperties, AttrSchemas, CompiledSchema, TypeKind, ValidationError};

const MULTIPLE_OF_EPSILON: f64 = 1e-9;

impl CompiledSchema {
    /// Validate `value` against this schema, returning a structured [`ValidationError`] on failure.
    pub fn validate(&self, value: &Value, path: &str) -> std::result::Result<(), ValidationError> {
        stack::grow(|| self.validate_inner(value, path))
    }

    /// Validate an object attribute map directly without cloning it into a [`Value::Object`].
    pub fn validate_object_map(
        &self,
        map: &json::Map,
        path: &str,
    ) -> std::result::Result<(), ValidationError> {
        stack::grow(|| self.validate_object_inner(map, path))
    }

    fn fail(&self, path: &str, default_message: String) -> ValidationError {
        if let Some(custom) = &self.error_message {
            if path.is_empty() {
                ValidationError::new(custom.as_ref())
            } else {
                ValidationError::new(format!("{path} {custom}"))
            }
        } else {
            ValidationError::new(default_message)
        }
    }

    fn format_expected_types(&self) -> String {
        self.types
            .iter()
            .map(|t| t.as_str())
            .collect::<Vec<_>>()
            .join(" | ")
    }

    fn validate_object_inner(
        &self,
        map: &json::Map,
        path: &str,
    ) -> std::result::Result<(), ValidationError> {
        if !self.types.is_empty() && !self.types.iter().any(|kind| kind.matches_object()) {
            return Err(self.fail(
                path,
                format!(
                    "{}has invalid type (expected {})",
                    prefix_path(path),
                    self.format_expected_types()
                ),
            ));
        }

        // Fall back to Value::Object only when whole-object combinators/const/enum are present.
        if self.const_value.is_some()
            || self.enum_values.is_some()
            || self.any_of.is_some()
            || self.one_of.is_some()
            || self.all_of.is_some()
            || self.not.is_some()
        {
            let value = Value::Object(map.clone());
            return self.validate_inner(&value, path);
        }

        self.validate_object_properties(map, path)
    }

    fn validate_object_properties(
        &self,
        map: &json::Map,
        path: &str,
    ) -> std::result::Result<(), ValidationError> {
        for req in &self.required {
            if !map.contains_key(req.as_ref()) {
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
                        return Err(
                            self.fail(&child_path, format!("unexpected property \"{child_path}\""))
                        );
                    }
                    AdditionalProperties::Schema(extra_schema) => {
                        extra_schema.validate(val, &child_path)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_inner(
        &self,
        value: &Value,
        path: &str,
    ) -> std::result::Result<(), ValidationError> {
        if !self.types.is_empty() && !self.types.iter().any(|kind| kind.matches(value)) {
            return Err(self.fail(
                path,
                format!(
                    "{}has invalid type (expected {})",
                    prefix_path(path),
                    self.format_expected_types()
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
            Value::Number(num) => self.validate_number(num.as_f64(), path)?,
            Value::String(text) => self.validate_string(text, path)?,
            Value::Array(items) => self.validate_array(items, path)?,
            Value::Object(map) => self.validate_object_properties(map, path)?,
            Value::Null | Value::Bool(_) => {}
        }

        Ok(())
    }

    fn validate_number(&self, n: f64, path: &str) -> std::result::Result<(), ValidationError> {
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
            && !is_multiple_of(n, divisor)
        {
            return Err(self.fail(
                path,
                format!("{}must be a multiple of {divisor}", prefix_path(path)),
            ));
        }
        Ok(())
    }

    fn validate_string(&self, text: &str, path: &str) -> std::result::Result<(), ValidationError> {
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
        Ok(())
    }

    fn validate_array(
        &self,
        items: &[Value],
        path: &str,
    ) -> std::result::Result<(), ValidationError> {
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
        Ok(())
    }
    /// Populate missing nested object properties that declare a JSON Schema `"default"` value.
    pub fn apply_defaults(&self, value: &mut Value) {
        stack::grow(|| self.apply_defaults_inner(value));
    }

    fn apply_defaults_inner(&self, value: &mut Value) {
        if let Some(branches) = &self.all_of {
            for branch in branches {
                branch.apply_defaults(value);
            }
        }
        if let Some(branches) = &self.any_of {
            for branch in branches {
                let mut candidate = value.clone();
                branch.apply_defaults(&mut candidate);
                if branch.validate(&candidate, "").is_ok() {
                    *value = candidate;
                    break;
                }
            }
        }
        if let Some(branches) = &self.one_of {
            let mut matched: Option<Value> = None;
            let mut count = 0usize;
            for branch in branches {
                let mut candidate = value.clone();
                branch.apply_defaults(&mut candidate);
                if branch.validate(&candidate, "").is_ok() {
                    count += 1;
                    if count == 1 {
                        matched = Some(candidate);
                    } else {
                        matched = None;
                        break;
                    }
                }
            }
            if let Some(candidate) = matched {
                *value = candidate;
            }
        }
        match value {
            Value::Object(map) => {
                if let Some(props) = &self.properties {
                    for (key, prop_schema) in props {
                        if let Some(existing) = map.get_mut(key.as_str()) {
                            prop_schema.apply_defaults(existing);
                        } else if let Some(default) = &prop_schema.default_value {
                            let mut val = default.clone();
                            prop_schema.apply_defaults(&mut val);
                            map.insert(key.as_str().into(), val);
                        }
                    }
                }
                if let AdditionalProperties::Schema(extra_schema) = &self.additional_properties {
                    let known = self.properties.as_ref();
                    for (key, existing) in map.iter_mut() {
                        if known.is_none_or(|props| !props.contains_key(key.as_str())) {
                            extra_schema.apply_defaults(existing);
                        }
                    }
                }
            }
            Value::Array(items) => {
                if let Some(item_schema) = &self.items {
                    for item in items {
                        item_schema.apply_defaults(item);
                    }
                }
            }
            _ => {}
        }
    }

    fn apply_named_property_defaults(&self, attr_name: &str, value: &mut Value) {
        stack::grow(|| {
            if let Some(prop_schema) = self
                .properties
                .as_ref()
                .and_then(|props| props.get(attr_name))
            {
                prop_schema.apply_defaults(value);
            }
            if let Some(branches) = &self.all_of {
                for branch in branches {
                    branch.apply_named_property_defaults(attr_name, value);
                }
            }
            if let Some(branches) = &self.any_of {
                for branch in branches {
                    if let Some(prop_schema) = branch
                        .properties
                        .as_ref()
                        .and_then(|props| props.get(attr_name))
                    {
                        let mut candidate = value.clone();
                        prop_schema.apply_defaults(&mut candidate);
                        if prop_schema.validate(&candidate, "").is_ok() {
                            *value = candidate;
                            break;
                        }
                    }
                }
            }
            if let Some(branches) = &self.one_of {
                let mut matched: Option<Value> = None;
                let mut count = 0usize;
                for branch in branches {
                    if let Some(prop_schema) = branch
                        .properties
                        .as_ref()
                        .and_then(|props| props.get(attr_name))
                    {
                        let mut candidate = value.clone();
                        prop_schema.apply_defaults(&mut candidate);
                        if prop_schema.validate(&candidate, "").is_ok() {
                            count += 1;
                            if count == 1 {
                                matched = Some(candidate);
                            } else {
                                matched = None;
                                break;
                            }
                        }
                    }
                }
                if let Some(candidate) = matched {
                    *value = candidate;
                }
            }
        });
    }
}

impl AttrSchemas {
    /// Populate nested JSON Schema defaults for a single decoded attribute value on `(kind, type_name)`.
    pub fn apply_attr_defaults(
        &self,
        kind: TypeKind,
        type_name: &str,
        attr_name: &str,
        value: &mut Value,
    ) {
        if let Some(schema) = self.get(kind, type_name) {
            schema.apply_named_property_defaults(attr_name, value);
        }
    }

    /// Validate a `json::Map` of attributes against the schema for `(kind, name)`, if declared.
    pub fn validate_map(
        &self,
        kind: TypeKind,
        name: &str,
        attrs: &json::Map,
    ) -> std::result::Result<(), ValidationError> {
        let Some(schema) = self.get(kind, name) else {
            return Ok(());
        };
        schema
            .validate_object_map(attrs, "")
            .map_err(|err| ValidationError::new(format!("{name}: {err}")))
    }

    /// Validate a `tarnish::Attrs` view against the schema for `(kind, name)`, if declared.
    pub fn validate_attrs(
        &self,
        kind: TypeKind,
        name: &str,
        attrs: &tarnish::Attrs<'_>,
    ) -> std::result::Result<(), ValidationError> {
        let Some(schema) = self.get(kind, name) else {
            return Ok(());
        };
        let map = attrs.to_map();
        schema
            .validate_object_map(&map, "")
            .map_err(|err| ValidationError::new(format!("{name}: {err}")))
    }
}

fn is_multiple_of(value: f64, divisor: f64) -> bool {
    if !value.is_finite() || !divisor.is_finite() || divisor <= 0.0 {
        return false;
    }
    let quotient = value / divisor;
    if !quotient.is_finite() {
        return false;
    }
    let rem = quotient.abs().fract();
    rem <= MULTIPLE_OF_EPSILON || (1.0 - rem) <= MULTIPLE_OF_EPSILON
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

    use super::{AttrSchemas, CompiledSchema, TypeKind};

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
                        },
                        "title": {
                            "anyOf": [
                                { "type": "string" },
                                { "type": "null" }
                            ]
                        }
                    },
                    "required": ["url"]
                }
            }
        })))
        .expect("compiles");

        assert!(schemas.is_string_only_attr(TypeKind::Node, "linkInline", "url"));
        assert!(schemas.is_string_only_attr(TypeKind::Node, "linkInline", "title"));
        assert!(!schemas.is_string_only_attr(TypeKind::Node, "heading", "level"));

        let ok_heading = json::json!({ "level": 2 });
        assert!(
            schemas
                .validate_map(TypeKind::Node, "heading", ok_heading.as_object().unwrap())
                .is_ok()
        );

        let bad_heading = json::json!({ "level": 9 });
        assert!(
            schemas
                .validate_map(TypeKind::Node, "heading", bad_heading.as_object().unwrap())
                .is_err()
        );

        let ok_link = json::json!({ "url": "https://example.com" });
        assert!(
            schemas
                .validate_map(TypeKind::Node, "linkInline", ok_link.as_object().unwrap())
                .is_ok()
        );

        for bad_url in [
            "javascript:alert(1)",
            "  Ja\tVa\nScRiPt:alert(1)",
            "\u{0000}javascript:void(0)",
        ] {
            let bad = json::json!({ "url": bad_url });
            let err = schemas
                .validate_map(TypeKind::Node, "linkInline", bad.as_object().unwrap())
                .expect_err("javascript URL must be rejected");
            assert!(err.message().contains("javascript: URL"), "{err}");
        }
    }

    #[test]
    fn fails_closed_on_unsupported_keywords_and_mistyped_constraints() {
        assert!(CompiledSchema::compile(&json::json!({ "$ref": "#/$defs/Foo" })).is_err());
        assert!(CompiledSchema::compile(&json::json!({ "format": "email" })).is_err());
        assert!(CompiledSchema::compile(&json::json!({ "minLength": -1 })).is_err());
        assert!(CompiledSchema::compile(&json::json!({ "maxLength": 1.5 })).is_err());
        assert!(CompiledSchema::compile(&json::json!({ "pattern": 123 })).is_err());
        assert!(CompiledSchema::compile(&json::json!({ "required": "url" })).is_err());
        assert!(CompiledSchema::compile(&json::json!({ "type": 42 })).is_err());
        assert!(CompiledSchema::compile(&json::json!({ "multipleOf": 0 })).is_err());
        assert!(CompiledSchema::compile(&json::json!({ "multipleOf": -2 })).is_err());
    }

    #[test]
    fn handles_decimal_multiple_of_and_unicode_regex() {
        let dec = CompiledSchema::compile(&json::json!({ "type": "number", "multipleOf": 0.1 }))
            .expect("compiles");
        assert!(dec.validate(&json::json!(0.3), "").is_ok());
        assert!(dec.validate(&json::json!(0.35), "").is_err());

        let uni =
            CompiledSchema::compile(&json::json!({ "type": "string", "pattern": "^\\p{L}+$" }))
                .expect("unicode mode regex compiles");
        assert!(uni.validate(&json::json!("café"), "").is_ok());
        assert!(uni.validate(&json::json!("123"), "").is_err());
    }
}
