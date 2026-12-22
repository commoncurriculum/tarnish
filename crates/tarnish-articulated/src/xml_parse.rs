//! Schema-agnostic XML fragment parser for articulated XML edits, backed by `quick-xml`.
//!
//! Parses inline or block XML fragments (`<tag attr="val">...</tag>`, `<tag/>`, text, CDATA,
//! comments, and XML character/entity references) into an AST and builds `tarnish::Node` /
//! `tarnish::Mark` values against any runtime ProseMirror `Schema`.

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use rustc_hash::FxHashSet;
use tarnish::js::stack;
use tarnish::{Error, Fragment, Mark, Node, NodeType, Result, Schema, Value, json};

use crate::attr_schema::{AttrSchemas, TypeKind};
use crate::xml::XmlOptions;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IdAttr {
    Keep,
    Skip,
    Forbid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrimMode {
    Trim,
    Preserve,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContentCheck {
    Checked,
    Unchecked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum XmlNode {
    Element {
        tag: String,
        attrs: Vec<(String, String)>,
        children: Vec<XmlNode>,
    },
    /// Raw unescaped text from XML source (eligible for pretty-print edge newline trimming).
    Text(String),
    /// Entity-unescaped or CDATA text (never stripped by pretty-print edge newline trimming).
    EscapedText(String),
}

/// Validation and managed-attribute policy passed during XML edit parsing.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ParseContext<'a> {
    pub xml_opts: &'a XmlOptions,
    pub attr_schemas: Option<&'a AttrSchemas>,
}

fn read_attrs(start: &BytesStart<'_>) -> Result<Vec<(String, String)>> {
    let mut attrs = Vec::new();
    for attr in start.attributes() {
        let attr = attr.map_err(|err| Error::Other(format!("invalid XML attribute: {err}")))?;
        let key = std::str::from_utf8(attr.key.as_ref())
            .map_err(|err| Error::Other(format!("invalid UTF-8 in attribute name: {err}")))?
            .to_owned();
        let val = attr
            .unescape_value()
            .map_err(|err| Error::Other(format!("invalid XML attribute value: {err}")))?
            .into_owned();
        attrs.push((key, val));
    }
    Ok(attrs)
}

fn push_text(target: &mut Vec<XmlNode>, text: String, escaped: bool) {
    if text.is_empty() {
        return;
    }
    match (target.last_mut(), escaped) {
        (Some(XmlNode::Text(prev)), false) | (Some(XmlNode::EscapedText(prev)), true) => {
            prev.push_str(&text);
        }
        (_, false) => target.push(XmlNode::Text(text)),
        (_, true) => target.push(XmlNode::EscapedText(text)),
    }
}

/// Splits raw XML text into raw literal runs and entity-unescaped runs so character references
/// such as `&#10;` are preserved during pretty-print edge newline trimming.
fn push_xml_text_chunks(target: &mut Vec<XmlNode>, raw: &str) -> Result<()> {
    if !raw.contains('&') {
        push_text(target, raw.to_owned(), false);
        return Ok(());
    }
    let mut rest = raw;
    while !rest.is_empty() {
        if let Some(amp) = rest.find('&') {
            if amp > 0 {
                push_text(target, rest[..amp].to_owned(), false);
            }
            let after_amp = &rest[amp..];
            let semi = after_amp
                .find(';')
                .ok_or_else(|| Error::Other("unterminated XML entity reference".into()))?;
            let entity = &after_amp[..=semi];
            let unescaped = quick_xml::escape::unescape(entity)
                .map_err(|err| Error::Other(format!("invalid XML text/entity: {err}")))?
                .into_owned();
            push_text(target, unescaped, true);
            rest = &after_amp[semi + 1..];
        } else {
            push_text(target, rest.to_owned(), false);
            break;
        }
    }
    Ok(())
}

struct OpenElement {
    tag: String,
    attrs: Vec<(String, String)>,
    children: Vec<XmlNode>,
}

/// Hard cap on XML element nesting depth to prevent stack overflow during tree traversal/drop.
const MAX_XML_DEPTH: usize = 256;

pub fn parse_xml_fragment(input: &str) -> Result<Vec<XmlNode>> {
    let mut reader = Reader::from_str(input);
    reader.config_mut().check_end_names = true;

    let mut open_stack: Vec<OpenElement> = Vec::new();
    let mut root: Vec<XmlNode> = Vec::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(start)) => {
                if open_stack.len() >= MAX_XML_DEPTH {
                    return Err(Error::Other(format!(
                        "XML nesting depth exceeds maximum of {MAX_XML_DEPTH}"
                    )));
                }
                let tag = std::str::from_utf8(start.name().as_ref())
                    .map_err(|err| Error::Other(format!("invalid UTF-8 in tag name: {err}")))?
                    .to_owned();
                let attrs = read_attrs(&start)?;
                open_stack.push(OpenElement {
                    tag,
                    attrs,
                    children: Vec::new(),
                });
            }
            Ok(Event::Empty(start)) => {
                let tag = std::str::from_utf8(start.name().as_ref())
                    .map_err(|err| Error::Other(format!("invalid UTF-8 in tag name: {err}")))?
                    .to_owned();
                let attrs = read_attrs(&start)?;
                let node = XmlNode::Element {
                    tag,
                    attrs,
                    children: Vec::new(),
                };
                if let Some(parent) = open_stack.last_mut() {
                    parent.children.push(node);
                } else {
                    root.push(node);
                }
            }
            Ok(Event::End(end)) => {
                let close_name = end.name();
                let close = std::str::from_utf8(close_name.as_ref())
                    .map_err(|err| Error::Other(format!("invalid UTF-8 in closing tag: {err}")))?;
                let Some(open) = open_stack.pop() else {
                    return Err(Error::Other(format!("unexpected closing tag </{close}>")));
                };
                if open.tag != close {
                    return Err(Error::Other(format!(
                        "mismatched closing tag: expected </{}>, found </{close}>",
                        open.tag
                    )));
                }
                let node = XmlNode::Element {
                    tag: open.tag,
                    attrs: open.attrs,
                    children: open.children,
                };
                if let Some(parent) = open_stack.last_mut() {
                    parent.children.push(node);
                } else {
                    root.push(node);
                }
            }
            Ok(Event::Text(text)) => {
                let raw = std::str::from_utf8(text.as_ref())
                    .map_err(|err| Error::Other(format!("invalid UTF-8 in XML text: {err}")))?;
                let target = open_stack
                    .last_mut()
                    .map_or(&mut root, |parent| &mut parent.children);
                push_xml_text_chunks(target, raw)?;
            }
            Ok(Event::CData(cdata)) => {
                let text = std::str::from_utf8(cdata.as_ref())
                    .map_err(|err| Error::Other(format!("invalid UTF-8 in CDATA: {err}")))?
                    .to_owned();
                let target = open_stack
                    .last_mut()
                    .map_or(&mut root, |parent| &mut parent.children);
                push_text(target, text, true);
            }
            Ok(Event::Comment(_) | Event::Decl(_) | Event::PI(_) | Event::DocType(_)) => {}
            Ok(Event::Eof) => break,
            Err(err) => return Err(Error::Other(format!("XML parse error: {err}"))),
        }
    }

    if let Some(open) = open_stack.pop() {
        return Err(Error::Other(format!("unclosed tag <{}>", open.tag)));
    }

    Ok(root)
}

