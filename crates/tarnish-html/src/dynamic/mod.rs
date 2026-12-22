//! Runtime-compiled [`DomParser`] and [`DomSerializer`] from declarative JSON specs.
//!
//! Instead of compiling application-specific Rust closures for every ProseMirror schema or
//! Tiptap extension, an application passes its schema, `toDOM` templates, `parseDOM` rules,
//! and optional `htmlOptions` (flat-list joining & trailing breaks) as JSON at boot and gets
//! a compiled, `Send + Sync` [`DynamicHtml`] backed by `tarnish_html::HtmlWriter` and
//! `html5ever`.

mod flat_list;

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use tarnish::chunk::ValueRef;
use tarnish::dom::{
    AttrValue, Content, ContentElement, Dom, DomParser, DomSerializer, DomSpec, GetAttrsResult,
    MarkToDom, NodeKind, NodeToDom, ParseOptions, ParseRule, PreserveWhitespace, Rule, SpecAttrs,
    StyleRule, TagRule, Target,
};
use tarnish::js::stack;
use tarnish::{Error, Fragment, Mark, Node, Result, Schema, Value, api, json};

use crate::{HtmlNode, HtmlWriter, parse_html, to_html};
use flat_list::{FlatListJoiner, HtmlOptions, needs_trailing_break};

/// A runtime-compiled HTML parser and DOM-less HTML serializer for a ProseMirror schema.
pub struct DynamicHtml {
    schema: Schema,
    parser: DomParser<HtmlNode>,
    serializer: DomSerializer<HtmlNode>,
    node_templates: FxHashMap<String, SpecTemplate>,
    html_options: HtmlOptions,
}

impl fmt::Debug for DynamicHtml {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DynamicHtml")
            .field("node_count", &self.schema.node_types().len())
            .field("mark_count", &self.schema.mark_types().len())
            .field("html_options", &self.html_options)
            .finish()
    }
}

impl DynamicHtml {
    /// Compile a [`DynamicHtml`] from a declarative JSON specification.
    pub fn from_json(spec: &Value) -> Result<Self> {
        let obj = spec
            .as_object()
            .ok_or_else(|| Error::Type("DynamicHtml spec must be a JSON object".into()))?;

        let schema_val = obj
            .get("schema")
            .ok_or_else(|| Error::Range("DynamicHtml spec requires a \"schema\" field".into()))?;
        let schema = api::schema(schema_val)?;

        let (serializer, node_templates) = compile_serializer(&schema, obj.get("toDOM"))?;
        let parser = compile_parser(&schema, obj.get("parseDOM"))?;
        let html_options = HtmlOptions::from_json(obj.get("htmlOptions"))?;

        Ok(Self {
            schema,
            parser,
            serializer,
            node_templates,
            html_options,
        })
    }

    #[must_use]
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    #[must_use]
    pub fn parser(&self) -> &DomParser<HtmlNode> {
        &self.parser
    }

    #[must_use]
    pub fn serializer(&self) -> &DomSerializer<HtmlNode> {
        &self.serializer
    }

