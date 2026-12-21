//! Minimal, schema-agnostic XML fragment parser for articulated XML edits.
//!
//! Parses inline or block XML fragments (`<tag attr="val">...</tag>`, `<tag/>`, text, and
//! XML character/entity references) into an AST and builds `tarnish::Node` / `tarnish::Mark`
//! values against any runtime ProseMirror `Schema`.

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

struct Parser<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Parser { src, pos: 0 }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn skip_ws(&mut self) {
        while let Some(c) = self.peek() {
            if matches!(c, ' ' | '\t' | '\r' | '\n') {
                self.bump();
            } else {
                break;
            }
        }
    }

    fn parse_nodes(&mut self, stop_tag: Option<&str>) -> Result<Vec<XmlNode>> {
        let mut nodes = Vec::new();
        while self.pos < self.src.len() {
            if self.rest().starts_with("</") {
                if let Some(expected) = stop_tag {
                    self.pos += 2;
                    let name = self.read_name()?;
                    self.skip_ws();
                    if self.bump() != Some('>') {
                        return Err(Error::Other(
                            format!("expected '>' closing </{name}>").into(),
                        ));
                    }
                    if name != expected {
                        return Err(Error::Other(
                            format!("mismatched closing tag </{name}>, expected </{expected}>")
                                .into(),
                        ));
                    }
                    return Ok(nodes);
                }
                return Err(Error::Other("unexpected closing tag".into()));
            }
            if self.peek() == Some('<') {
                nodes.push(self.parse_element()?);
            } else {
                let start = self.pos;
                while let Some(c) = self.peek() {
                    if c == '<' {
                        break;
                    }
                    self.bump();
                }
                let raw = &self.src[start..self.pos];
                let unescaped = unescape_xml(raw)?;
                if !unescaped.is_empty() {
                    nodes.push(XmlNode::Text(unescaped));
                }
            }
        }

        if let Some(expected) = stop_tag {
            return Err(Error::Other(format!("unclosed tag <{expected}>").into()));
        }
        Ok(nodes)
    }

    fn parse_element(&mut self) -> Result<XmlNode> {
        if self.bump() != Some('<') {
            return Err(Error::Other("expected '<'".into()));
        }
        let tag = self.read_name()?;
        let mut attrs = Vec::new();

        loop {
            self.skip_ws();
            if self.rest().starts_with("/>") {
                self.pos += 2;
                return Ok(XmlNode::Element {
                    tag,
                    attrs,
                    children: Vec::new(),
                });
            }
            if self.peek() == Some('>') {
                self.pos += 1;
                let children = self.parse_nodes(Some(&tag))?;
                return Ok(XmlNode::Element {
                    tag,
                    attrs,
                    children,
                });
            }
            if self.pos >= self.src.len() {
                return Err(Error::Other(format!("unclosed start tag <{tag}>").into()));
            }
            let name = self.read_name()?;
            self.skip_ws();
            if self.bump() != Some('=') {
                return Err(Error::Other(
                    format!("expected '=' after attribute \"{name}\" on <{tag}>").into(),
                ));
            }
            self.skip_ws();
            let quote = match self.bump() {
                Some(q @ ('"' | '\'')) => q,
                _ => {
                    return Err(Error::Other(
                        format!("expected quoted value for attribute \"{name}\" on <{tag}>").into(),
                    ));
                }
            };
            let val_start = self.pos;
            while let Some(c) = self.peek() {
                if c == quote {
                    break;
                }
                self.bump();
            }
            if self.bump() != Some(quote) {
                return Err(Error::Other(
                    format!("unterminated attribute \"{name}\" on <{tag}>").into(),
                ));
            }
            let raw_val = &self.src[val_start..self.pos - 1];
            attrs.push((name, unescape_xml(raw_val)?));
        }
    }

    fn read_name(&mut self) -> Result<String> {
        let start = self.pos;
        while let Some(c) = self.peek() {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.') {
                self.bump();
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(Error::Other("expected XML tag or attribute name".into()));
        }
        Ok(self.src[start..self.pos].to_owned())
    }
}

pub fn parse_xml_fragment(input: &str) -> Result<Vec<XmlNode>> {
    let mut parser = Parser::new(input);
    parser.parse_nodes(None)
}

pub fn unescape_xml(input: &str) -> Result<String> {
    if !input.contains('&') {
        return Ok(input.to_owned());
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        if ch != '&' {
            out.push(ch);
            continue;
        }
        let rest = &input[i + 1..];
        let Some(semi) = rest.find(';') else {
            return Err(Error::Other("unterminated XML entity".into()));
        };
        let entity = &rest[..semi];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            s if s.starts_with("#x") || s.starts_with("#X") => {
                let code = u32::from_str_radix(&s[2..], 16)
                    .map_err(|_| Error::Other(format!("invalid hex entity &{s};").into()))?;
                let c = char::from_u32(code).ok_or_else(|| {
                    Error::Other(format!("invalid Unicode codepoint &{s};").into())
                })?;
                out.push(c);
            }
            s if s.starts_with('#') => {
                let code: u32 = s[1..]
                    .parse()
                    .map_err(|_| Error::Other(format!("invalid numeric entity &{s};").into()))?;
                let c = char::from_u32(code).ok_or_else(|| {
                    Error::Other(format!("invalid Unicode codepoint &{s};").into())
                })?;
                out.push(c);
            }
            other => {
                return Err(Error::Other(format!("unknown XML entity &{other};").into()));
            }
        }
        // Advance iterator past `entity;`
        let target = i + 1 + semi;
        while let Some(&(next_i, _)) = chars.peek() {
            if next_i <= target {
                chars.next();
            } else {
                break;
            }
        }
    }
    Ok(out)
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