/// Coerce an XML string attribute value using compiled [`AttrSchemas`] first (preserving verbatim
/// strings for string-only / `string | null` attributes), then falling back to the ProseMirror
/// schema attribute default type and JSON parsing.
#[must_use]
pub(crate) fn decode_attr_value(
    spec_attrs: &[(String, tarnish::AttributeSpec)],
    kind: TypeKind,
    type_name: &str,
    name: &str,
    raw: &str,
    attr_schemas: Option<&AttrSchemas>,
) -> Value {
    if attr_schemas.is_some_and(|schemas| schemas.is_string_only_attr(kind, type_name, name)) {
        return Value::String(raw.into());
    }

    let default = spec_attrs
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, spec)| &spec.default);

    match default {
        Some(tarnish::AttributeDefault::Value(Value::String(_))) => Value::String(raw.into()),
        Some(tarnish::AttributeDefault::Value(
            Value::Number(_) | Value::Bool(_) | Value::Array(_) | Value::Object(_),
        )) => json::from_str(raw).unwrap_or_else(|_| Value::String(raw.into())),
        _ => {
            let trimmed = raw.trim();
            if trimmed == "true"
                || trimmed == "false"
                || trimmed == "null"
                || trimmed.starts_with('{')
                || trimmed.starts_with('[')
                || is_json_number(trimmed)
            {
                json::from_str(trimmed).unwrap_or_else(|_| Value::String(raw.into()))
            } else {
                Value::String(raw.into())
            }
        }
    }
}

