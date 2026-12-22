//! Declarative `toDOM` template compilation and rendering for [`crate::DynamicHtml`].

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use tarnish::chunk::ValueRef;
use tarnish::dom::{AttrValue, DomSerializer, DomSpec, MarkToDom, NodeToDom, SpecAttrs};
use tarnish::js::stack;
use tarnish::{Error, Mark, Node, Result, Schema, Value, json};

use crate::HtmlNode;

use super::safe_names::{CssPropName, CssValue, HtmlAttrName, HtmlTagName};

// ---------------------------------------------------------------------------
// Attribute path lookup
// ---------------------------------------------------------------------------

fn resolve_attr_path(attrs: &tarnish::Attrs<'_>, path: &str) -> Option<Value> {
    match path.split_once('.') {
        None => attrs.get(path).map(|val| val.to_value()),
        Some((root_key, rest)) => {
            let mut current: ValueRef<'_> = attrs.get(root_key)?;
            for segment in rest.split('.') {
                current = current
                    .entries()
                    .find(|(key, _)| *key == segment)
                    .map(|(_, val)| val)?;
            }
            Some(current.to_value())
        }
    }
}

fn value_is_truthy(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            let f = n.as_f64();
            f != 0.0 && !f.is_nan()
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn value_to_display_string(val: &Value) -> String {
    match val {
        Value::Null => String::new(),
        Value::Bool(true) => "true".to_owned(),
        Value::Bool(false) => "false".to_owned(),
        Value::String(s) => s.to_string(),
        Value::Number(n) => json::to_string(&Value::Number(*n)),
        Value::Array(_) | Value::Object(_) => json::to_string(val),
    }
}

// ---------------------------------------------------------------------------
// toDOM templates
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum TagTemplate {
    Literal(HtmlTagName),
    Interpolated {
        prefix: Box<str>,
        attr: Box<str>,
        suffix: Box<str>,
        clamp: Option<EnumClamp>,
    },
}

impl TagTemplate {
    fn parse_value(val: &Value) -> Result<Self> {
        if let Some(raw) = val.as_str() {
            return Self::parse(raw, None);
        }
        let Some(obj) = val.as_object() else {
            return Err(Error::Type(
                "toDOM array must start with a tag string or {$tag} object".into(),
            ));
        };
        let raw = obj
            .get("$tag")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Type("$tag object requires a string \"$tag\"".into()))?;
        let allowed_arr = obj
            .get("allowed")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::Type("$tag object requires an \"allowed\" array".into()))?;
        let allowed: Vec<Box<str>> = allowed_arr
            .iter()
            .map(|v| value_to_display_string(v).into_boxed_str())
            .collect();
        let default = obj
            .get("default")
            .map(|v| value_to_display_string(v).into_boxed_str())
            .ok_or_else(|| Error::Type("$tag object requires a \"default\" value".into()))?;
        let template = Self::parse(
            raw,
            Some(EnumClamp {
                allowed: allowed.into_boxed_slice(),
                default,
            }),
        )?;
        // Validate every allowed tag and the default tag at schema compile time.
        if let Self::Interpolated {
            prefix,
            suffix,
            clamp: Some(clamp),
            ..
        } = &template
        {
            HtmlTagName::parse(&format!("{prefix}{}{suffix}", clamp.default))?;
            for entry in clamp.allowed.iter() {
                HtmlTagName::parse(&format!("{prefix}{entry}{suffix}"))?;
            }
        }
        Ok(template)
    }

    fn parse(raw: &str, clamp: Option<EnumClamp>) -> Result<Self> {
        if let Some(start) = raw.find("${")
            && let Some(end_rel) = raw[start + 2..].find('}')
        {
            let end = start + 2 + end_rel;
            let attr = &raw[start + 2..end];
            if !attr.is_empty() {
                return Ok(Self::Interpolated {
                    prefix: raw[..start].into(),
                    attr: attr.into(),
                    suffix: raw[end + 1..].into(),
                    clamp,
                });
            }
        }
        if clamp.is_some() {
            return Err(Error::Type(
                "$tag with allowed/default must contain a ${attr} placeholder".into(),
            ));
        }
        Ok(Self::Literal(HtmlTagName::parse(raw)?))
    }

    fn render<'a>(&self, attrs: &tarnish::Attrs<'a>) -> Result<Cow<'a, str>> {
        match self {
            Self::Literal(tag) => Ok(Cow::Owned(tag.as_str().to_owned())),
            Self::Interpolated {
                prefix,
                attr,
                suffix,
                clamp,
            } => {
                let raw_val = attrs
                    .get(attr)
                    .map(|v| v.to_js_string())
                    .transpose()?
                    .unwrap_or(Cow::Borrowed(""));
                let chosen = match clamp {
                    Some(c) if c.allowed.iter().any(|a| a.as_ref() == raw_val.as_ref()) => {
                        raw_val.as_ref()
                    }
                    Some(c) => c.default.as_ref(),
                    None => raw_val.as_ref(),
                };
                let tag = HtmlTagName::parse(&format!("{prefix}{chosen}{suffix}"))?;
                if clamp.is_none() {
                    let lower = tag.as_str().to_ascii_lowercase();
                    if crate::serialize::is_raw_text(&lower)
                        || matches!(
                            lower.as_str(),
                            "object"
                                | "embed"
                                | "noscript"
                                | "svg"
                                | "math"
                                | "base"
                                | "meta"
                                | "link"
                                | "template"
                        )
                    {
                        return Err(Error::Syntax(format!(
                            "disallowed interpolated HTML tag {:?}",
                            tag.as_str()
                        )));
                    }
                }
                Ok(Cow::Owned(tag.as_str().to_owned()))
            }
        }
    }
}