    /// Parse an HTML fragment string into a ProseMirror document.
    pub fn parse_html(&self, html: &str) -> Result<Node<'static>> {
        parse_html(&self.parser, html, ParseOptions::default())
    }

    /// Serialize a ProseMirror document's content directly to HTML without building a DOM.
    pub fn to_html(&self, doc: &Node<'static>) -> Result<String> {
        to_html(&self.serializer, doc.content())
    }

    /// Serialize a ProseMirror fragment directly to HTML without building a DOM.
    pub fn to_html_fragment(&self, fragment: &Fragment<'static>) -> Result<String> {
        to_html(&self.serializer, fragment)
    }

    /// Serialize a ProseMirror fragment starting at child index `skip` without copying a new
    /// fragment, applying configured `htmlOptions` (flat-list joining and trailing breaks) when
    /// present.
    pub fn to_html_fragment_from(
        &self,
        fragment: &Fragment<'static>,
        skip: usize,
    ) -> Result<String> {
        if !self.html_options.is_active() {
            return crate::to_html_from(&self.serializer, fragment, skip);
        }

        let count = fragment.child_count();
        if skip >= count {
            if let Some(tb) = &self.html_options.trailing_break
                && let Some(fallback) = &tb.empty_fallback_html
            {
                return Ok(fallback.to_string());
            }
            return Ok(String::new());
        }

        let mut out = String::with_capacity(fragment.size().saturating_mul(2).max(128));
        let mut joiner = FlatListJoiner::new();

        for index in skip..count {
            let child = fragment.child(index)?;
            let name = child.node_type().name();
            if let Some(list_spec) = self.html_options.flat_lists.get(name) {
                let mut inline_html = to_html(&self.serializer, child.content())?;
                if let Some(tb) = &self.html_options.trailing_break
                    && needs_trailing_break(&child)?
                {
                    inline_html.push_str(&tb.html);
                }
                joiner.push_item(&child, list_spec, inline_html)?;
                continue;
            }

            if !joiner.is_empty() {
                joiner.flush_into(&mut out);
            }

            if let Some(tb) = &self.html_options.trailing_break
                && needs_trailing_break(&child)?
            {
                self.write_node_with_trailing_break(&child, &tb.html, &mut out)?;
            } else {
                let mut writer = HtmlWriter::new();
                self.serializer
                    .write_fragment(&Fragment::from_node(child), &mut writer)?;
                out.push_str(&writer.finish());
            }
        }

        if !joiner.is_empty() {
            joiner.flush_into(&mut out);
        }

        Ok(out)
    }

    /// Render each top-level child of `doc` to HTML, skipping leaf children (producing `""`) and
    /// applying optional per-type leading child skips (`skip_first`) and wrapper prefix/suffix.
    pub fn to_html_children(
        &self,
        doc: &Node<'static>,
        skip_first: &FxHashMap<String, usize>,
        wrapper_prefix: &str,
        wrapper_suffix: &str,
    ) -> Result<Vec<String>> {
        let count = doc.child_count();
        let mut out = Vec::with_capacity(count);
        for index in 0..count {
            let child = doc.child(index)?;
            let node_type = child.node_type();
            if node_type.is_leaf() {
                out.push(String::new());
                continue;
            }
            let skip = skip_first.get(node_type.name()).copied().unwrap_or(0);
            let inner = self.to_html_fragment_from(child.content(), skip)?;
            if wrapper_prefix.is_empty() && wrapper_suffix.is_empty() {
                out.push(inner);
            } else {
                let mut wrapped = String::with_capacity(
                    wrapper_prefix.len() + inner.len() + wrapper_suffix.len(),
                );
                wrapped.push_str(wrapper_prefix);
                wrapped.push_str(&inner);
                wrapped.push_str(wrapper_suffix);
                out.push(wrapped);
            }
        }
        Ok(out)
    }

    fn write_node_with_trailing_break(
        &self,
        node: &Node<'static>,
        trailing_break_html: &str,
        out: &mut String,
    ) -> Result<()> {
        let Some(tmpl) = self.node_templates.get(node.node_type().name()) else {
            let mut writer = HtmlWriter::new();
            self.serializer
                .write_fragment(&Fragment::from_node(node.clone()), &mut writer)?;
            out.push_str(&writer.finish());
            return Ok(());
        };
        let attrs = node.attrs();
        let spec = tmpl.render(&attrs)?;
        let mut writer = HtmlWriter::new();
        Target::node(&mut writer, spec, node.attrs_view(), |writer| {
            self.serializer.write_fragment(node.content(), writer)?;
            writer.write_raw_html(trailing_break_html);
            Ok(())
        })?;
        out.push_str(&writer.finish());
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Attribute path lookup (supports both `"attr"` and dotted `"standard.code"`)
// ---------------------------------------------------------------------------

fn resolve_attr_path(attrs: &tarnish::Attrs<'_>, path: &str) -> Option<Value> {
    let mut parts = path.split('.');
    let root_key = parts.next()?;
    let root = attrs.get(root_key)?;
    let rest: Vec<&str> = parts.collect();
    if rest.is_empty() {
        return Some(root.to_value());
    }
    resolve_nested(root, &rest)
}

fn resolve_nested(mut current: ValueRef<'_>, path: &[&str]) -> Option<Value> {
    for &segment in path {
        let next = current
            .entries()
            .find(|(key, _)| *key == segment)
            .map(|(_, val)| val)?;
        current = next;
    }
    Some(current.to_value())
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
// toDOM compilation
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum TagTemplate {
    Literal(Box<str>),
    Interpolated {
        prefix: Box<str>,
        attr: Box<str>,
        suffix: Box<str>,
    },
}

impl TagTemplate {
    fn parse(raw: &str) -> Self {
        if let Some(start) = raw.find("${")
            && let Some(end_rel) = raw[start + 2..].find('}')
        {
            let end = start + 2 + end_rel;
            let attr = &raw[start + 2..end];
            if !attr.is_empty() {
                return Self::Interpolated {
                    prefix: raw[..start].into(),
                    attr: attr.into(),
                    suffix: raw[end + 1..].into(),
                };
            }
        }
        Self::Literal(raw.into())
    }

    fn render<'a>(&self, attrs: &tarnish::Attrs<'a>) -> Result<Cow<'a, str>> {
        match self {
            Self::Literal(tag) => Ok(Cow::Owned(tag.to_string())),
            Self::Interpolated {
                prefix,
                attr,
                suffix,
            } => {
                let val = attrs
                    .get(attr)
                    .map(|v| v.to_js_string())
                    .transpose()?
                    .unwrap_or(Cow::Borrowed(""));
                Ok(Cow::Owned(format!("{prefix}{val}{suffix}")))
            }
        }
    }
}

#[derive(Clone)]
enum StyleSource {
    Attr(Box<str>),
    Literal(Box<str>),
}