fn is_json_number(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let start = usize::from(bytes[0] == b'-');
    if start >= bytes.len() || !bytes[start].is_ascii_digit() {
        return false;
    }
    raw.parse::<f64>().is_ok_and(f64::is_finite)
}

fn is_xml_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

/// Trim leading XML whitespace only when the leading whitespace run contains a newline
/// (matches `articulated-ops` `trimRawEdge`, preserving intentional inline spaces like `" hello "`).
fn trim_xml_edge_start(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut has_newline = false;
    while i < bytes.len() && is_xml_ws(bytes[i]) {
        if bytes[i] == b'\n' {
            has_newline = true;
        }
        i += 1;
    }
    if has_newline { &s[i..] } else { s }
}

/// Trim trailing XML whitespace only when the trailing whitespace run contains a newline.
fn trim_xml_edge_end(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut i = bytes.len();
    let mut has_newline = false;
    while i > 0 && is_xml_ws(bytes[i - 1]) {
        i -= 1;
        if bytes[i] == b'\n' {
            has_newline = true;
        }
    }
    if has_newline { &s[..i] } else { s }
}

pub(crate) fn build_attrs_map(
    spec_attrs: &[(String, tarnish::AttributeSpec)],
    kind: TypeKind,
    type_name: &str,
    entries: &[(String, String)],
    id_attr: IdAttr,
    managed_block_node: Option<(&str, &XmlOptions)>,
    attr_schemas: Option<&AttrSchemas>,
) -> Result<json::Map> {
    let mut map = json::Map::new();
    let mut seen_id = false;
    for (key, value) in entries {
        if key == "id" {
            match id_attr {
                IdAttr::Skip => {
                    if seen_id {
                        return Err(Error::Other("duplicate attribute \"id\"".into()));
                    }
                    seen_id = true;
                    continue;
                }
                IdAttr::Forbid => {
                    return Err(Error::Other(format!(
                        "<{type_name}> attribute \"id\" is reserved and cannot be edited directly"
                    )));
                }
                IdAttr::Keep => {}
            }
        }
        if let Some((node_name, xml_opts)) = managed_block_node
            && xml_opts.is_managed(node_name, key)
        {
            return Err(Error::Other(format!(
                "<{node_name}> attribute \"{key}\" is managed and cannot be edited directly"
            )));
        }
        if !spec_attrs.iter().any(|(name, _)| name == key) {
            return Err(Error::Other(format!("unknown attribute \"{key}\"")));
        }
        if map.contains_key(key.as_str()) {
            return Err(Error::Other(format!("duplicate attribute \"{key}\"")));
        }
        let mut decoded = decode_attr_value(spec_attrs, kind, type_name, key, value, attr_schemas);
        if let Some(schemas) = attr_schemas {
            schemas.apply_attr_defaults(kind, type_name, key, &mut decoded);
        }
        map.insert(key.as_str().into(), decoded);
    }
    Ok(map)
}