#[derive(Clone)]
enum StyleSource {
    Attr(Box<str>),
    AttrMap {
        attr: Box<str>,
        map: FxHashMap<Box<str>, CssValue>,
    },
    Literal(CssValue),
}

#[derive(Clone)]
struct StyleEntry {
    property: CssPropName,
    source: StyleSource,
}

#[derive(Clone)]
struct EnumClamp {
    allowed: Box<[Box<str>]>,
    default: Box<str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NullPolicy {
    Omit,
    EmptyString,
}

#[derive(Clone)]
enum AttrFormat {
    Raw,
    Json,
    BooleanPresence,
    ClampEnum(EnumClamp),
}

#[derive(Clone)]
struct OmitRules {
    default_value: Option<Value>,
    when_falsy: bool,
    when_empty: bool,
    css_valid: bool,
}

#[derive(Clone)]
enum AttrTemplate {
    Static {
        name: HtmlAttrName,
        value: Value,
    },
    FromAttr {
        name: HtmlAttrName,
        attr: Box<str>,
        format: AttrFormat,
        null_policy: NullPolicy,
        omit: OmitRules,
    },
    Style {
        name: HtmlAttrName,
        entries: Box<[StyleEntry]>,
    },
    Conditional {
        name: HtmlAttrName,
        attr: Box<str>,
        equals: Option<Value>,
        then_val: Option<Value>,
        else_val: Option<Value>,
    },
}

impl AttrTemplate {
    fn apply<'a>(&self, attrs: &tarnish::Attrs<'a>, out: &mut SpecAttrs<'a>) -> Result<()> {
        match self {
            Self::Static { name, value } => {
                if !value.is_null() {
                    out.set(
                        Cow::Owned(name.as_str().to_owned()),
                        AttrValue::Owned(value.clone()),
                    );
                }
            }
            Self::FromAttr {
                name,
                attr,
                format,
                null_policy,
                omit,
            } => {
                let val = resolve_attr_path(attrs, attr);

                // Clamp enums before null early-return so `null` / missing attrs fall back to the
                // enum's configured default (e.g. `link` `renderAs: null` -> `"hyperlink"`).
                if let AttrFormat::ClampEnum(clamp) = format {
                    let chosen = match val.as_ref() {
                        Some(Value::String(s))
                            if clamp
                                .allowed
                                .iter()
                                .any(|allowed| allowed.as_ref() == s.as_str()) =>
                        {
                            s.to_string()
                        }
                        _ => clamp.default.to_string(),
                    };
                    out.set(
                        Cow::Owned(name.as_str().to_owned()),
                        AttrValue::from(chosen),
                    );
                    return Ok(());
                }

                let Some(val) = val.filter(|v| !v.is_null()) else {
                    if *null_policy == NullPolicy::EmptyString {
                        out.set(
                            Cow::Owned(name.as_str().to_owned()),
                            AttrValue::from(String::new()),
                        );
                    }
                    return Ok(());
                };
                if omit.when_falsy && !value_is_truthy(&val) {
                    return Ok(());
                }
                if omit.when_empty && matches!(&val, Value::String(s) if s.is_empty()) {
                    return Ok(());
                }
                if omit.css_valid {
                    let text = value_to_display_string(&val);
                    if CssValue::try_parse(&text).is_none() {
                        return Ok(());
                    }
                }
                if let Some(default) = &omit.default_value
                    && val == *default
                {
                    return Ok(());
                }
                match format {
                    AttrFormat::Json => {
                        let encoded = json::to_string(&val);
                        out.set(
                            Cow::Owned(name.as_str().to_owned()),
                            AttrValue::from(encoded),
                        );
                    }
                    AttrFormat::BooleanPresence => {
                        if value_is_truthy(&val) {
                            out.set(
                                Cow::Owned(name.as_str().to_owned()),
                                AttrValue::from(String::new()),
                            );
                        }
                    }
                    AttrFormat::Raw => {
                        out.set(Cow::Owned(name.as_str().to_owned()), AttrValue::Owned(val));
                    }
                    AttrFormat::ClampEnum(_) => unreachable!("handled above"),
                }
            }
            Self::Style { name, entries } => {
                let mut has_dynamic_value = false;
                let mut parts: Vec<(&str, CssValue)> = Vec::with_capacity(entries.len());
                for entry in entries.iter() {
                    match &entry.source {
                        StyleSource::Attr(attr) => {
                            if let Some(val) = resolve_attr_path(attrs, attr)
                                && !val.is_null()
                            {
                                let text = value_to_display_string(&val);
                                if let Some(safe) = CssValue::try_parse(&text) {
                                    has_dynamic_value = true;
                                    parts.push((entry.property.as_str(), safe));
                                }
                            }
                        }
                        StyleSource::AttrMap { attr, map } => {
                            if let Some(val) = resolve_attr_path(attrs, attr)
                                && !val.is_null()
                            {
                                let key = value_to_display_string(&val);
                                if let Some(mapped) = map.get(key.as_str()) {
                                    has_dynamic_value = true;
                                    parts.push((entry.property.as_str(), mapped.clone()));
                                }
                            }
                        }
                        StyleSource::Literal(lit) => {
                            parts.push((entry.property.as_str(), lit.clone()));
                        }
                    }
                }
                let has_any_dynamic_spec = entries.iter().any(|entry| {
                    matches!(
                        entry.source,
                        StyleSource::Attr(_) | StyleSource::AttrMap { .. }
                    )
                });
                if (!has_any_dynamic_spec || has_dynamic_value) && !parts.is_empty() {
                    let mut css = String::new();
                    for (prop, val) in parts {
                        if !css.is_empty() {
                            css.push_str("; ");
                        }
                        css.push_str(prop);
                        css.push_str(": ");
                        css.push_str(val.as_str());
                    }
                    out.set(Cow::Owned(name.as_str().to_owned()), AttrValue::from(css));
                }
            }
            Self::Conditional {
                name,
                attr,
                equals,
                then_val,
                else_val,
            } => {
                let matched = match_condition(attrs, attr, equals.as_ref());
                let chosen = if matched { then_val } else { else_val };
                if let Some(value) = chosen
                    && !value.is_null()
                {
                    out.set(
                        Cow::Owned(name.as_str().to_owned()),
                        AttrValue::Owned(value.clone()),
                    );
                }
            }
        }
        Ok(())
    }
}