#[derive(Clone)]
struct StyleEntry {
    property: Box<str>,
    source: StyleSource,
}

#[derive(Clone)]
struct EnumClamp {
    allowed: Box<[Box<str>]>,
    default: Box<str>,
}

#[derive(Clone)]
enum AttrTemplate {
    Static {
        name: Box<str>,
        value: Value,
    },
    FromAttr {
        name: Box<str>,
        attr: Box<str>,
        as_json: bool,
        omit_default: Option<Value>,
        omit_false: bool,
        omit_empty: bool,
        empty_if_null: bool,
        clamp_enum: Option<EnumClamp>,
    },
    Style {
        name: Box<str>,
        entries: Box<[StyleEntry]>,
    },
    Conditional {
        name: Box<str>,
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
                        Cow::Owned(name.to_string()),
                        AttrValue::Owned(value.clone()),
                    );
                }
            }
            Self::FromAttr {
                name,
                attr,
                as_json,
                omit_default,
                omit_false,
                omit_empty,
                empty_if_null,
                clamp_enum,
            } => {
                let val = resolve_attr_path(attrs, attr);
                let Some(val) = val else {
                    if *empty_if_null {
                        out.set(Cow::Owned(name.to_string()), AttrValue::from(String::new()));
                    }
                    return Ok(());
                };
                if val.is_null() {
                    if *empty_if_null {
                        out.set(Cow::Owned(name.to_string()), AttrValue::from(String::new()));
                    }
                    return Ok(());
                }
                if *omit_false && !value_is_truthy(&val) {
                    return Ok(());
                }
                if *omit_empty && matches!(&val, Value::String(s) if s.is_empty()) {
                    return Ok(());
                }
                if let Some(default) = omit_default
                    && val == *default
                {
                    return Ok(());
                }
                if let Some(clamp) = clamp_enum {
                    let chosen = match &val {
                        Value::String(s)
                            if clamp
                                .allowed
                                .iter()
                                .any(|allowed| allowed.as_ref() == s.as_str()) =>
                        {
                            s.to_string()
                        }
                        _ => clamp.default.to_string(),
                    };
                    out.set(Cow::Owned(name.to_string()), AttrValue::from(chosen));
                    return Ok(());
                }
                if *as_json {
                    let encoded = json::to_string(&val);
                    out.set(Cow::Owned(name.to_string()), AttrValue::from(encoded));
                } else {
                    out.set(Cow::Owned(name.to_string()), AttrValue::Owned(val));
                }
            }
            Self::Style { name, entries } => {
                let mut has_dynamic_value = false;
                let mut parts: Vec<(&str, String)> = Vec::with_capacity(entries.len());
                for entry in entries.iter() {
                    match &entry.source {
                        StyleSource::Attr(attr) => {
                            if let Some(val) = resolve_attr_path(attrs, attr)
                                && !val.is_null()
                            {
                                let text = value_to_display_string(&val);
                                if !text.is_empty() {
                                    has_dynamic_value = true;
                                    parts.push((&entry.property, text));
                                }
                            }
                        }
                        StyleSource::Literal(lit) => {
                            parts.push((&entry.property, lit.to_string()));
                        }
                    }
                }
                let has_any_dynamic_spec = entries
                    .iter()
                    .any(|entry| matches!(entry.source, StyleSource::Attr(_)));
                if (!has_any_dynamic_spec || has_dynamic_value) && !parts.is_empty() {
                    let mut css = String::new();
                    for (prop, val) in parts {
                        if !css.is_empty() {
                            css.push_str("; ");
                        }
                        css.push_str(prop);
                        css.push_str(": ");
                        css.push_str(&val);
                    }
                    out.set(Cow::Owned(name.to_string()), AttrValue::from(css));
                }
            }
            Self::Conditional {
                name,
                attr,
                equals,
                then_val,
                else_val,
            } => {
                let matched = match (resolve_attr_path(attrs, attr), equals) {
                    (Some(val), Some(expected)) => val == *expected,
                    (None, Some(expected)) => expected.is_null(),
                    (Some(val), None) => value_is_truthy(&val),
                    (None, None) => false,
                };
                let chosen = if matched { then_val } else { else_val };
                if let Some(value) = chosen
                    && !value.is_null()
                {
                    out.set(
                        Cow::Owned(name.to_string()),
                        AttrValue::Owned(value.clone()),
                    );
                }
            }
        }
        Ok(())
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
enum SpecTemplate {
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
        then_branch: Box<SpecTemplate>,
        else_branch: Option<Box<SpecTemplate>>,
    },
    Element {
        tag: TagTemplate,
        attrs: Box<[AttrTemplate]>,
        children: Box<[SpecTemplate]>,
        is_wrapping: bool,
    },
}

