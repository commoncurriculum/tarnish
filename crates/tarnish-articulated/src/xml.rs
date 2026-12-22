//! Schema-agnostic XML serialization matching `articulated-ops/src/xml/write.ts`.

use std::collections::HashMap;
use std::fmt::Write as _;

use tarnish::chunk::{Kind, ValueRef};
use tarnish::js::stack;
use tarnish::{Error, Mark, Node, NodeType, Result, Value, json};

use crate::id_list::IdList;

/// Empirical average XML output bytes per ProseMirror UTF-16 position (tags + ids + attrs).
pub(crate) const ESTIMATED_XML_BYTES_PER_POS: usize = 6;
/// Minimum initial buffer size for serialized XML output.
pub(crate) const MIN_XML_BUFFER_BYTES: usize = 256;
/// Spaces added per nesting level in block XML output.
pub(crate) const INDENT_STEP: usize = 2;
/// Maximum formatted length of `:` plus a `u64` counter (1 + 20 digits).
const MAX_COUNTER_SUFFIX_LEN: usize = 21;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EdgeWhitespace {
    Escape,
    Preserve,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuoteStyle {
    Single,
    Double,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EdgeBounds {
    pub(crate) lead_end: usize,
    pub(crate) tail_start: usize,
}

/// Optional host-managed block attributes omitted from XML (per node type name).
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct XmlOptions {
    managed_block_attrs: HashMap<String, Vec<String>>,
}

impl From<HashMap<String, Vec<String>>> for XmlOptions {
    fn from(managed_block_attrs: HashMap<String, Vec<String>>) -> Self {
        Self {
            managed_block_attrs,
        }
    }
}

impl XmlOptions {
    /// Parse a `managedBlockAttrs` JSON map (`{ "nodeType": ["attr1", ...] }`), failing closed on
    /// mistyped values so managed-attribute enforcement cannot be silently disabled.
    pub fn try_from_json(val: Option<&Value>) -> Result<Self> {
        let mut managed_block_attrs = HashMap::new();
        let Some(val) = val else {
            return Ok(Self {
                managed_block_attrs,
            });
        };
        if val.is_null() {
            return Ok(Self {
                managed_block_attrs,
            });
        }
        let map = val
            .as_object()
            .ok_or_else(|| Error::Type("managedBlockAttrs must be an object".into()))?;
        for (node_name, list) in map {
            let arr = list.as_array().ok_or_else(|| {
                Error::Type(format!(
                    "managedBlockAttrs.{node_name} must be an array of strings"
                ))
            })?;
            let mut attrs = Vec::with_capacity(arr.len());
            for item in arr {
                let name = item.as_str().ok_or_else(|| {
                    Error::Type(format!(
                        "managedBlockAttrs.{node_name} entries must be strings"
                    ))
                })?;
                attrs.push(name.to_owned());
            }
            managed_block_attrs.insert(node_name.to_string(), attrs);
        }
        Ok(Self {
            managed_block_attrs,
        })
    }

    /// Parse a `managedBlockAttrs` JSON map (`{ "nodeType": ["attr1", ...] }`), ignoring mistyped
    /// entries. Prefer [`Self::try_from_json`] for untrusted or policy-bearing specifications.
    #[must_use]
    pub fn from_json(val: Option<&Value>) -> Self {
        Self::try_from_json(val).unwrap_or_default()
    }

    /// Return the managed attribute names configured for `node_name`.
    #[must_use]
    pub fn managed_for(&self, node_name: &str) -> &[String] {
        self.managed_block_attrs
            .get(node_name)
            .map_or(&[], Vec::as_slice)
    }

    /// Whether `attr_name` is managed on `node_name`.
    #[must_use]
    pub fn is_managed(&self, node_name: &str, attr_name: &str) -> bool {
        self.managed_for(node_name)
            .iter()
            .any(|managed| managed == attr_name)
    }
}

/// Serialize a ProseMirror document + its `IdList` into articulated XML.
pub fn to_xml(doc: &Node<'_>, id_list: &IdList, opts: &XmlOptions) -> Result<String> {
    let content_size = doc.content().size();
    if id_list.len() != content_size {
        return Err(Error::Range(format!(
            "the document has {} character ids for {content_size} positions",
            id_list.len()
        )));
    }

    let doc_name = doc.node_type().name();
    if doc.child_count() == 0 {
        return Ok(format!("<{doc_name}></{doc_name}>"));
    }

    let capacity = content_size
        .saturating_mul(ESTIMATED_XML_BYTES_PER_POS)
        .max(MIN_XML_BUFFER_BYTES);
    let mut out = String::with_capacity(capacity);
    out.push('<');
    out.push_str(doc_name);
    out.push_str(">\n");

    let mut offset = 0usize;
    for index in 0..doc.child_count() {
        let child = doc.child(index)?;
        if index > 0 {
            out.push('\n');
        }
        write_block(&child, offset, id_list, INDENT_STEP, opts, &mut out)?;
        offset += child.node_size();
    }

    out.push_str("\n</");
    out.push_str(doc_name);
    out.push('>');
    Ok(out)
}

const MAX_XML_INDENT_SPACES: usize = 128;

pub(crate) fn write_indent(spaces: usize, out: &mut String) {
    const SPACES: &str = "                                                                ";
    let mut left = spaces.min(MAX_XML_INDENT_SPACES);
    while left > 0 {
        let n = left.min(SPACES.len());
        out.push_str(&SPACES[..n]);
        left -= n;
    }
}

pub(crate) fn write_u64(mut n: u64, out: &mut String) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    if let Ok(s) = std::str::from_utf8(&buf[i..]) {
        out.push_str(s);
    }
}

pub(crate) fn write_block_id(pos: usize, id_list: &IdList, out: &mut String) -> Result<()> {
    let (bunch_id, counter) = id_list.at(pos)?;
    if bunch_id
        .bytes()
        .any(|byte| matches!(byte, b'"' | b'&' | b'<' | b'\t' | b'\n' | b'\r'))
    {
        let mut id_buf = String::with_capacity(bunch_id.len() + MAX_COUNTER_SUFFIX_LEN);
        let _ = write!(&mut id_buf, "{bunch_id}:{counter}");
        write_xml_attribute("id", &id_buf, out);
    } else {
        out.push_str(" id=\"");
        out.push_str(bunch_id);
        out.push(':');
        write_u64(counter, out);
        out.push('"');
    }
    Ok(())
}

fn write_block(
    node: &Node<'_>,
    pos: usize,
    id_list: &IdList,
    indent: usize,
    opts: &XmlOptions,
    out: &mut String,
) -> Result<()> {
    stack::grow(|| write_block_inner(node, pos, id_list, indent, opts, out))
}

fn write_block_inner(
    node: &Node<'_>,
    pos: usize,
    id_list: &IdList,
    indent: usize,
    opts: &XmlOptions,
    out: &mut String,
) -> Result<()> {
    let node_type = node.node_type();
    let name = node_type.name();

    write_indent(indent, out);
    out.push('<');
    out.push_str(name);
    write_block_id(pos, id_list, out)?;
    write_node_attrs(node, &node_type, opts, out);

    if node_type.is_leaf() {
        out.push_str("/>");
        return Ok(());
    }

    if node_type.inline_content() {
        out.push('>');
        write_inline(node, EdgeWhitespace::Escape, out)?;
        out.push_str("</");
        out.push_str(name);
        out.push('>');
        return Ok(());
    }

    if node.child_count() == 0 {
        out.push_str("></");
        out.push_str(name);
        out.push('>');
        return Ok(());
    }

    out.push_str(">\n");
    let mut offset = 0usize;
    for index in 0..node.child_count() {
        let child = node.child(index)?;
        if index > 0 {
            out.push('\n');
        }
        write_block(
            &child,
            pos + 1 + offset,
            id_list,
            indent + INDENT_STEP,
            opts,
            out,
        )?;
        offset += child.node_size();
    }
    out.push('\n');
    write_indent(indent, out);
    out.push_str("</");
    out.push_str(name);
    out.push('>');
    Ok(())
}

fn write_inline(block: &Node<'_>, escape_edges: EdgeWhitespace, out: &mut String) -> Result<()> {
    stack::grow(|| write_inline_inner(block, escape_edges, out))
}

fn write_inline_inner(
    block: &Node<'_>,
    escape_edges: EdgeWhitespace,
    out: &mut String,
) -> Result<()> {
    let bounds = if escape_edges == EdgeWhitespace::Escape
        && block.node_type().whitespace() != tarnish::Whitespace::Pre
    {
        edge_bounds(block)?
    } else {
        EdgeBounds {
            lead_end: 0,
            tail_start: block.content().size(),
        }
    };

    let mut open: Vec<Mark<'_>> = Vec::new();
    let mut offset = 0usize;

    for index in 0..block.child_count() {
        let child = block.child(index)?;
        let child_marks = child.marks();
        if !open.is_empty() || !child_marks.is_empty() {
            let common = open
                .iter()
                .zip(child_marks.iter())
                .take_while(|(left, right)| *left == right)
                .count();
            for mark in open.drain(common..).rev() {
                out.push_str("</");
                out.push_str(mark.mark_type().name());
                out.push('>');
            }
            for mark in child_marks.iter().skip(common) {
                let mark_type = mark.mark_type();
                out.push('<');
                out.push_str(mark_type.name());
                write_attrs_view(&mark.attrs(), &mark_type.spec().attrs, None, out);
                out.push('>');
                open.push(mark);
            }
        }

        if child.is_text() {
            if let Some(text) = child.text() {
                let lossy = text.to_string_lossy();
                write_text_segment(&lossy, offset, bounds.lead_end, bounds.tail_start, out);
            }
        } else {
            let node_type = child.node_type();
            let name = node_type.name();
            out.push('<');
            out.push_str(name);
            write_attrs_view(&child.attrs(), &node_type.spec().attrs, None, out);
            if node_type.is_leaf() {
                out.push_str("/>");
            } else {
                out.push('>');
                write_inline(&child, EdgeWhitespace::Preserve, out)?;
                out.push_str("</");
                out.push_str(name);
                out.push('>');
            }
        }

        offset += child.node_size();
    }

    for mark in open.into_iter().rev() {
        out.push_str("</");
        out.push_str(mark.mark_type().name());
        out.push('>');
    }
    Ok(())
}

fn value_ref_eq_value(value_ref: ValueRef<'_>, default: &Value) -> bool {
    match (value_ref.kind(), default) {
        (Kind::Null, Value::Null) => true,
        (Kind::Bool(a), Value::Bool(b)) => a == *b,
        (Kind::Number(a), Value::Number(b)) => a == *b,
        (Kind::String(a), Value::String(b)) => a == b.as_str(),
        (Kind::Array(n), Value::Array(arr)) => {
            n as usize == arr.len()
                && stack::grow(|| {
                    value_ref
                        .items()
                        .zip(arr.iter())
                        .all(|(a, b)| value_ref_eq_value(a, b))
                })
        }
        (Kind::Object(n), Value::Object(map)) => {
            n as usize == map.len()
                && stack::grow(|| {
                    value_ref
                        .entries()
                        .all(|(key, a)| map.get(key).is_some_and(|b| value_ref_eq_value(a, b)))
                })
        }
        _ => false,
    }
}

fn is_default_attr_ref(
    spec_attrs: &[(String, tarnish::AttributeSpec)],
    key: &str,
    value_ref: ValueRef<'_>,
) -> bool {
    spec_attrs.iter().find(|(k, _)| k == key).is_some_and(|(_, spec)| {
        matches!(spec.default, tarnish::AttributeDefault::Value(ref def) if value_ref_eq_value(value_ref, def))
    })
}

fn write_node_attrs(node: &Node<'_>, node_type: &NodeType, opts: &XmlOptions, out: &mut String) {
    let filter = if node_type.is_inline() {
        None
    } else {
        Some((node_type.name(), opts))
    };
    write_attrs_view(&node.attrs(), &node_type.spec().attrs, filter, out);
}

fn write_attrs_view(
    attrs: &tarnish::Attrs<'_>,
    spec_attrs: &[(String, tarnish::AttributeSpec)],
    block_filter: Option<(&str, &XmlOptions)>,
    out: &mut String,
) {
    if attrs.is_empty() {
        return;
    }
    let mut entries: Vec<(&str, ValueRef<'_>)> = Vec::new();
    for (key, value_ref) in attrs.iter() {
        if let Some((node_name, opts)) = block_filter
            && (key == "id" || opts.is_managed(node_name, key))
        {
            continue;
        }
        if is_default_attr_ref(spec_attrs, key, value_ref) {
            continue;
        }
        entries.push((key, value_ref));
    }
    if entries.is_empty() {
        return;
    }
    if entries.len() > 1 {
        entries.sort_unstable_by(|left, right| left.0.cmp(right.0));
    }
    for (key, value_ref) in entries {
        if let Kind::String(text) = value_ref.kind() {
            write_xml_attribute(key, text, out);
        } else {
            let encoded = json::to_string(&value_ref.to_value());
            write_xml_attribute(key, &encoded, out);
        }
    }
}

pub(crate) fn write_xml_attribute(name: &str, value: &str, out: &mut String) {
    out.push(' ');
    out.push_str(name);
    if value.as_bytes().contains(&b'"') {
        out.push_str("='");
        write_escaped_attr(value, QuoteStyle::Single, out);
        out.push('\'');
    } else {
        out.push_str("=\"");
        write_escaped_attr(value, QuoteStyle::Double, out);
        out.push('"');
    }
}

fn write_escaped_attr(value: &str, quote_style: QuoteStyle, out: &mut String) {
    let single_quoted = quote_style == QuoteStyle::Single;
    let needs_escape = value.bytes().any(|byte| {
        matches!(byte, b'&' | b'<' | b'\t' | b'\n' | b'\r') || (single_quoted && byte == b'\'')
    });
    if !needs_escape {
        out.push_str(value);
        return;
    }
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '\'' if single_quoted => out.push_str("&apos;"),
            '\t' => out.push_str("&#9;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            other => out.push(other),
        }
    }
}

pub(crate) fn write_text_segment(
    text: &str,
    offset: usize,
    lead_end: usize,
    tail_start: usize,
    out: &mut String,
) {
    let needs_escape = text
        .bytes()
        .any(|byte| matches!(byte, b'&' | b'<' | b'>' | b'\r' | b'\n'));
    if !needs_escape {
        out.push_str(text);
        return;
    }
    let utf16_len: usize = if text.is_ascii() {
        text.len()
    } else {
        text.encode_utf16().count()
    };
    let lead_cut = lead_end.saturating_sub(offset).min(utf16_len);
    let tail_cut = tail_start
        .saturating_sub(offset)
        .min(utf16_len)
        .max(lead_cut);

    let mut pos16 = 0usize;
    let mut prev1 = '\0';
    let mut prev2 = '\0';
    for ch in text.chars() {
        let in_edge = pos16 < lead_cut || pos16 >= tail_cut;
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' if prev2 == ']' && prev1 == ']' => out.push_str("&gt;"),
            '\r' => out.push_str("&#13;"),
            '\n' if in_edge => out.push_str("&#10;"),
            other => out.push(other),
        }
        prev2 = prev1;
        prev1 = ch;
        pos16 += ch.len_utf16();
    }
}