/// Build inline ProseMirror nodes from an XML fragment string (text, marks, and inline nodes).
pub(crate) fn parse_inline_nodes(
    schema: &Schema,
    xml: &str,
    trim: TrimMode,
    ctx: ParseContext<'_>,
) -> Result<Vec<Node<'static>>> {
    if xml.is_empty() {
        return Ok(Vec::new());
    }
    let ast = parse_xml_fragment(xml)?;
    collect_inline_from_xml(schema, &ast, trim, ctx)
}

fn push_merged_text(
    schema: &Schema,
    out: &mut Vec<Node<'static>>,
    text: &str,
    active_marks: &[Mark<'static>],
) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    if let Some(prev) = out.last()
        && let Some(prev_text) = prev.text()
        && prev.marks().len() == active_marks.len()
        && prev
            .marks()
            .iter()
            .zip(active_marks.iter())
            .all(|(a, b)| a == *b)
    {
        let mut combined = prev_text.to_string_lossy().into_owned();
        combined.push_str(text);
        *out.last_mut().expect("non-empty") = schema.text(combined.as_str(), active_marks)?;
    } else {
        out.push(schema.text(text, active_marks)?);
    }
    Ok(())
}

/// Refuses U+FFFC object-replacement characters and escaped schema tags (like `&lt;bold&gt;`)
/// unless the existing text already contained them, matching `articulated-ops/src/xml/inline.ts`.
pub(crate) fn check_inline_text_guards(
    schema: &Schema,
    nodes: &[Node<'_>],
    existing_text: &str,
    holders: &[NodeType<'_>],
) -> Result<()> {
    const OBJECT_CHAR: char = '\u{FFFC}';
    let existing_has_obj = existing_text.contains(OBJECT_CHAR);
    for node in nodes {
        if let Some(text) = node.text() {
            let s = text.to_string_lossy();
            if !existing_has_obj && s.contains(OBJECT_CHAR) {
                return Err(Error::Other(format!(
                    "{OBJECT_CHAR} stands for an inline node only in a find; write the node as its element"
                )));
            }
            check_escaped_tags_in_str(schema, &s, existing_text, holders)?;
        } else {
            let mut err: Option<Error> = None;
            node.descendants(&mut |child, _, _, _| {
                if err.is_some() {
                    return Ok(false);
                }
                if let Some(text) = child.text() {
                    let s = text.to_string_lossy();
                    if !existing_has_obj && s.contains(OBJECT_CHAR) {
                        err = Some(Error::Other(format!(
                            "{OBJECT_CHAR} stands for an inline node only in a find; write the node as its element"
                        )));
                        return Ok(false);
                    }
                    if let Err(e) = check_escaped_tags_in_str(schema, &s, existing_text, holders) {
                        err = Some(e);
                        return Ok(false);
                    }
                }
                Ok(true)
            })?;
            if let Some(e) = err {
                return Err(e);
            }
        }
    }
    Ok(())
}

fn check_escaped_tags_in_str(
    schema: &Schema,
    text: &str,
    existing_text: &str,
    holders: &[NodeType<'_>],
) -> Result<()> {
    if !text.contains('<') {
        return Ok(());
    }
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        if i < bytes.len() && bytes[i] == b'/' {
            i += 1;
        }
        let name_start = i;
        if i < bytes.len() && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-')
            {
                i += 1;
            }
            if i < bytes.len()
                && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/' || bytes[i] == b'>')
            {
                let name = &text[name_start..i];
                let matched_tag = &text[start..=i];
                let held = if let Some(mark) = schema.mark_type(name) {
                    holders.iter().any(|holder| holder.allows_mark_type(&mark))
                } else if let Some(node) = schema.node_type(name) {
                    node.is_inline()
                        && !node.is_text()
                        && holders
                            .iter()
                            .any(|holder| holder.content_match().match_type(&node).is_some())
                } else {
                    false
                };
                if held && !existing_text.contains(matched_tag) {
                    return Err(Error::Other(format!(
                        "the text holds an escaped <{name}> tag; write tags as XML, not escaped (&lt;)"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Build inline ProseMirror nodes from already-parsed XML children, optionally trimming leading
/// and trailing pretty-print newline whitespace across raw edge text nodes without cloning the AST.
pub(crate) fn collect_inline_from_xml(
    schema: &Schema,
    nodes: &[XmlNode],
    trim: TrimMode,
    ctx: ParseContext<'_>,
) -> Result<Vec<Node<'static>>> {
    let mut start = 0;
    let mut end = nodes.len();
    let mut lead_text: Option<&str> = None;
    let mut trail_text: Option<&str> = None;

    if trim == TrimMode::Trim {
        while start < end {
            match &nodes[start] {
                XmlNode::Text(text) => {
                    let trimmed = trim_xml_edge_start(text);
                    if trimmed.is_empty() {
                        start += 1;
                    } else {
                        if trimmed.len() != text.len() {
                            lead_text = Some(trimmed);
                            start += 1;
                        }
                        break;
                    }
                }
                XmlNode::EscapedText(_) | XmlNode::Element { .. } => break,
            }
        }
        if start == end {
            if let Some(lead) = lead_text {
                let trimmed = trim_xml_edge_end(lead);
                lead_text = (!trimmed.is_empty()).then_some(trimmed);
            }
        } else {
            while end > start {
                match &nodes[end - 1] {
                    XmlNode::Text(text) => {
                        let trimmed = trim_xml_edge_end(text);
                        if trimmed.is_empty() {
                            end -= 1;
                        } else {
                            if trimmed.len() != text.len() {
                                trail_text = Some(trimmed);
                                end -= 1;
                            }
                            break;
                        }
                    }
                    XmlNode::EscapedText(_) | XmlNode::Element { .. } => break,
                }
            }
        }
    }

    let mut out = Vec::with_capacity(end.saturating_sub(start) + 2);
    let mut active_marks = Vec::new();
    if let Some(text) = lead_text {
        push_merged_text(schema, &mut out, text, &active_marks)?;
    }
    collect_inline(schema, &nodes[start..end], &mut active_marks, ctx, &mut out)?;
    if let Some(text) = trail_text {
        push_merged_text(schema, &mut out, text, &active_marks)?;
    }
    Ok(out)
}

fn collect_inline(
    schema: &Schema,
    nodes: &[XmlNode],
    active_marks: &mut Vec<Mark<'static>>,
    ctx: ParseContext<'_>,
    out: &mut Vec<Node<'static>>,
) -> Result<()> {
    stack::grow(|| collect_inline_inner(schema, nodes, active_marks, ctx, out))
}

fn collect_inline_inner(
    schema: &Schema,
    nodes: &[XmlNode],
    active_marks: &mut Vec<Mark<'static>>,
    ctx: ParseContext<'_>,
    out: &mut Vec<Node<'static>>,
) -> Result<()> {
    for node in nodes {
        match node {
            XmlNode::Text(text) | XmlNode::EscapedText(text) => {
                push_merged_text(schema, out, text.as_str(), active_marks)?;
            }
            XmlNode::Element {
                tag,
                attrs,
                children,
            } => {
                if let Some(mark_type) = schema.mark_type(tag) {
                    if children.is_empty() {
                        return Err(Error::Other(format!("<{tag}> mark has no content")));
                    }
                    let attr_map = build_attrs_map(
                        &mark_type.spec().attrs,
                        TypeKind::Mark,
                        mark_type.name(),
                        attrs,
                        IdAttr::Keep,
                        None,
                        ctx.attr_schemas,
                    )?;
                    let mark = schema.mark(&mark_type, Some(&attr_map))?;
                    if let Some(schemas) = ctx.attr_schemas
                        && let Err(err) =
                            schemas.validate_attrs(TypeKind::Mark, mark_type.name(), &mark.attrs())
                    {
                        return Err(Error::Other(err.to_string()));
                    }
                    for existing in active_marks.iter() {
                        let existing_type = existing.mark_type();
                        if *existing != mark
                            && (mark_type.excludes(&existing_type)
                                || existing_type.excludes(&mark_type))
                        {
                            return Err(Error::Other(format!(
                                "<{}> can't go inside <{}>",
                                mark_type.name(),
                                existing_type.name()
                            )));
                        }
                    }
                    let pushed = if active_marks.contains(&mark) {
                        false
                    } else {
                        active_marks.push(mark);
                        true
                    };
                    let res = collect_inline(schema, children, active_marks, ctx, out);
                    if pushed {
                        active_marks.pop();
                    }
                    res?;
                } else if let Some(node_type) = schema.node_type(tag) {
                    if !node_type.is_inline() || node_type.is_text() {
                        return Err(Error::Other(format!(
                            "<{tag}> is not a mark or an inline node"
                        )));
                    }
                    let attr_map = build_attrs_map(
                        &node_type.spec().attrs,
                        TypeKind::Node,
                        node_type.name(),
                        attrs,
                        IdAttr::Keep,
                        None,
                        ctx.attr_schemas,
                    )?;
                    let content = if node_type.is_leaf() {
                        if !children.is_empty() {
                            return Err(Error::Other(format!(
                                "<{tag}> is a leaf node and cannot have content"
                            )));
                        }
                        Fragment::empty()
                    } else {
                        let mut inner = Vec::with_capacity(children.len());
                        let mut nested_marks = Vec::new();
                        collect_inline(schema, children, &mut nested_marks, ctx, &mut inner)?;
                        Fragment::from_array(inner)
                    };
                    let created =
                        node_type.create_checked(Some(&attr_map), content, active_marks)?;
                    if let Some(schemas) = ctx.attr_schemas
                        && let Err(err) = schemas.validate_attrs(
                            TypeKind::Node,
                            node_type.name(),
                            &created.attrs(),
                        )
                    {
                        return Err(Error::Other(err.to_string()));
                    }
                    out.push(created);
                } else {
                    return Err(Error::Other(format!("unknown inline node or mark <{tag}>")));
                }
            }
        }
    }
    Ok(())
}

/// Per-node-type lazy ObjectId generation for newly created blocks (inserted, split, or rewritten).
#[derive(Clone, Debug, Default)]
pub(crate) struct NewBlockAttrs {
    id_types: FxHashSet<String>,
}

impl NewBlockAttrs {
    #[must_use]
    pub(crate) fn with_object_id_types<I, S>(mut self, types: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.id_types = types.into_iter().map(Into::into).collect();
        self
    }

    pub(crate) fn take_for(&mut self, tag: &str) -> Option<json::Map> {
        if self.id_types.contains(tag) {
            let mut map = json::Map::new();
            map.insert(
                "id".into(),
                Value::String(crate::object_id::generate_object_id().into()),
            );
            Some(map)
        } else {
            None
        }
    }
}

/// Build block ProseMirror nodes from an XML fragment string.
pub(crate) fn parse_block_nodes(
    schema: &Schema,
    xml: &str,
    new_attrs: &mut NewBlockAttrs,
    ctx: ParseContext<'_>,
) -> Result<Vec<Node<'static>>> {
    let ast = parse_xml_fragment(xml)?;
    let mut out = Vec::with_capacity(ast.len());
    for node in &ast {
        match node {
            XmlNode::Text(text) | XmlNode::EscapedText(text) => {
                if !text.trim().is_empty() {
                    return Err(Error::Other(format!(
                        "unexpected text outside a block: {:?}",
                        text.trim()
                    )));
                }
            }
            XmlNode::Element { .. } => {
                out.push(build_block_node(schema, node, new_attrs, ctx)?);
            }
        }
    }
    Ok(out)
}

pub(crate) fn build_block_node(
    schema: &Schema,
    xml_node: &XmlNode,
    new_attrs: &mut NewBlockAttrs,
    ctx: ParseContext<'_>,
) -> Result<Node<'static>> {
    build_block_node_inner(schema, xml_node, ContentCheck::Checked, new_attrs, ctx)
}

pub(crate) fn build_block_shell(
    schema: &Schema,
    xml_node: &XmlNode,
    new_attrs: &mut NewBlockAttrs,
    ctx: ParseContext<'_>,
) -> Result<Node<'static>> {
    build_block_node_inner(schema, xml_node, ContentCheck::Unchecked, new_attrs, ctx)
}

fn build_block_node_inner(
    schema: &Schema,
    xml_node: &XmlNode,
    check_content: ContentCheck,
    new_attrs: &mut NewBlockAttrs,
    ctx: ParseContext<'_>,
) -> Result<Node<'static>> {
    stack::grow(|| build_block_node_step(schema, xml_node, check_content, new_attrs, ctx))
}

fn build_block_node_step(
    schema: &Schema,
    xml_node: &XmlNode,
    check_content: ContentCheck,
    new_attrs: &mut NewBlockAttrs,
    ctx: ParseContext<'_>,
) -> Result<Node<'static>> {
    let XmlNode::Element {
        tag,
        attrs,
        children,
    } = xml_node
    else {
        return Err(Error::Other("expected a block XML element".into()));
    };
    if attrs.iter().any(|(key, _)| key == "id") {
        return Err(Error::Other(format!(
            "new blocks are written without ids, but <{tag}> has one"
        )));
    }
    let node_type: NodeType<'_> = schema
        .node_type(tag)
        .ok_or_else(|| Error::Other(format!("unknown block type <{tag}>")))?;
    if node_type.is_inline() {
        return Err(Error::Other(format!("<{tag}> is inline, not a block")));
    }

    let mut attr_map = new_attrs.take_for(tag).unwrap_or_default();
    let xml_attrs = build_attrs_map(
        &node_type.spec().attrs,
        TypeKind::Node,
        node_type.name(),
        attrs,
        IdAttr::Skip,
        Some((node_type.name(), ctx.xml_opts)),
        ctx.attr_schemas,
    )?;
    for (key, value) in xml_attrs {
        attr_map.insert(key, value);
    }

    let content = if node_type.is_leaf() {
        if !children.is_empty() {
            return Err(Error::Other(format!(
                "<{tag}> is a leaf node and cannot have content"
            )));
        }
        Fragment::empty()
    } else if node_type.inline_content() {
        let trim = if node_type.whitespace() == tarnish::Whitespace::Pre {
            TrimMode::Preserve
        } else {
            TrimMode::Trim
        };
        let inline = collect_inline_from_xml(schema, children, trim, ctx)?;
        check_inline_text_guards(schema, &inline, "", std::slice::from_ref(&node_type))?;
        Fragment::from_array(inline)
    } else {
        let mut blocks = Vec::with_capacity(children.len());
        for child in children {
            match child {
                XmlNode::Text(text) | XmlNode::EscapedText(text) if text.trim().is_empty() => {}
                XmlNode::Text(text) | XmlNode::EscapedText(text) => {
                    return Err(Error::Other(format!(
                        "unexpected text {:?} inside container <{tag}>",
                        text.trim()
                    )));
                }
                XmlNode::Element { .. } => {
                    blocks.push(build_block_node(schema, child, new_attrs, ctx)?);
                }
            }
        }
        Fragment::from_array(blocks)
    };

    let created = match check_content {
        ContentCheck::Checked => node_type.create_checked(Some(&attr_map), content, &[])?,
        ContentCheck::Unchecked => node_type.create(Some(&attr_map), content, &[])?,
    };
    if let Some(schemas) = ctx.attr_schemas
        && let Err(err) = schemas.validate_attrs(TypeKind::Node, node_type.name(), &created.attrs())
    {
        return Err(Error::Other(err.to_string()));
    }
    Ok(created)
}