impl SpecTemplate {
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
        let tag_str = arr
            .first()
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Type("toDOM array must start with a tag string".into()))?;
        let tag = TagTemplate::parse(tag_str);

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
                    return Ok(DomSpec::Value(val));
                }
                if let Some(fb) = fallback_attr
                    && let Some(val) = resolve_attr_path(attrs, fb)
                    && !val.is_null()
                {
                    return Ok(DomSpec::Value(val));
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
                let matched = match (resolve_attr_path(attrs, attr), equals) {
                    (Some(val), Some(expected)) => val == *expected,
                    (None, Some(expected)) => expected.is_null(),
                    (Some(val), None) => value_is_truthy(&val),
                    (None, None) => false,
                };
                if matched {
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
                        // Skip falsy conditional children without emitting empty text nodes.
                        if let Self::Conditional {
                            attr,
                            equals,
                            then_branch,
                            else_branch,
                        } = child
                        {
                            let matched = match (resolve_attr_path(attrs, attr), equals) {
                                (Some(val), Some(expected)) => val == *expected,
                                (None, Some(expected)) => expected.is_null(),
                                (Some(val), None) => value_is_truthy(&val),
                                (None, None) => false,
                            };
                            if matched {
                                rendered.push(then_branch.render(attrs)?);
                            } else if let Some(else_b) = else_branch {
                                rendered.push(else_b.render(attrs)?);
                            }
                        } else {
                            rendered.push(child.render(attrs)?);
                        }
                    }
                    Ok(DomSpec::element(tag_name, spec_attrs, rendered))
                }
            }
        }
    }
}

fn compile_attr_template(name: &str, value: &Value) -> Result<AttrTemplate> {
    if let Some(obj) = value.as_object() {
        if let Some(attr) = obj.get("$attr").and_then(Value::as_str) {
            let clamp_enum =
                if let Some(clamp_obj) = obj.get("clampEnum").and_then(Value::as_object) {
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
                    Some(EnumClamp {
                        allowed: allowed.into_boxed_slice(),
                        default,
                    })
                } else {
                    None
                };

            return Ok(AttrTemplate::FromAttr {
                name: name.into(),
                attr: attr.into(),
                as_json: obj.get("json").and_then(Value::as_bool).unwrap_or(false),
                omit_default: obj.get("omitDefault").cloned(),
                omit_false: obj
                    .get("omitFalse")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                omit_empty: obj
                    .get("omitEmpty")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                empty_if_null: obj
                    .get("emptyIfNull")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                clamp_enum,
            });
        }
        if let Some(style_obj) = obj.get("$style").and_then(Value::as_object) {
            let mut entries = Vec::with_capacity(style_obj.len());
            for (prop, entry_val) in style_obj {
                let source = if let Some(attr_name) = entry_val.as_str() {
                    StyleSource::Attr(attr_name.into())
                } else if let Some(lit) = entry_val
                    .as_object()
                    .and_then(|o| o.get("$lit"))
                    .and_then(Value::as_str)
                {
                    StyleSource::Literal(lit.into())
                } else {
                    return Err(Error::Type(
                        "$style entries must map CSS property to an attribute name or {$lit}"
                            .into(),
                    ));
                };
                entries.push(StyleEntry {
                    property: prop.as_str().into(),
                    source,
                });
            }
            return Ok(AttrTemplate::Style {
                name: name.into(),
                entries: entries.into_boxed_slice(),
            });
        }
        if let Some(cond_attr) = obj.get("$if").and_then(Value::as_str) {
            return Ok(AttrTemplate::Conditional {
                name: name.into(),
                attr: cond_attr.into(),
                equals: obj.get("eq").cloned(),
                then_val: obj.get("then").cloned(),
                else_val: obj.get("else").cloned(),
            });
        }
    }
    Ok(AttrTemplate::Static {
        name: name.into(),
        value: value.clone(),
    })
}

fn compile_serializer(
    schema: &Schema,
    to_dom_val: Option<&Value>,
) -> Result<(DomSerializer<HtmlNode>, FxHashMap<String, SpecTemplate>)> {
    let mut nodes: HashMap<String, NodeToDom<HtmlNode>> = HashMap::new();
    let mut marks: HashMap<String, MarkToDom<HtmlNode>> = HashMap::new();
    let mut node_templates: FxHashMap<String, SpecTemplate> = FxHashMap::default();

    if let Some(obj) = to_dom_val.and_then(Value::as_object) {
        if let Some(node_map) = obj.get("nodes").and_then(Value::as_object) {
            for (name, spec) in node_map {
                if schema.node_type(name.as_str()).is_none() {
                    return Err(Error::Range(format!(
                        "toDOM references unknown node type \"{name}\""
                    )));
                }
                let template = SpecTemplate::compile(spec)?;
                node_templates.insert(name.to_string(), template.clone());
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
                let template = SpecTemplate::compile(spec)?;
                let hook: MarkToDom<HtmlNode> = Arc::new(move |mark: &Mark<'_>, _inline: bool| {
                    let attrs = mark.attrs();
                    template.render(&attrs)
                });
                marks.insert(name.to_string(), hook);
            }
        }
    }

    Ok((DomSerializer::new(nodes, marks), node_templates))
}

