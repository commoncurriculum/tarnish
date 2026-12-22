//! Schema-agnostic XML serialization matching `articulated-ops/src/xml/write.ts`.

use std::collections::HashMap;
use std::fmt::Write as _;

use tarnish::{Error, Mark, Node, NodeType, Result, Value, json};

use crate::id_list::IdList;

/// Optional host-managed block attributes omitted from XML (per node type name).
#[derive(Clone, Debug, Default)]
pub struct XmlOptions {
    pub managed_block_attrs: HashMap<String, Vec<String>>,
}

impl XmlOptions {
    pub fn from_json(val: Option<&Value>) -> Self {
        let mut managed_block_attrs = HashMap::new();
        if let Some(map) = val.and_then(Value::as_object) {
            for (node_name, list) in map {
                if let Some(arr) = list.as_array() {
                    let attrs: Vec<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect();
                    managed_block_attrs.insert(node_name.to_string(), attrs);
                }
            }
        }
        XmlOptions {
            managed_block_attrs,
        }
    }

    pub fn from_map(managed_block_attrs: HashMap<String, Vec<String>>) -> Self {
        XmlOptions {
            managed_block_attrs,
        }
    }

    pub fn is_managed(&self, node_name: &str, attr_name: &str) -> bool {
        self.managed_block_attrs
            .get(node_name)
            .is_some_and(|list| list.iter().any(|s| s == attr_name))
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

    let mut out = String::with_capacity(content_size.saturating_mul(6).max(256));
    out.push('<');
    out.push_str(doc_name);
    out.push_str(">\n");

    let mut offset = 0usize;
    for i in 0..doc.child_count() {
        let child = doc.child(i)?;
        if i > 0 {
            out.push('\n');
        }
        write_block(&child, offset, id_list, 2, opts, &mut out)?;
        offset += child.node_size();
    }

    out.push_str("\n</");
    out.push_str(doc_name);
    out.push('>');
    Ok(out)
}

fn write_indent(n: usize, out: &mut String) {
    for _ in 0..n {
        out.push(' ');
    }
}

fn write_block(
    node: &Node<'_>,
    pos: usize,
    id_list: &IdList,
    indent: usize,
    opts: &XmlOptions,
    out: &mut String,
) -> Result<()> {
    let nt = node.node_type();
    let name = nt.name();
    let (bunch_id, counter) = id_list.at(pos)?;

    write_indent(indent, out);
    out.push('<');
    out.push_str(name);
    // Write id="bunchId:counter" directly without allocating a temporary String per block.
    if bunch_id.contains('"') || bunch_id.contains('&') || bunch_id.contains('<') {
        let mut id_buf = String::with_capacity(bunch_id.len() + 12);
        let _ = write!(&mut id_buf, "{bunch_id}:{counter}");
        write_xml_attribute("id", &id_buf, out);
    } else {
        out.push_str(" id=\"");
        out.push_str(bunch_id);
        out.push(':');
        let _ = write!(out, "{counter}\"");
    }
    write_node_attrs(node, &nt, opts, out)?;

    if nt.is_leaf() {
        out.push_str("/>");
        return Ok(());
    }

    if nt.inline_content() {
        out.push('>');
        write_inline(node, true, out)?;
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
    for i in 0..node.child_count() {
        let child = node.child(i)?;
        if i > 0 {
            out.push('\n');
        }
        write_block(&child, pos + 1 + offset, id_list, indent + 2, opts, out)?;
        offset += child.node_size();
    }
    out.push('\n');
    write_indent(indent, out);
    out.push_str("</");
    out.push_str(name);
    out.push('>');
    Ok(())
}

fn write_inline(block: &Node<'_>, escape_edges: bool, out: &mut String) -> Result<()> {
    let (lead_end, tail_start) =
        if escape_edges && block.node_type().whitespace() != tarnish::Whitespace::Pre {
            edge_bounds(block)?
        } else {
            (0, block.content().size())
        };

    let mut open: Vec<Mark<'_>> = Vec::new();
    let mut offset = 0usize;

    for i in 0..block.child_count() {
        let child = block.child(i)?;
        let child_marks = child.marks();
        if !open.is_empty() || !child_marks.is_empty() {
            let mut common = 0usize;
            while common < open.len()
                && common < child_marks.len()
                && child_marks.get(common).is_some_and(|m| open[common] == m)
            {
                common += 1;
            }
            while open.len() > common {
                let m = open.pop().expect("open mark");
                out.push_str("</");
                out.push_str(m.mark_type().name());
                out.push('>');
            }
            for idx in common..child_marks.len() {
                let mark = child_marks.get(idx).expect("mark");
                let mt = mark.mark_type();
                out.push('<');
                out.push_str(mt.name());
                write_attrs_view(&mark.attrs(), &mt.spec().attrs, None, out);
                out.push('>');
                open.push(mark);
            }
        }

        if child.is_text() {
            let text = child.text().and_then(|t| t.as_str()).unwrap_or("");
            write_text_segment(text, offset, lead_end, tail_start, out);
        } else {
            let nt = child.node_type();
            let name = nt.name();
            out.push('<');
            out.push_str(name);
            write_attrs_view(&child.attrs(), &nt.spec().attrs, None, out);
            if nt.is_leaf() {
                out.push_str("/>");
            } else {
                out.push('>');
                write_inline(&child, false, out)?;
                out.push_str("</");
                out.push_str(name);
                out.push('>');
            }
        }

        offset += child.node_size();
    }

    while let Some(m) = open.pop() {
        out.push_str("</");
        out.push_str(m.mark_type().name());
        out.push('>');
    }
    Ok(())
}

fn value_ref_eq_value(vr: tarnish::chunk::ValueRef<'_>, def: &Value) -> bool {
    use tarnish::chunk::Kind;
    match (vr.kind(), def) {
        (Kind::Null, Value::Null) => true,
        (Kind::Bool(a), Value::Bool(b)) => a == *b,
        (Kind::Number(a), Value::Number(b)) => a == *b,
        (Kind::String(a), Value::String(b)) => a == b.as_str(),
        (Kind::Array(n), Value::Array(arr)) => {
            n as usize == arr.len()
                && vr
                    .items()
                    .zip(arr.iter())
                    .all(|(a, b)| value_ref_eq_value(a, b))
        }
        (Kind::Object(n), Value::Object(map)) => {
            n as usize == map.len()
                && vr
                    .entries()
                    .all(|(k, a)| map.get(k).is_some_and(|b| value_ref_eq_value(a, b)))
        }
        _ => false,
    }
}

fn is_default_attr_ref(
    spec_attrs: &[(String, tarnish::AttributeSpec)],
    key: &str,
    vr: tarnish::chunk::ValueRef<'_>,
) -> bool {
    spec_attrs.iter().find(|(k, _)| k == key).is_some_and(
        |(_, s)| matches!(s.default, tarnish::AttributeDefault::Value(ref def) if value_ref_eq_value(vr, def)),
    )
}

fn write_node_attrs(
    node: &Node<'_>,
    nt: &NodeType,
    opts: &XmlOptions,
    out: &mut String,
) -> Result<()> {
    let filter = if nt.is_inline() {
        None
    } else {
        Some((nt.name(), opts))
    };
    write_attrs_view(&node.attrs(), &nt.spec().attrs, filter, out);
    Ok(())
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
    let mut entries: Vec<(&str, tarnish::chunk::ValueRef<'_>)> = Vec::new();
    for (key, vr) in attrs.iter() {
        if let Some((node_name, opts)) = block_filter
            && (key == "id" || opts.is_managed(node_name, key))
        {
            continue;
        }
        if is_default_attr_ref(spec_attrs, key, vr) {
            continue;
        }
        entries.push((key, vr));
    }
    if entries.is_empty() {
        return;
    }
    if entries.len() > 1 {
        entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
    }
    for (key, vr) in entries {
        if let tarnish::chunk::Kind::String(s) = vr.kind() {
            write_xml_attribute(key, s, out);
        } else {
            let encoded = json::to_string(&vr.to_value());
            write_xml_attribute(key, &encoded, out);
        }
    }
}

pub fn write_xml_attribute(name: &str, value: &str, out: &mut String) {
    out.push(' ');
    out.push_str(name);
    let has_quote = value.as_bytes().contains(&b'"');
    if has_quote {
        out.push_str("='");
        write_escaped_attr(value, true, out);
        out.push('\'');
    } else {
        out.push_str("=\"");
        write_escaped_attr(value, false, out);
        out.push('"');
    }
}

fn write_escaped_attr(value: &str, single_quoted: bool, out: &mut String) {
    let needs_escape = value
        .bytes()
        .any(|b| matches!(b, b'&' | b'<' | b'\t' | b'\n' | b'\r') || (single_quoted && b == b'\''));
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
            c => out.push(c),
        }
    }
}

pub fn write_text_segment(
    text: &str,
    offset: usize,
    lead_end: usize,
    tail_start: usize,
    out: &mut String,
) {
    let needs_escape = text
        .bytes()
        .any(|b| matches!(b, b'&' | b'<' | b'>' | b'\r' | b'\n'));
    if !needs_escape {
        out.push_str(text);
        return;
    }
    let utf16_len: usize = if text.is_ascii() {
        text.len()
    } else {
        text.encode_utf16().count()
    };
    let a = lead_end.saturating_sub(offset).min(utf16_len);
    let b = tail_start.saturating_sub(offset).min(utf16_len).max(a);

    let mut pos16 = 0usize;
    let mut prev1 = '\0';
    let mut prev2 = '\0';
    for ch in text.chars() {
        let in_edge = pos16 < a || pos16 >= b;
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' if prev2 == ']' && prev1 == ']' => out.push_str("&gt;"),
            '\r' => out.push_str("&#13;"),
            '\n' if in_edge => out.push_str("&#10;"),
            c => out.push(c),
        }
        prev2 = prev1;
        prev1 = ch;
        pos16 += ch.len_utf16();
    }
}

fn is_xml_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

fn edge_bounds(block: &Node<'_>) -> Result<(usize, usize)> {
    let size = block.content().size();
    let mut lead_end = 0usize;
    for i in 0..block.child_count() {
        let child = block.child(i)?;
        if !child.is_text() {
            break;
        }
        let text = child.text().and_then(|t| t.as_str()).unwrap_or("");
        let mut space16 = 0usize;
        let mut all_space = true;
        for c in text.chars() {
            if is_xml_space(c) {
                space16 += c.len_utf16();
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
    for i in (0..block.child_count()).rev() {
        let child = block.child(i)?;
        if !child.is_text() {
            break;
        }
        let text = child.text().and_then(|t| t.as_str()).unwrap_or("");
        let mut space16 = 0usize;
        let mut all_space = true;
        for c in text.chars().rev() {
            if is_xml_space(c) {
                space16 += c.len_utf16();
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

    Ok((lead_end, tail_start))
}
