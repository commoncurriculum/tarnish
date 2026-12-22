//! Declarative `parseDOM` rule compilation for [`crate::DynamicHtml`].

use std::sync::Arc;

use tarnish::dom::{
    Content, ContentElement, Dom, DomParser, GetAttrsResult, NodeKind, ParseRule,
    PreserveWhitespace, Rule, StyleRule, TagRule,
};
use tarnish::js::stack;
use tarnish::{Error, Result, Schema, Value, json};

use crate::HtmlNode;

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
                        out.push_str(&text.to_string_lossy());
                    }
                }
                Ok(NodeKind::Element) => collect_text(&child, out),
                _ => {}
            }
            cursor = dom.next_sibling(&child).ok().flatten();
        }
    });
}

pub(crate) fn compile_parser(
    schema: &Schema,
    parse_dom_val: Option<&Value>,
) -> Result<DomParser<HtmlNode>> {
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

    if is_tag {
        let tag_str = obj
            .get("tag")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Type("parseDOM \"tag\" must be a string".into()))?;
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