// ---------------------------------------------------------------------------
// parseDOM compilation
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Coercion {
    String,
    Json,
    Int,
    Bool,
}

#[derive(Clone)]
struct AttrExtractor {
    target: Box<str>,
    source: ExtractorSource,
    coercion: Coercion,
    allowed: Option<Box<[Box<str>]>>,
    default: Option<Value>,
}

#[derive(Clone)]
enum ExtractorSource {
    Attr(Box<str>),
    AttrOrText(Box<str>),
    Style(Box<str>),
    Text,
    StyleValue,
    Const(Value),
}

impl AttrExtractor {
    fn parse(target: &str, spec: &Value) -> Result<Self> {
        let Some(obj) = spec.as_object() else {
            return Ok(Self {
                target: target.into(),
                source: ExtractorSource::Const(spec.clone()),
                coercion: Coercion::String,
                allowed: None,
                default: None,
            });
        };

        let source = if let Some(attr) = obj.get("attr").and_then(Value::as_str) {
            if obj
                .get("fallbackText")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                ExtractorSource::AttrOrText(attr.into())
            } else {
                ExtractorSource::Attr(attr.into())
            }
        } else if let Some(style) = obj.get("style").and_then(Value::as_str) {
            ExtractorSource::Style(style.into())
        } else if obj.get("text").and_then(Value::as_bool).unwrap_or(false) {
            ExtractorSource::Text
        } else if obj
            .get("styleValue")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            ExtractorSource::StyleValue
        } else if let Some(constant) = obj.get("const") {
            ExtractorSource::Const(constant.clone())
        } else {
            return Err(Error::Type(format!(
                "parseDOM extractor for \"{target}\" needs attr, style, text, styleValue, or const"
            )));
        };

        let coercion = if obj.get("json").and_then(Value::as_bool).unwrap_or(false) {
            Coercion::Json
        } else if obj.get("int").and_then(Value::as_bool).unwrap_or(false) {
            Coercion::Int
        } else if obj.get("bool").and_then(Value::as_bool).unwrap_or(false) {
            Coercion::Bool
        } else {
            Coercion::String
        };

        let allowed = obj.get("enum").and_then(Value::as_array).map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(Into::into)
                .collect::<Vec<Box<str>>>()
                .into_boxed_slice()
        });

        Ok(Self {
            target: target.into(),
            source,
            coercion,
            allowed,
            default: obj.get("default").cloned(),
        })
    }

    fn coerce(&self, raw: Option<String>) -> Result<Value> {
        let Some(text) = raw else {
            return Ok(self.default.clone().unwrap_or(Value::Null));
        };
        match self.coercion {
            Coercion::Json => json::from_str(&text).map_err(|_| {
                Error::Other(format!("Invalid JSON in attribute \"{}\"", self.target))
            }),
            Coercion::Int => Ok(text
                .trim()
                .parse::<i64>()
                .map(|n| Value::Number(n.into()))
                .unwrap_or_else(|_| self.default.clone().unwrap_or(Value::Null))),
            Coercion::Bool => Ok(Value::Bool(matches!(text.trim(), "true" | "1" | ""))),
            Coercion::String => {
                if let Some(allowed) = &self.allowed
                    && !allowed
                        .iter()
                        .any(|candidate| candidate.as_ref() == text.as_str())
                {
                    return Ok(self.default.clone().unwrap_or(Value::Null));
                }
                Ok(Value::String(text.into()))
            }
        }
    }

    fn extract_element(&self, element: &HtmlNode) -> Result<Value> {
        match &self.source {
            ExtractorSource::Const(val) => Ok(val.clone()),
            ExtractorSource::Attr(name) => self.coerce(element.attribute(name)),
            ExtractorSource::AttrOrText(name) => {
                let raw = element
                    .attribute(name)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        let text = element_text_content(element);
                        (!text.is_empty()).then_some(text)
                    });
                self.coerce(raw)
            }
            ExtractorSource::Style(prop) => {
                let val = element.style_value(prop);
                self.coerce((!val.is_empty()).then_some(val))
            }
            ExtractorSource::Text => {
                let text = element_text_content(element);
                self.coerce((!text.is_empty()).then_some(text))
            }
            ExtractorSource::StyleValue => Ok(self.default.clone().unwrap_or(Value::Null)),
        }
    }

    fn extract_style(&self, style_val: &str) -> Result<Value> {
        match &self.source {
            ExtractorSource::Const(val) => Ok(val.clone()),
            ExtractorSource::StyleValue => self.coerce(Some(style_val.to_owned())),
            _ => Ok(self.default.clone().unwrap_or(Value::Null)),
        }
    }
}

fn element_text_content(node: &HtmlNode) -> String {
    let mut out = String::new();
    collect_text(node, &mut out);
    out
}