fn match_condition(attrs: &tarnish::Attrs<'_>, attr: &str, equals: Option<&Value>) -> bool {
    match (resolve_attr_path(attrs, attr), equals) {
        (Some(val), Some(expected)) => val == *expected,
        (None, Some(expected)) => expected.is_null(),
        (Some(val), None) => value_is_truthy(&val),
        (None, None) => false,
    }
}

#[derive(Clone)]
enum ConcatPart {
    Literal(Box<str>),
    Attr {
        attr: Box<str>,
        fallback_attr: Option<Box<str>>,
        fallback_lit: Box<str>,
    },
}

#[derive(Clone)]
pub(crate) struct SpecTemplate(SpecTemplateKind);

#[derive(Clone)]
enum SpecTemplateKind {
    Hole,
    Text(Box<str>),
    AttrText {
        attr: Box<str>,
        fallback_attr: Option<Box<str>>,
        fallback_lit: Option<Box<str>>,
    },
    ConcatText(Box<[ConcatPart]>),
    Conditional {
        attr: Box<str>,
        equals: Option<Value>,
        then_branch: Box<SpecTemplateKind>,
        else_branch: Option<Box<SpecTemplateKind>>,
    },
    Element {
        tag: TagTemplate,
        attrs: Box<[AttrTemplate]>,
        children: Box<[SpecTemplateKind]>,
        is_wrapping: bool,
    },
}

