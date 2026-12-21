//! Schema-agnostic XML fragment parser for articulated XML edits, backed by `quick-xml`.
//!
//! Parses inline or block XML fragments (`<tag attr="val">...</tag>`, `<tag/>`, text, CDATA,
//! comments, and XML character/entity references) into an AST and builds `tarnish::Node` /
//! `tarnish::Mark` values against any runtime ProseMirror `Schema`.

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use tarnish::{Error, Fragment, Mark, Node, NodeType, Result, Schema, Value, json};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum XmlNode {
    Element {
        tag: String,
        attrs: Vec<(String, String)>,
        children: Vec<XmlNode>,
    },
    Text(String),
}

fn read_attrs(start: &BytesStart<'_>) -> Result<Vec<(String, String)>> {
    let mut attrs = Vec::new();
    for attr in start.attributes() {
        let attr = attr.map_err(|e| Error::Other(format!("invalid XML attribute: {e}").into()))?;
        let key = std::str::from_utf8(attr.key.as_ref())
            .map_err(|e| Error::Other(format!("invalid UTF-8 in attribute name: {e}").into()))?
            .to_owned();
        let val = attr
            .unescape_value()
            .map_err(|e| Error::Other(format!("invalid XML attribute value: {e}").into()))?
            .into_owned();
        attrs.push((key, val));
    }
    Ok(attrs)
}

fn push_text(target: &mut Vec<XmlNode>, text: String) {
    if text.is_empty() {
        return;
    }
    if let Some(XmlNode::Text(prev)) = target.last_mut() {
        prev.push_str(&text);
    } else {
        target.push(XmlNode::Text(text));
    }
}

pub fn parse_xml_fragment(input: &str) -> Result<Vec<XmlNode>> {
    let mut reader = Reader::from_str(input);
    reader.config_mut().check_end_names = true;

    let mut stack: Vec<(String, Vec<(String, String)>, Vec<XmlNode>)> = Vec::new();
    let mut root: Vec<XmlNode> = Vec::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(start)) => {
                let tag = std::str::from_utf8(start.name().as_ref())
                    .map_err(|e| Error::Other(format!("invalid UTF-8 in tag name: {e}").into()))?
                    .to_owned();
                let attrs = read_attrs(&start)?;
                stack.push((tag, attrs, Vec::new()));
            }
            Ok(Event::Empty(start)) => {
                let tag = std::str::from_utf8(start.name().as_ref())
                    .map_err(|e| Error::Other(format!("invalid UTF-8 in tag name: {e}").into()))?
                    .to_owned();
                let attrs = read_attrs(&start)?;
                let node = XmlNode::Element {
                    tag,
                    attrs,
                    children: Vec::new(),
                };
                if let Some(parent) = stack.last_mut() {
                    parent.2.push(node);
                } else {
                    root.push(node);
                }
            }
            Ok(Event::End(end)) => {
                let close_name = end.name();
                let close = std::str::from_utf8(close_name.as_ref()).map_err(|e| {
                    Error::Other(format!("invalid UTF-8 in closing tag: {e}").into())
                })?;
                let Some((tag, attrs, children)) = stack.pop() else {
                    return Err(Error::Other(
                        format!("unexpected closing tag </{close}>").into(),
                    ));
                };
                if tag != close {
                    return Err(Error::Other(
                        format!("mismatched closing tag: expected </{tag}>, found </{close}>")
                            .into(),
                    ));
                }
                let node = XmlNode::Element {
                    tag,
                    attrs,
                    children,
                };
                if let Some(parent) = stack.last_mut() {
                    parent.2.push(node);
                } else {
                    root.push(node);
                }
            }
            Ok(Event::Text(text)) => {
                let s = text
                    .unescape()
                    .map_err(|e| Error::Other(format!("invalid XML text/entity: {e}").into()))?
                    .into_owned();
                let target = stack.last_mut().map_or(&mut root, |p| &mut p.2);
                push_text(target, s);
            }
            Ok(Event::CData(cdata)) => {
                let s = std::str::from_utf8(cdata.as_ref())
                    .map_err(|e| Error::Other(format!("invalid UTF-8 in CDATA: {e}").into()))?
                    .to_owned();
                let target = stack.last_mut().map_or(&mut root, |p| &mut p.2);
                push_text(target, s);
            }
            Ok(Event::Comment(_) | Event::Decl(_) | Event::PI(_) | Event::DocType(_)) => {}
            Ok(Event::Eof) => break,
            Err(e) => return Err(Error::Other(format!("XML parse error: {e}").into())),
        }
    }

    if let Some((tag, _, _)) = stack.pop() {
        return Err(Error::Other(format!("unclosed tag <{tag}>").into()));
    }

    Ok(root)
}

/// Coerce an XML string attribute value using the schema attribute's default type when available,
/// falling back to JSON parsing for numbers/booleans/objects/arrays or verbatim string.
pub fn decode_attr_value(
    spec_attrs: &[(String, tarnish::AttributeSpec)],
    name: &str,
    raw: &str,
) -> Value {
    let default = spec_attrs
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, s)| &s.default);

    match default {
        Some(tarnish::AttributeDefault::Value(Value::String(_))) => Value::String(raw.into()),
        Some(tarnish::AttributeDefault::Value(
            Value::Number(_) | Value::Bool(_) | Value::Array(_) | Value::Object(_),
        )) => json::from_str(raw).unwrap_or_else(|_| Value::String(raw.into())),
        _ => {
            if raw == "true"
                || raw == "false"
                || raw == "null"
                || raw.starts_with('{')
                || raw.starts_with('[')
            {
                json::from_str(raw).unwrap_or_else(|_| Value::String(raw.into()))
            } else {
                Value::String(raw.into())
            }
        }
    }
}