fn collect_text(node: &HtmlNode, out: &mut String) {
    stack::grow(|| {
        let dom = node.dom();
        let mut cursor = dom.first_child(node).ok().flatten();
        while let Some(child) = cursor {
            match dom.kind(&child) {
                Ok(NodeKind::Text) => {
                    if let Ok(text) = dom.text(&child) {
                        out.push_str(text.as_str().unwrap_or(""));
                    }
                }
                Ok(NodeKind::Element) => collect_text(&child, out),
                _ => {}
            }
            cursor = dom.next_sibling(&child).ok().flatten();
        }
    });
}

fn compile_parser(schema: &Schema, parse_dom_val: Option<&Value>) -> Result<DomParser<HtmlNode>> {
    let obj = parse_dom_val.and_then(Value::as_object);
    let mark_map = obj.and_then(|o| o.get("marks")).and_then(Value::as_object);
    let node_map = obj.and_then(|o| o.get("nodes")).and_then(Value::as_object);

    let mut marks = Vec::with_capacity(schema.mark_types().len());
    for mark_type in schema.mark_types() {
        let mut rules = Vec::new();
        if let Some(arr) = mark_map
            .and_then(|map| map.get(mark_type.name()))
            .and_then(Value::as_array)
        {
            rules.reserve(arr.len());
            for rule_val in arr {
                rules.push(compile_parse_rule(rule_val)?);
            }
        }
        marks.push(rules);
    }

    let mut nodes = Vec::with_capacity(schema.node_types().len());
    for node_type in schema.node_types() {
        let mut rules = Vec::new();
        if let Some(arr) = node_map
            .and_then(|map| map.get(node_type.name()))
            .and_then(Value::as_array)
        {
            rules.reserve(arr.len());
            for rule_val in arr {
                rules.push(compile_parse_rule(rule_val)?);
            }
        }
        nodes.push(rules);
    }

    DomParser::from_schema(schema.clone(), marks, nodes)
}

fn compile_parse_rule(val: &Value) -> Result<ParseRule<HtmlNode>> {
    let obj = val
        .as_object()
        .ok_or_else(|| Error::Type("parseDOM rule must be a JSON object".into()))?;

    let is_tag = obj.contains_key("tag");
    let is_style = obj.contains_key("style");
    if is_tag == is_style {
        return Err(Error::Type(
            "parseDOM rule must have exactly one of \"tag\" or \"style\"".into(),
        ));
    }

    if let Some(tag_str) = obj.get("tag").and_then(Value::as_str) {
        let mut tag_rule = TagRule::new(tag_str);
        if let Some(skip) = obj.get("skip").and_then(Value::as_bool) {
            tag_rule.element.skip = skip;
        }
        if let Some(close_parent) = obj.get("closeParent").and_then(Value::as_bool) {
            tag_rule.element.close_parent = close_parent;
        }
        if let Some(selector) = obj.get("contentElement").and_then(Value::as_str) {
            tag_rule.element.content =
                Content::Element(ContentElement::Selector(selector.to_owned()));
        }
        if let Some(preserve_ws) = obj.get("preserveWhitespace") {
            tag_rule.element.preserve_whitespace = match preserve_ws {
                Value::Bool(true) => Some(PreserveWhitespace::Yes),
                Value::Bool(false) => Some(PreserveWhitespace::No),
                Value::String(s) if s.as_str() == "full" => Some(PreserveWhitespace::Full),
                _ => None,
            };
        }
        if let Some(get_attrs) = obj.get("getAttrs").and_then(Value::as_object) {
            let require: Vec<String> = get_attrs
                .get("requireAttr")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let forbid: Vec<String> = get_attrs
                .get("forbidAttr")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let mut extractors = Vec::new();
            if let Some(ext_map) = get_attrs.get("extract").and_then(Value::as_object) {
                extractors.reserve(ext_map.len());
                for (key, value) in ext_map {
                    extractors.push(AttrExtractor::parse(key, value)?);
                }
            }
            tag_rule.get_attrs = Some(Arc::new(move |element: &HtmlNode| {
                for req in &require {
                    if !element.has_attribute(req) {
                        return Ok(GetAttrsResult::Reject);
                    }
                }
                for forbidden in &forbid {
                    if element.has_attribute(forbidden) {
                        return Ok(GetAttrsResult::Reject);
                    }
                }
                if extractors.is_empty() {
                    return Ok(GetAttrsResult::Defaults);
                }
                let mut map = json::Map::new();
                for extractor in &extractors {
                    map.insert(
                        extractor.target.as_ref().into(),
                        extractor.extract_element(element)?,
                    );
                }
                Ok(GetAttrsResult::Attrs(map))
            }));
        }

        let mut rule = Rule::new(tag_rule);
        apply_common_rule_fields(&mut rule, obj);
        Ok(ParseRule::Tag(rule))
    } else {
        let style_str = obj
            .get("style")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Type("parseDOM \"style\" must be a string".into()))?;
        let mut style_rule = StyleRule::new(style_str);
        if let Some(get_attrs) = obj.get("getAttrs").and_then(Value::as_object) {
            let mut extractors = Vec::new();
            if let Some(ext_map) = get_attrs.get("extract").and_then(Value::as_object) {
                extractors.reserve(ext_map.len());
                for (key, value) in ext_map {
                    extractors.push(AttrExtractor::parse(key, value)?);
                }
            }
            style_rule.get_attrs = Some(Arc::new(move |val: &str| {
                if extractors.is_empty() {
                    return Ok(GetAttrsResult::Defaults);
                }
                let mut map = json::Map::new();
                for extractor in &extractors {
                    map.insert(
                        extractor.target.as_ref().into(),
                        extractor.extract_style(val)?,
                    );
                }
                Ok(GetAttrsResult::Attrs(map))
            }));
        }

        let mut rule = Rule::new(style_rule);
        apply_common_rule_fields(&mut rule, obj);
        Ok(ParseRule::Style(rule))
    }
}