impl SpecTemplate {
    pub(crate) fn compile(val: &Value) -> Result<Self> {
        let kind = SpecTemplateKind::compile(val)?;
        kind.validate_root()?;
        Ok(Self(kind))
    }

    pub(crate) fn render<'a>(&self, attrs: &tarnish::Attrs<'a>) -> Result<DomSpec<'a, HtmlNode>> {
        self.0.render(attrs)
    }
}

impl SpecTemplateKind {
    fn validate_root(&self) -> Result<()> {
        match self {
            Self::Element { .. } => Ok(()),
            Self::Conditional {
                then_branch,
                else_branch: Some(else_branch),
                ..
            } => {
                stack::grow(|| then_branch.validate_root())?;
                stack::grow(|| else_branch.validate_root())
            }
            _ => Err(Error::Type(
                "top-level toDOM template must produce an element array (or $if with both then and else elements)"
                    .into(),
            )),
        }
    }
    fn compile(val: &Value) -> Result<Self> {
        stack::grow(|| Self::compile_inner(val))
    }

    fn compile_inner(val: &Value) -> Result<Self> {
        if let Some(n) = val.as_f64()
            && n == 0.0
        {
            return Ok(Self::Hole);
        }
        if let Some(text) = val.as_str() {
            return Ok(Self::Text(text.into()));
        }
        if let Some(obj) = val.as_object() {
            if let Some(attr) = obj.get("$text").and_then(Value::as_str) {
                let fallback_attr = obj
                    .get("$fallbackAttr")
                    .and_then(Value::as_str)
                    .map(Into::into);
                let fallback_lit = obj.get("$fallback").and_then(Value::as_str).map(Into::into);
                return Ok(Self::AttrText {
                    attr: attr.into(),
                    fallback_attr,
                    fallback_lit,
                });
            }
            if let Some(parts) = obj.get("$concat").and_then(Value::as_array) {
                let mut compiled = Vec::with_capacity(parts.len());
                for part in parts {
                    if let Some(lit) = part.as_str() {
                        compiled.push(ConcatPart::Literal(lit.into()));
                    } else if let Some(part_obj) = part.as_object()
                        && let Some(attr) = part_obj.get("$text").and_then(Value::as_str)
                    {
                        compiled.push(ConcatPart::Attr {
                            attr: attr.into(),
                            fallback_attr: part_obj
                                .get("$fallbackAttr")
                                .and_then(Value::as_str)
                                .map(Into::into),
                            fallback_lit: part_obj
                                .get("$fallback")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .into(),
                        });
                    } else {
                        return Err(Error::Type(
                            "$concat entries must be strings or {$text} objects".into(),
                        ));
                    }
                }
                return Ok(Self::ConcatText(compiled.into_boxed_slice()));
            }
            if let Some(attr) = obj.get("$if").and_then(Value::as_str) {
                let then_val = obj
                    .get("then")
                    .ok_or_else(|| Error::Type("$if child template requires \"then\"".into()))?;
                let then_branch = Box::new(Self::compile(then_val)?);
                let else_branch = match obj.get("else") {
                    Some(v) if !v.is_null() => Some(Box::new(Self::compile(v)?)),
                    _ => None,
                };
                return Ok(Self::Conditional {
                    attr: attr.into(),
                    equals: obj.get("eq").cloned(),
                    then_branch,
                    else_branch,
                });
            }
        }
        let arr = val.as_array().ok_or_else(|| {
            Error::Type(
                "toDOM template must be an array, 0, string, {$text}, {$concat}, or {$if}".into(),
            )
        })?;
        let tag_val = arr.first().ok_or_else(|| {
            Error::Type("toDOM array must start with a tag string or {$tag} object".into())
        })?;
        let tag = TagTemplate::parse_value(tag_val)?;

        let mut attrs = Vec::new();
        let mut child_start = 1;
        if let Some(second) = arr.get(1)
            && let Some(attr_obj) = second.as_object()
            && !attr_obj.contains_key("$text")
            && !attr_obj.contains_key("$concat")
            && !attr_obj.contains_key("$if")
        {
            attrs.reserve(attr_obj.len());
            for (key, value) in attr_obj {
                attrs.push(compile_attr_template(key, value)?);
            }
            child_start = 2;
        }

        let mut children = Vec::with_capacity(arr.len().saturating_sub(child_start));
        for item in &arr[child_start..] {
            children.push(Self::compile(item)?);
        }
        let is_wrapping = matches!(children.as_slice(), [Self::Hole]);

        Ok(Self::Element {
            tag,
            attrs: attrs.into_boxed_slice(),
            children: children.into_boxed_slice(),
            is_wrapping,
        })
    }

