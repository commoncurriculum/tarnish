//! Runtime-compiled [`DomParser`] and [`DomSerializer`] from declarative JSON specs.
//!
//! Instead of compiling application-specific Rust closures for every ProseMirror schema or
//! Tiptap extension, an application passes its schema, `toDOM` templates, and `parseDOM`
//! rules as JSON at boot (for example, introspected directly from its JavaScript schema) and
//! gets a compiled, `Send + Sync` [`DynamicHtml`] backed by `tarnish_html::HtmlWriter` and
//! `html5ever`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use tarnish::dom::{
    AttrValue, Content, ContentElement, Dom, DomParser, DomSerializer, DomSpec, GetAttrsResult,
    MarkToDom, NodeKind, NodeToDom, ParseOptions, ParseRule, PreserveWhitespace, Rule, SpecAttrs,
    StyleRule, TagRule,
};
use tarnish::{Error, Fragment, Mark, Node, Result, Schema, Value, api, json};

use crate::{HtmlNode, parse_html, to_html};

/// A runtime-compiled HTML parser and DOM-less HTML serializer for a ProseMirror schema.
pub struct DynamicHtml {
    schema: Schema,
    parser: DomParser<HtmlNode>,
    serializer: DomSerializer<HtmlNode>,
}

impl DynamicHtml {
    /// Compile a [`DynamicHtml`] from a declarative JSON specification:
    ///
    /// ```json
    /// {
    ///   "schema": { "nodes": { ... }, "marks": { ... } },
    ///   "toDOM": { "nodes": { "paragraph": ["p", 0] }, "marks": { "strong": ["strong", 0] } },
    ///   "parseDOM": { "nodes": { "paragraph": [{"tag": "p"}] }, "marks": { "strong": [{"tag": "strong"}] } }
    /// }
    /// ```
    pub fn from_json(spec: &Value) -> Result<Self> {
        let obj = spec
            .as_object()
            .ok_or_else(|| Error::Type("DynamicHtml spec must be a JSON object".into()))?;

        let schema_val = obj
            .get("schema")
            .ok_or_else(|| Error::Range("DynamicHtml spec requires a \"schema\" field".into()))?;
        let schema = api::schema(schema_val)?;

        let serializer = compile_serializer(&schema, obj.get("toDOM"))?;
        let parser = compile_parser(&schema, obj.get("parseDOM"))?;

        Ok(DynamicHtml {
            schema,
            parser,
            serializer,
        })
    }

    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    pub fn parser(&self) -> &DomParser<HtmlNode> {
        &self.parser
    }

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

    /// Serialize a ProseMirror fragment starting at child index `skip` without copying a new fragment.
    pub fn to_html_fragment_from(
        &self,
        fragment: &Fragment<'static>,
        skip: usize,
    ) -> Result<String> {
        crate::to_html_from(&self.serializer, fragment, skip)
    }
}

// ---------------------------------------------------------------------------
// toDOM compilation
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum TagTemplate {
    Literal(String),
    Interpolated {
        prefix: String,
        attr: String,
        suffix: String,
    },
}

impl TagTemplate {
    fn parse(raw: &str) -> Self {
        if let Some(start) = raw.find("${")
            && let Some(end_rel) = raw[start + 2..].find('}')
        {
            let end = start + 2 + end_rel;
            let attr = raw[start + 2..end].to_owned();
            if !attr.is_empty() {
                return TagTemplate::Interpolated {
                    prefix: raw[..start].to_owned(),
                    attr,
                    suffix: raw[end + 1..].to_owned(),
                };
            }
        }
        TagTemplate::Literal(raw.to_owned())
    }