fn apply_common_rule_fields<K>(rule: &mut Rule<K>, obj: &json::Map) {
    if let Some(priority) = obj.get("priority").and_then(Value::as_f64) {
        rule.priority = Some(priority);
    }
    if let Some(consuming) = obj.get("consuming").and_then(Value::as_bool) {
        rule.consuming = consuming;
    }
    if let Some(context) = obj.get("context").and_then(Value::as_str) {
        rule.context = Some(context.to_owned());
    }
    if let Some(ignore) = obj.get("ignore").and_then(Value::as_bool) {
        rule.ignore = ignore;
    }
    if let Some(attrs) = obj.get("attrs").and_then(Value::as_object) {
        rule.attrs = Some(attrs.clone());
    }
}

#[cfg(test)]
mod tests {
    use rustc_hash::FxHashMap;
    use tarnish::{Node, Value, json};

    use super::DynamicHtml;

    fn sample_spec() -> Value {
        json::json!({
            "schema": {
                "nodes": {
                    "doc": { "content": "block+" },
                    "paragraph": { "group": "block", "content": "inline*" },
                    "heading": {
                        "group": "block",
                        "content": "inline*",
                        "attrs": { "level": { "default": 1 } }
                    },
                    "hardBreak": { "group": "inline", "inline": true },
                    "linkInline": {
                        "group": "inline",
                        "inline": true,
                        "atom": true,
                        "attrs": {
                            "url": { "default": "" },
                            "title": { "default": null }
                        }
                    },
                    "standard": {
                        "group": "block",
                        "attrs": {
                            "standard": { "default": {} },
                            "emphasisLevel": { "default": null }
                        }
                    },
                    "flatListItemUnordered": {
                        "group": "block",
                        "content": "inline*",
                        "attrs": { "indent": { "hasDefault": true } }
                    },
                    "flatListItemTask": {
                        "group": "block",
                        "content": "inline*",
                        "attrs": {
                            "indent": { "hasDefault": true },
                            "checked": { "default": false }
                        }
                    },
                    "text": { "group": "inline" }
                },
                "marks": {
                    "strong": {},
                    "link": { "attrs": { "href": {} } },
                    "highlight": { "attrs": { "color": { "default": null } } }
                }
            },
            "toDOM": {
                "nodes": {
                    "paragraph": ["p", 0],
                    "heading": ["h${level}", 0],
                    "hardBreak": ["br"],
                    "linkInline": [
                        "a",
                        { "href": { "$attr": "url" } },
                        { "$text": "title", "$fallbackAttr": "url" }
                    ],
                    "standard": [
                        "div",
                        {
                            "class": "standard-row",
                            "data-standard": { "$attr": "standard", "json": true },
                            "data-emphasis-level": { "$attr": "emphasisLevel" }
                        },
                        { "$if": "emphasisLevel", "eq": "STARRED", "then": ["span", { "class": "standard-star" }, "★ "] },
                        ["span", { "class": "standard-code" }, { "$text": "standard.code", "$fallback": "" }],
                        ["span", {}, { "$text": "standard.statement", "$fallback": "" }],
                        [
                            "span",
                            { "class": "standard-set-info" },
                            {
                                "$concat": [
                                    { "$text": "standard.jurisdiction", "$fallback": "" },
                                    ". ",
                                    { "$text": "standard.subject", "$fallback": "" },
                                    ". ",
                                    { "$text": "standard.grades", "$fallback": "" }
                                ]
                            }
                        ]
                    ],
                    "flatListItemUnordered": ["li", 0],
                    "flatListItemTask": ["li", 0]
                },
                "marks": {
                    "strong": ["strong", 0],
                    "link": ["a", { "href": { "$attr": "href" } }, 0],
                    "highlight": [
                        "mark",
                        {
                            "data-color": { "$attr": "color" },
                            "style": {
                                "$style": {
                                    "background-color": "color",
                                    "color": { "$lit": "inherit" }
                                }
                            }
                        },
                        0
                    ]
                }
            },
            "parseDOM": {
                "nodes": {
                    "paragraph": [{ "tag": "p" }],
                    "heading": [
                        { "tag": "h1", "attrs": { "level": 1 } },
                        { "tag": "h2", "attrs": { "level": 2 } }
                    ]
                },
                "marks": {
                    "strong": [{ "tag": "strong" }, { "tag": "b" }],
                    "link": [{
                        "tag": "a[href]",
                        "getAttrs": {
                            "forbidAttr": ["data-ignore"],
                            "extract": { "href": { "attr": "href" } }
                        }
                    }],
                    "highlight": [{
                        "tag": "mark",
                        "getAttrs": {
                            "extract": { "color": { "style": "background-color" } }
                        }
                    }]
                }
            },
            "htmlOptions": {
                "trailingBreak": {
                    "html": "<br data-external-trailing-break=\"\">",
                    "emptyFallbackHtml": "<p><br data-external-trailing-break=\"\"></p>"
                },
                "flatLists": {
                    "flatListItemUnordered": { "tag": "ul", "listStyleType": "disc", "task": false },
                    "flatListItemTask": { "tag": "ul", "listStyleType": "none", "task": true }
                }
            }
        })
    }