    fn render<'a>(&self, attrs: &tarnish::Attrs<'a>) -> Result<DomSpec<'a, HtmlNode>> {
        stack::grow(|| self.render_inner(attrs))
    }

    fn render_into<'a>(
        &self,
        attrs: &tarnish::Attrs<'a>,
        out: &mut Vec<DomSpec<'a, HtmlNode>>,
    ) -> Result<()> {
        stack::grow(|| {
            if let Self::Conditional {
                attr,
                equals,
                then_branch,
                else_branch,
            } = self
            {
                if match_condition(attrs, attr, equals.as_ref()) {
                    then_branch.render_into(attrs, out)?;
                } else if let Some(else_b) = else_branch {
                    else_b.render_into(attrs, out)?;
                }
                return Ok(());
            }
            out.push(self.render(attrs)?);
            Ok(())
        })
    }

    fn render_inner<'a>(&self, attrs: &tarnish::Attrs<'a>) -> Result<DomSpec<'a, HtmlNode>> {
        match self {
            Self::Hole => Ok(DomSpec::Hole),
            Self::Text(text) => Ok(DomSpec::Text(Cow::Owned(text.to_string()))),
            Self::AttrText {
                attr,
                fallback_attr,
                fallback_lit,
            } => {
                if let Some(val) = resolve_attr_path(attrs, attr)
                    && !val.is_null()
                {
                    return Ok(DomSpec::Text(Cow::Owned(value_to_display_string(&val))));
                }
                if let Some(fb) = fallback_attr
                    && let Some(val) = resolve_attr_path(attrs, fb)
                    && !val.is_null()
                {
                    return Ok(DomSpec::Text(Cow::Owned(value_to_display_string(&val))));
                }
                Ok(DomSpec::Text(Cow::Owned(
                    fallback_lit.as_deref().unwrap_or("").to_owned(),
                )))
            }
            Self::ConcatText(parts) => {
                let mut out = String::new();
                for part in parts.iter() {
                    match part {
                        ConcatPart::Literal(lit) => out.push_str(lit),
                        ConcatPart::Attr {
                            attr,
                            fallback_attr,
                            fallback_lit,
                        } => {
                            if let Some(val) = resolve_attr_path(attrs, attr)
                                && !val.is_null()
                            {
                                out.push_str(&value_to_display_string(&val));
                            } else if let Some(fb) = fallback_attr
                                && let Some(val) = resolve_attr_path(attrs, fb)
                                && !val.is_null()
                            {
                                out.push_str(&value_to_display_string(&val));
                            } else {
                                out.push_str(fallback_lit);
                            }
                        }
                    }
                }
                Ok(DomSpec::Text(Cow::Owned(out)))
            }
            Self::Conditional {
                attr,
                equals,
                then_branch,
                else_branch,
            } => {
                if match_condition(attrs, attr, equals.as_ref()) {
                    then_branch.render(attrs)
                } else if let Some(else_b) = else_branch {
                    else_b.render(attrs)
                } else {
                    Ok(DomSpec::Text(Cow::Borrowed("")))
                }
            }
            Self::Element {
                tag,
                attrs: attr_templates,
                children,
                is_wrapping,
            } => {
                let tag_name = tag.render(attrs)?;
                let mut spec_attrs = SpecAttrs::new();
                for template in attr_templates.iter() {
                    template.apply(attrs, &mut spec_attrs)?;
                }
                if *is_wrapping {
                    Ok(DomSpec::wrapping(tag_name, spec_attrs))
                } else {
                    let mut rendered = Vec::with_capacity(children.len());
                    for child in children.iter() {
                        child.render_into(attrs, &mut rendered)?;
                    }
                    Ok(DomSpec::element(tag_name, spec_attrs, rendered))
                }
            }
        }
    }
}