pub fn build_attrs_map(
    spec_attrs: &[(String, tarnish::AttributeSpec)],
    entries: &[(String, String)],
    skip_id: bool,
) -> Result<json::Map> {
    let mut map = json::Map::new();
    for (k, v) in entries {
        if skip_id && k == "id" {
            continue;
        }
        if !spec_attrs.iter().any(|(name, _)| name == k) {
            return Err(Error::Other(format!("unknown attribute \"{k}\"").into()));
        }
        map.insert(k.as_str().into(), decode_attr_value(spec_attrs, k, v));
    }
    Ok(map)
}

/// Build inline ProseMirror nodes from an XML fragment string (text, marks, and inline leaf/container nodes).
pub fn parse_inline_nodes(schema: &Schema, xml: &str, trim: bool) -> Result<Vec<Node<'static>>> {
    let raw = if trim { xml.trim() } else { xml };
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let ast = parse_xml_fragment(raw)?;
    let mut out = Vec::new();
    let marks = Vec::new();
    collect_inline(schema, &ast, &marks, &mut out)?;
    Ok(out)
}

/// Build inline ProseMirror nodes from already-parsed XML children.
pub fn collect_inline_from_xml(schema: &Schema, nodes: &[XmlNode]) -> Result<Vec<Node<'static>>> {
    let mut out = Vec::new();
    collect_inline(schema, nodes, &[], &mut out)?;
    Ok(out)
}

fn collect_inline(
    schema: &Schema,
    nodes: &[XmlNode],
    active_marks: &[Mark<'static>],
    out: &mut Vec<Node<'static>>,
) -> Result<()> {
    for node in nodes {
        match node {
            XmlNode::Text(t) => {
                if !t.is_empty() {
                    out.push(schema.text(t.as_str(), active_marks)?);
                }
            }
            XmlNode::Element {
                tag,
                attrs,
                children,
            } => {
                if let Some(mt) = schema.mark_type(tag) {
                    let attr_map = build_attrs_map(&mt.spec().attrs, attrs, false)?;
                    let mark = schema.mark(&mt, Some(&attr_map))?;
                    let mut next_marks = active_marks.to_vec();
                    next_marks.push(mark);
                    collect_inline(schema, children, &next_marks, out)?;
                } else if let Some(nt) = schema.node_type(tag) {
                    if !nt.is_inline() {
                        return Err(Error::Other(
                            format!("<{tag}> is a block node, not inline content").into(),
                        ));
                    }
                    let attr_map = build_attrs_map(&nt.spec().attrs, attrs, false)?;
                    let content = if nt.is_leaf() {
                        Fragment::empty()
                    } else {
                        let mut inner = Vec::new();
                        collect_inline(schema, children, &[], &mut inner)?;
                        Fragment::from_array(inner)
                    };
                    let created = nt.create_checked(Some(&attr_map), content, active_marks)?;
                    out.push(created);
                } else {
                    return Err(Error::Other(
                        format!("unknown inline node or mark <{tag}>").into(),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Build block ProseMirror nodes from an XML fragment string.
pub fn parse_block_nodes(schema: &Schema, xml: &str) -> Result<Vec<Node<'static>>> {
    let ast = parse_xml_fragment(xml)?;
    let mut out = Vec::new();
    for node in &ast {
        match node {
            XmlNode::Text(t) => {
                if !t.trim().is_empty() {
                    return Err(Error::Other(
                        format!("unexpected text outside a block: {:?}", t.trim()).into(),
                    ));
                }
            }
            XmlNode::Element { .. } => {
                out.push(build_block_node(schema, node)?);
            }
        }
    }
    Ok(out)
}

pub fn build_block_node(schema: &Schema, xml_node: &XmlNode) -> Result<Node<'static>> {
    build_block_node_inner(schema, xml_node, true)
}

pub fn build_block_shell(schema: &Schema, xml_node: &XmlNode) -> Result<Node<'static>> {
    build_block_node_inner(schema, xml_node, false)
}

fn build_block_node_inner(
    schema: &Schema,
    xml_node: &XmlNode,
    check_content: bool,
) -> Result<Node<'static>> {
    let XmlNode::Element {
        tag,
        attrs,
        children,
    } = xml_node
    else {
        return Err(Error::Other("expected a block XML element".into()));
    };
    let nt: NodeType<'_> = schema
        .node_type(tag)
        .ok_or_else(|| Error::Other(format!("unknown block type <{tag}>").into()))?;
    if nt.is_inline() {
        return Err(Error::Other(
            format!("<{tag}> is inline, not a block").into(),
        ));
    }

    let attr_map = build_attrs_map(&nt.spec().attrs, attrs, true)?;
    let content = if nt.is_leaf() {
        Fragment::empty()
    } else if nt.inline_content() {
        let mut inline = Vec::new();
        collect_inline(schema, children, &[], &mut inline)?;
        Fragment::from_array(inline)
    } else {
        let mut blocks = Vec::new();
        for child in children {
            match child {
                XmlNode::Text(t) if t.trim().is_empty() => {}
                XmlNode::Text(t) => {
                    return Err(Error::Other(
                        format!("unexpected text {:?} inside container <{tag}>", t.trim()).into(),
                    ));
                }
                XmlNode::Element { .. } => blocks.push(build_block_node(schema, child)?),
            }
        }
        Fragment::from_array(blocks)
    };

    if check_content {
        nt.create_checked(Some(&attr_map), content, &[])
    } else {
        nt.create(Some(&attr_map), content, &[])
    }
}