    #[test]
    fn round_trips_dynamic_html_without_app_rust() {
        let html_engine = DynamicHtml::from_json(&sample_spec()).expect("compile dynamic html");
        let input = r#"<h2>Title</h2><p>Read <b>carefully</b> and visit <a href="https://example.com">docs</a>.</p>"#;
        let doc = html_engine.parse_html(input).expect("parse html");
        let out = html_engine.to_html(&doc).expect("to html");
        assert_eq!(
            out,
            r#"<h2>Title</h2><p>Read <strong>carefully</strong> and visit <a href="https://example.com">docs</a>.</p>"#
        );
    }

    #[test]
    fn respects_forbid_attr_and_style_templates_with_static_literal() {
        let html_engine = DynamicHtml::from_json(&sample_spec()).expect("compile dynamic html");
        let input = r#"<p><a href="https://x.test" data-ignore="1">plain</a> <mark style="background-color: yellow">hi</mark></p>"#;
        let doc = html_engine.parse_html(input).expect("parse html");
        let out = html_engine.to_html(&doc).expect("to html");
        assert_eq!(
            out,
            r#"<p>plain <mark data-color="yellow" style="background-color: yellow; color: inherit;">hi</mark></p>"#
        );
    }

    #[test]
    fn renders_flat_list_indent_jumps_tasks_standards_and_trailing_breaks() {
        let engine = DynamicHtml::from_json(&sample_spec()).expect("compile");
        let doc = Node::from_json(
            engine.schema(),
            &json::json!({
                "type": "doc",
                "content": [
                    { "type": "paragraph" },
                    { "type": "paragraph", "content": [{ "type": "linkInline", "attrs": { "url": "https://ex.com", "title": null } }] },
                    { "type": "standard", "attrs": {
                        "standard": { "id": "s1", "code": "CC.1", "statement": "Learn", "jurisdiction": "US", "subject": "Math", "grades": "3" },
                        "emphasisLevel": "STARRED"
                    }},
                    { "type": "flatListItemUnordered", "content": [{ "type": "text", "text": "top0" }] },
                    { "type": "flatListItemUnordered", "attrs": { "indent": 2 }, "content": [{ "type": "text", "text": "jump2" }] },
                    { "type": "flatListItemUnordered", "content": [{ "type": "text", "text": "back0" }] },
                    { "type": "flatListItemTask", "attrs": { "checked": true }, "content": [
                        { "type": "text", "text": "A & B" },
                        { "type": "linkInline", "attrs": { "url": "https://x.com", "title": "X" } }
                    ]},
                    { "type": "flatListItemTask", "attrs": { "checked": false } }
                ]
            }),
        )
        .expect("doc");

        let html = engine
            .to_html_fragment_from(doc.content(), 0)
            .expect("html");
        assert!(
            html.contains(r#"<p><br data-external-trailing-break=""></p>"#),
            "got: {html}"
        );
        assert!(html.contains(r#"<p><a href="https://ex.com">https://ex.com</a><br data-external-trailing-break=""></p>"#), "got: {html}");
        assert!(html.contains(r#"<span class="standard-star">★ </span><span class="standard-code">CC.1</span><span>Learn</span><span class="standard-set-info">US. Math. 3</span>"#), "got: {html}");
        assert!(html.contains(r#"<ul style="margin-bottom: 0; list-style-type: disc;"><li>top0</li><li>back0</li></ul><ul style="margin-bottom: 0; list-style-type: disc;"><li>jump2</li></ul>"#), "got: {html}");
        assert!(
            html.contains(r#"aria-label="Task item checkbox for A &amp; B""#),
            "got: {html}"
        );
        assert!(
            html.contains(r#"aria-label="Task item checkbox for empty task item""#),
            "got: {html}"
        );

        // Verify to_html_children works cleanly with empty skip_first map
        let children = engine
            .to_html_children(&doc, &FxHashMap::default(), "", "")
            .expect("children");
        assert_eq!(children.len(), 8);
    }
}