    fn render<'a>(&'a self, attrs: &tarnish::Attrs<'a>) -> Result<Cow<'a, str>> {
        match self {
            TagTemplate::Literal(s) => Ok(Cow::Borrowed(s.as_str())),
            TagTemplate::Interpolated {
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
enum AttrTemplate {
    Static {
        name: String,
        value: Value,
    },
    FromAttr {
        name: String,
        attr: String,
        as_json: bool,
        omit_default: Option<Value>,
        omit_false: bool,
    },
    Style {
        name: String,
        entries: Vec<(String, String)>,
    },
    Conditional {
        name: String,
        attr: String,
        then_val: Option<Value>,
        else_val: Option<Value>,
    },
}

impl AttrTemplate {
    fn apply<'a>(&self, attrs: &tarnish::Attrs<'a>, out: &mut SpecAttrs<'a>) -> Result<()> {
        match self {
            AttrTemplate::Static { name, value } => {
                if !value.is_null() {
                    out.set(Cow::Owned(name.clone()), AttrValue::Owned(value.clone()));
                }
            }
            AttrTemplate::FromAttr {
                name,
                attr,
                as_json,
                omit_default,
                omit_false,
            } => {
                let Some(val) = attrs.get(attr) else {
                    return Ok(());
                };
                if val.is_null() {
                    return Ok(());
                }
                if *omit_false && !val.truthy() {
                    return Ok(());
                }
                if let Some(default) = omit_default
                    && val.to_value() == *default
                {
                    return Ok(());
                }
                if *as_json {
                    let s = json::to_string(&val.to_value());
                    out.set(Cow::Owned(name.clone()), AttrValue::from(s));
                } else {
                    out.set(Cow::Owned(name.clone()), AttrValue::Owned(val.to_value()));
                }
            }
            AttrTemplate::Style { name, entries } => {
                let mut css = String::new();
                for (prop, attr) in entries {
                    if let Some(val) = attrs.get(attr)
                        && !val.is_null()
                    {
                        let s = val.to_js_string()?;
                        if !s.is_empty() {
                            if !css.is_empty() {
                                css.push_str("; ");
                            }
                            css.push_str(prop);
                            css.push_str(": ");
                            css.push_str(&s);
                        }
                    }
                }
                if !css.is_empty() {
                    out.set(Cow::Owned(name.clone()), AttrValue::from(css));
                }
            }
            AttrTemplate::Conditional {
                name,
                attr,
                then_val,
                else_val,
            } => {
                let truthy = attrs.get(attr).is_some_and(|v| v.truthy());
                let chosen = if truthy { then_val } else { else_val };
                if let Some(v) = chosen
                    && !v.is_null()
                {
                    out.set(Cow::Owned(name.clone()), AttrValue::Owned(v.clone()));
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
enum SpecTemplate {
    Hole,
    Text(String),
    AttrText {
        attr: String,
        fallback_attr: Option<String>,
        fallback_lit: Option<String>,
    },
    Element {
        tag: TagTemplate,
        attrs: Vec<AttrTemplate>,
        children: Vec<SpecTemplate>,
        is_wrapping: bool,
    },
}

impl SpecTemplate {
    fn compile(val: &Value) -> Result<Self> {
        if let Some(n) = val.as_f64()
            && n == 0.0
        {
            return Ok(SpecTemplate::Hole);
        }
        if let Some(s) = val.as_str() {
            return Ok(SpecTemplate::Text(s.to_owned()));
        }
        if let Some(obj) = val.as_object()
            && let Some(attr) = obj.get("$text").and_then(Value::as_str)
        {
            let fallback_attr = obj
                .get("$fallbackAttr")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let fallback_lit = obj
                .get("$fallback")
                .and_then(Value::as_str)
                .map(str::to_owned);
            return Ok(SpecTemplate::AttrText {
                attr: attr.to_owned(),
                fallback_attr,
                fallback_lit,
            });
        }
        let arr = val.as_array().ok_or_else(|| {
            Error::Type("toDOM template must be an array, 0, string, or {$text}".into())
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
        {
            for (k, v) in attr_obj {
                attrs.push(compile_attr_template(k, v)?);
            }
            child_start = 2;
        }

        let mut children = Vec::with_capacity(arr.len().saturating_sub(child_start));
        for item in &arr[child_start..] {
            children.push(SpecTemplate::compile(item)?);
        }
        let is_wrapping = children.len() == 1 && matches!(children[0], SpecTemplate::Hole);

        Ok(SpecTemplate::Element {
            tag,
            attrs,
            children,
            is_wrapping,
        })
    }

    fn render<'a>(&self, attrs: &tarnish::Attrs<'a>) -> Result<DomSpec<'a, HtmlNode>> {
        match self {
            SpecTemplate::Hole => Ok(DomSpec::Hole),
            SpecTemplate::Text(s) => Ok(DomSpec::Text(Cow::Owned(s.clone()))),
            SpecTemplate::AttrText {
                attr,
                fallback_attr,
                fallback_lit,
            } => {
                if let Some(v) = attrs.get(attr)
                    && !v.is_null()
                {
                    return Ok(DomSpec::Value(v.to_value()));
                }
                if let Some(fb) = fallback_attr
                    && let Some(v) = attrs.get(fb)
                    && !v.is_null()
                {
                    return Ok(DomSpec::Value(v.to_value()));
                }
                Ok(DomSpec::Text(Cow::Owned(
                    fallback_lit.clone().unwrap_or_default(),
                )))
            }
            SpecTemplate::Element {
                tag,
                attrs: attr_templates,
                children,
                is_wrapping,
            } => {
                let tag_name = Cow::Owned(tag.render(attrs)?.into_owned());
                let mut spec_attrs = SpecAttrs::new();
                for t in attr_templates {
                    t.apply(attrs, &mut spec_attrs)?;
                }
                if *is_wrapping {
                    Ok(DomSpec::wrapping(tag_name, spec_attrs))
                } else {
                    let mut rendered = Vec::with_capacity(children.len());
                    for child in children {
                        rendered.push(child.render(attrs)?);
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
            return Ok(AttrTemplate::FromAttr {
                name: name.to_owned(),
                attr: attr.to_owned(),
                as_json: obj.get("json").and_then(Value::as_bool).unwrap_or(false),
                omit_default: obj.get("omitDefault").cloned(),
                omit_false: obj
                    .get("omitFalse")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            });
        }
        if let Some(style_obj) = obj.get("$style").and_then(Value::as_object) {
            let mut entries = Vec::with_capacity(style_obj.len());
            for (prop, attr_val) in style_obj {
                let attr_name = attr_val.as_str().ok_or_else(|| {
                    Error::Type("$style entries must map CSS property to attribute name".into())
                })?;
                entries.push((prop.to_string(), attr_name.to_owned()));
            }
            return Ok(AttrTemplate::Style {
                name: name.to_owned(),
                entries,
            });
        }
        if let Some(cond_attr) = obj.get("$if").and_then(Value::as_str) {
            return Ok(AttrTemplate::Conditional {
                name: name.to_owned(),
                attr: cond_attr.to_owned(),
                then_val: obj.get("then").cloned(),
                else_val: obj.get("else").cloned(),
            });
        }
    }
    Ok(AttrTemplate::Static {
        name: name.to_owned(),
        value: value.clone(),
    })
}

fn compile_serializer(
    schema: &Schema,
    to_dom_val: Option<&Value>,
) -> Result<DomSerializer<HtmlNode>> {
    let mut nodes: HashMap<String, NodeToDom<HtmlNode>> = HashMap::new();
    let mut marks: HashMap<String, MarkToDom<HtmlNode>> = HashMap::new();

    if let Some(obj) = to_dom_val.and_then(Value::as_object) {
        if let Some(node_map) = obj.get("nodes").and_then(Value::as_object) {
            for (name, spec) in node_map {
                if schema.node_type(name.as_str()).is_none() {
                    return Err(Error::Range(format!(
                        "toDOM references unknown node type \"{name}\""
                    )));
                }
                let tmpl = Arc::new(SpecTemplate::compile(spec)?);
                let hook: NodeToDom<HtmlNode> = Arc::new(move |node: &Node<'_>| {
                    let attrs = node.attrs();
                    tmpl.render(&attrs)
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
                let tmpl = Arc::new(SpecTemplate::compile(spec)?);
                let hook: MarkToDom<HtmlNode> = Arc::new(move |mark: &Mark<'_>, _inline: bool| {
                    let attrs = mark.attrs();
                    tmpl.render(&attrs)
                });
                marks.insert(name.to_string(), hook);
            }
        }
    }

    Ok(DomSerializer::new(nodes, marks))
}

// ---------------------------------------------------------------------------
// parseDOM compilation
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct AttrExtractor {
    target: String,
    source: ExtractorSource,
    as_json: bool,
    as_int: bool,
    as_bool: bool,
    allowed: Option<Vec<String>>,
    default: Option<Value>,
}

#[derive(Clone)]
enum ExtractorSource {
    Attr(String),
    AttrOrText(String),
    Style(String),
    Text,
    StyleValue,
    Const(Value),
}

impl AttrExtractor {
    fn parse(target: &str, spec: &Value) -> Result<Self> {
        let Some(obj) = spec.as_object() else {
            return Ok(AttrExtractor {
                target: target.to_owned(),
                source: ExtractorSource::Const(spec.clone()),
                as_json: false,
                as_int: false,
                as_bool: false,
                allowed: None,
                default: None,
            });
        };

        let source = if let Some(a) = obj.get("attr").and_then(Value::as_str) {
            if obj
                .get("fallbackText")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                ExtractorSource::AttrOrText(a.to_owned())
            } else {
                ExtractorSource::Attr(a.to_owned())
            }
        } else if let Some(s) = obj.get("style").and_then(Value::as_str) {
            ExtractorSource::Style(s.to_owned())
        } else if obj.get("text").and_then(Value::as_bool).unwrap_or(false) {
            ExtractorSource::Text
        } else if obj
            .get("styleValue")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            ExtractorSource::StyleValue
        } else if let Some(c) = obj.get("const") {
            ExtractorSource::Const(c.clone())
        } else {
            return Err(Error::Type(format!(
                "parseDOM extractor for \"{target}\" needs attr, style, text, styleValue, or const"
            )));
        };

        let allowed = obj.get("enum").and_then(Value::as_array).map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        });

        Ok(AttrExtractor {
            target: target.to_owned(),
            source,
            as_json: obj.get("json").and_then(Value::as_bool).unwrap_or(false),
            as_int: obj.get("int").and_then(Value::as_bool).unwrap_or(false),
            as_bool: obj.get("bool").and_then(Value::as_bool).unwrap_or(false),
            allowed,
            default: obj.get("default").cloned(),
        })
    }

    fn coerce(&self, raw: Option<String>) -> Result<Value> {
        let Some(s) = raw else {
            return Ok(self.default.clone().unwrap_or(Value::Null));
        };
        if self.as_json {
            return json::from_str(&s).map_err(|_| {
                Error::Other(format!("Invalid JSON in attribute \"{}\"", self.target))
            });
        }
        if self.as_int {
            return Ok(s
                .trim()
                .parse::<i64>()
                .map(|n| Value::Number(n.into()))
                .unwrap_or_else(|_| self.default.clone().unwrap_or(Value::Null)));
        }
        if self.as_bool {
            let b = matches!(s.trim(), "true" | "1" | "");
            return Ok(Value::Bool(b));
        }
        if let Some(allowed) = &self.allowed
            && !allowed.iter().any(|v| v == &s)
        {
            return Ok(self.default.clone().unwrap_or(Value::Null));
        }
        Ok(Value::String(s.into()))
    }

    fn extract_element(&self, el: &HtmlNode) -> Result<Value> {
        match &self.source {
            ExtractorSource::Const(v) => Ok(v.clone()),
            ExtractorSource::Attr(name) => self.coerce(el.attribute(name)),
            ExtractorSource::AttrOrText(name) => {
                let raw = el.attribute(name).filter(|s| !s.is_empty()).or_else(|| {
                    let t = element_text_content(el);
                    (!t.is_empty()).then_some(t)
                });
                self.coerce(raw)
            }
            ExtractorSource::Style(prop) => {
                let v = el.style_value(prop);
                self.coerce((!v.is_empty()).then_some(v))
            }
            ExtractorSource::Text => {
                let t = element_text_content(el);
                self.coerce((!t.is_empty()).then_some(t))
            }
            ExtractorSource::StyleValue => Ok(self.default.clone().unwrap_or(Value::Null)),
        }
    }

    fn extract_style(&self, style_val: &str) -> Result<Value> {
        match &self.source {
            ExtractorSource::Const(v) => Ok(v.clone()),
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
    let dom = node.dom();
    let mut cur = dom.first_child(node).ok().flatten();
    while let Some(child) = cur {
        match dom.kind(&child) {
            Ok(NodeKind::Text) => {
                if let Ok(t) = dom.text(&child) {
                    out.push_str(t.as_str().unwrap_or(""));
                }
            }
            Ok(NodeKind::Element) => collect_text(&child, out),
            _ => {}
        }
        cur = dom.next_sibling(&child).ok().flatten();
    }
}

fn compile_parser(schema: &Schema, parse_dom_val: Option<&Value>) -> Result<DomParser<HtmlNode>> {
    let obj = parse_dom_val.and_then(Value::as_object);
    let mark_map = obj.and_then(|o| o.get("marks")).and_then(Value::as_object);
    let node_map = obj.and_then(|o| o.get("nodes")).and_then(Value::as_object);

    let mut marks = Vec::with_capacity(schema.mark_types().len());
    for mark_type in schema.mark_types() {
        let mut rules = Vec::new();
        if let Some(arr) = mark_map
            .and_then(|m| m.get(mark_type.name()))
            .and_then(Value::as_array)
        {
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
            .and_then(|m| m.get(node_type.name()))
            .and_then(Value::as_array)
        {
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
        if let Some(cp) = obj.get("closeParent").and_then(Value::as_bool) {
            tag_rule.element.close_parent = cp;
        }
        if let Some(sel) = obj.get("contentElement").and_then(Value::as_str) {
            tag_rule.element.content = Content::Element(ContentElement::Selector(sel.to_owned()));
        }
        if let Some(pw) = obj.get("preserveWhitespace") {
            tag_rule.element.preserve_whitespace = match pw {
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
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let forbid: Vec<String> = get_attrs
                .get("forbidAttr")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let mut extractors = Vec::new();
            if let Some(ext_map) = get_attrs.get("extract").and_then(Value::as_object) {
                for (k, v) in ext_map {
                    extractors.push(AttrExtractor::parse(k, v)?);
                }
            }
            tag_rule.get_attrs = Some(Arc::new(move |el: &HtmlNode| {
                for req in &require {
                    if !el.has_attribute(req) {
                        return Ok(GetAttrsResult::Reject);
                    }
                }
                for forb in &forbid {
                    if el.has_attribute(forb) {
                        return Ok(GetAttrsResult::Reject);
                    }
                }
                if extractors.is_empty() {
                    return Ok(GetAttrsResult::Defaults);
                }
                let mut map = json::Map::new();
                for ext in &extractors {
                    map.insert(ext.target.clone().into(), ext.extract_element(el)?);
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
                for (k, v) in ext_map {
                    extractors.push(AttrExtractor::parse(k, v)?);
                }
            }
            style_rule.get_attrs = Some(Arc::new(move |val: &str| {
                if extractors.is_empty() {
                    return Ok(GetAttrsResult::Defaults);
                }
                let mut map = json::Map::new();
                for ext in &extractors {
                    map.insert(ext.target.clone().into(), ext.extract_style(val)?);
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
    if let Some(p) = obj.get("priority").and_then(Value::as_f64) {
        rule.priority = Some(p);
    }
    if let Some(c) = obj.get("consuming").and_then(Value::as_bool) {
        rule.consuming = c;
    }
    if let Some(ctx) = obj.get("context").and_then(Value::as_str) {
        rule.context = Some(ctx.to_owned());
    }
    if let Some(ign) = obj.get("ignore").and_then(Value::as_bool) {
        rule.ignore = ign;
    }
    if let Some(attrs) = obj.get("attrs").and_then(Value::as_object) {
        rule.attrs = Some(attrs.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
                    "heading": ["h${level}", 0]
                },
                "marks": {
                    "strong": ["strong", 0],
                    "link": ["a", { "href": { "$attr": "href" } }, 0],
                    "highlight": ["mark", { "style": { "$style": { "background-color": "color" } } }, 0]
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
    fn respects_forbid_attr_and_style_templates() {
        let html_engine = DynamicHtml::from_json(&sample_spec()).expect("compile dynamic html");
        let input = r#"<p><a href="https://x.test" data-ignore="1">plain</a> <mark style="background-color: yellow">hi</mark></p>"#;
        let doc = html_engine.parse_html(input).expect("parse html");
        let out = html_engine.to_html(&doc).expect("to html");
        assert_eq!(
            out,
            r#"<p>plain <mark style="background-color: yellow;">hi</mark></p>"#
        );
    }
}