fn compile_attr_template(raw_name: &str, value: &Value) -> Result<AttrTemplate> {
    let name = HtmlAttrName::parse(raw_name)?;
    if let Some(obj) = value.as_object() {
        if let Some(attr) = obj.get("$attr").and_then(Value::as_str) {
            let format = if let Some(clamp_obj) = obj.get("clampEnum").and_then(Value::as_object) {
                let allowed: Vec<Box<str>> = clamp_obj
                    .get("allowed")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(Into::into)
                            .collect()
                    })
                    .unwrap_or_default();
                let default = clamp_obj
                    .get("default")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .into();
                AttrFormat::ClampEnum(EnumClamp {
                    allowed: allowed.into_boxed_slice(),
                    default,
                })
            } else if obj.get("json").and_then(Value::as_bool).unwrap_or(false) {
                AttrFormat::Json
            } else if obj
                .get("booleanPresence")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                AttrFormat::BooleanPresence
            } else {
                AttrFormat::Raw
            };

            let null_policy = if obj
                .get("emptyIfNull")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                NullPolicy::EmptyString
            } else {
                NullPolicy::Omit
            };

            return Ok(AttrTemplate::FromAttr {
                name,
                attr: attr.into(),
                format,
                null_policy,
                omit: OmitRules {
                    default_value: obj.get("omitDefault").cloned(),
                    when_falsy: obj
                        .get("omitFalse")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    when_empty: obj
                        .get("omitEmpty")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    css_valid: obj
                        .get("cssValid")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                },
            });
        }
        if let Some(style_obj) = obj.get("$style").and_then(Value::as_object) {
            let mut entries = Vec::with_capacity(style_obj.len());
            for (prop, entry_val) in style_obj {
                let property = CssPropName::parse(prop.as_str())?;
                let source = if let Some(attr_name) = entry_val.as_str() {
                    StyleSource::Attr(attr_name.into())
                } else if let Some(entry_obj) = entry_val.as_object() {
                    if let Some(lit) = entry_obj.get("$lit").and_then(Value::as_str) {
                        StyleSource::Literal(CssValue::parse(lit)?)
                    } else if let (Some(attr_name), Some(map_obj)) = (
                        entry_obj.get("$attr").and_then(Value::as_str),
                        entry_obj.get("map").and_then(Value::as_object),
                    ) {
                        let mut map =
                            FxHashMap::with_capacity_and_hasher(map_obj.len(), Default::default());
                        for (k, v) in map_obj {
                            let css_str = v.as_str().ok_or_else(|| {
                                Error::Type("$style map values must be CSS strings".into())
                            })?;
                            map.insert(k.as_str().into(), CssValue::parse(css_str)?);
                        }
                        StyleSource::AttrMap {
                            attr: attr_name.into(),
                            map,
                        }
                    } else {
                        return Err(Error::Type(
                            "$style entries must map CSS property to an attribute name, {$lit}, or {$attr, map}"
                                .into(),
                        ));
                    }
                } else {
                    return Err(Error::Type(
                        "$style entries must map CSS property to an attribute name, {$lit}, or {$attr, map}"
                            .into(),
                    ));
                };
                entries.push(StyleEntry { property, source });
            }
            return Ok(AttrTemplate::Style {
                name,
                entries: entries.into_boxed_slice(),
            });
        }
        if let Some(cond_attr) = obj.get("$if").and_then(Value::as_str) {
            return Ok(AttrTemplate::Conditional {
                name,
                attr: cond_attr.into(),
                equals: obj.get("eq").cloned(),
                then_val: obj.get("then").cloned(),
                else_val: obj.get("else").cloned(),
            });
        }
    }
    Ok(AttrTemplate::Static {
        name,
        value: value.clone(),
    })
}