pub(crate) fn is_xml_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\r' | '\n')
}

pub(crate) fn is_xml_space_byte(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

fn edge_bounds(block: &Node<'_>) -> Result<EdgeBounds> {
    let count = block.child_count();
    let size = block.content().size();
    if count == 0 {
        return Ok(EdgeBounds {
            lead_end: 0,
            tail_start: 0,
        });
    }
    let mut lead_end = 0usize;
    for index in 0..count {
        let child = block.child(index)?;
        if !child.is_text() {
            break;
        }
        let text = child.text().and_then(|t| t.as_str()).unwrap_or("");
        if index == 0
            && !text
                .as_bytes()
                .first()
                .copied()
                .is_some_and(is_xml_space_byte)
        {
            break;
        }
        let mut space16 = 0usize;
        let mut all_space = true;
        for ch in text.chars() {
            if is_xml_space(ch) {
                space16 += ch.len_utf16();
            } else {
                all_space = false;
                break;
            }
        }
        lead_end += space16;
        if !all_space {
            break;
        }
    }

    let mut tail_start = size;
    for index in (0..count).rev() {
        let child = block.child(index)?;
        if !child.is_text() {
            break;
        }
        let text = child.text().and_then(|t| t.as_str()).unwrap_or("");
        if index + 1 == count
            && !text
                .as_bytes()
                .last()
                .copied()
                .is_some_and(is_xml_space_byte)
        {
            break;
        }
        let mut space16 = 0usize;
        let mut all_space = true;
        for ch in text.chars().rev() {
            if is_xml_space(ch) {
                space16 += ch.len_utf16();
            } else {
                all_space = false;
                break;
            }
        }
        tail_start = tail_start.saturating_sub(space16);
        if !all_space {
            break;
        }
    }

    Ok(EdgeBounds {
        lead_end,
        tail_start,
    })
}

#[cfg(test)]
mod tests {
    use tarnish::{Node, Schema, SchemaSpec, json};

    use super::{XmlOptions, to_xml};
    use crate::id_list::IdList;

    #[test]
    fn escapes_control_whitespace_in_bunch_id() {
        let spec = SchemaSpec::from_json(&json::json!({
            "nodes": {
                "doc": { "content": "paragraph+" },
                "paragraph": { "content": "text*" },
                "text": {}
            },
            "marks": {}
        }))
        .expect("spec");
        let schema = Schema::new(spec).expect("schema");
        let doc = Node::from_json(
            &schema,
            &json::json!({
                "type": "doc",
                "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "Hi" }] }]
            }),
        )
        .expect("doc");
        let id_list = IdList::from_compact_value(&json::json!({
            "bunchIds": ["a\tb\nc"],
            "signedCounts": [4],
            "startCounterDeltas": [],
            "startCounterValues": []
        }))
        .expect("id_list");
        let xml = to_xml(&doc, &id_list, &XmlOptions::default()).expect("xml");
        assert!(xml.contains("id=\"a&#9;b&#10;c:0\""), "got: {xml}");
    }
}