pub(crate) type NodeTemplates = FxHashMap<String, Arc<SpecTemplate>>;
pub(crate) type MarkTemplates = FxHashMap<String, Arc<SpecTemplate>>;

pub(crate) fn compile_serializer(
    schema: &Schema,
    to_dom_val: Option<&Value>,
) -> Result<(DomSerializer<HtmlNode>, NodeTemplates, MarkTemplates)> {
    let mut nodes: HashMap<String, NodeToDom<HtmlNode>> = HashMap::new();
    let mut marks: HashMap<String, MarkToDom<HtmlNode>> = HashMap::new();
    let mut node_templates: NodeTemplates = FxHashMap::default();
    let mut mark_templates: MarkTemplates = FxHashMap::default();

    if let Some(obj) = to_dom_val.and_then(Value::as_object) {
        if let Some(node_map) = obj.get("nodes").and_then(Value::as_object) {
            for (name, spec) in node_map {
                if schema.node_type(name.as_str()).is_none() {
                    return Err(Error::Range(format!(
                        "toDOM references unknown node type \"{name}\""
                    )));
                }
                let template = Arc::new(SpecTemplate::compile(spec)?);
                node_templates.insert(name.to_string(), Arc::clone(&template));
                let hook: NodeToDom<HtmlNode> = Arc::new(move |node: &Node<'_>| {
                    let attrs = node.attrs();
                    template.render(&attrs)
                });
                nodes.insert(name.to_string(), hook);
            }
        }
        if let Some(mark_map) = obj.get("marks").and_then(Value::as_object) {
            for (name, spec) in mark_map {
                if schema.mark_type(name.as_str()).is_none() {
                    return Err(Error::Range(format!(
                        "toDOM references unknown mark type \"{name}\""
                    )));
                }
                let template = Arc::new(SpecTemplate::compile(spec)?);
                mark_templates.insert(name.to_string(), Arc::clone(&template));
                let hook: MarkToDom<HtmlNode> = Arc::new(move |mark: &Mark<'_>, _inline: bool| {
                    let attrs = mark.attrs();
                    template.render(&attrs)
                });
                marks.insert(name.to_string(), hook);
            }
        }
    }

    Ok((
        DomSerializer::new(nodes, marks),
        node_templates,
        mark_templates,
    ))
}
