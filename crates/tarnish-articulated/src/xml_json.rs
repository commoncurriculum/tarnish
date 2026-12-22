//! Direct, schema-validated streaming XML serialization from any [`tarnish::model::read::Json`]
//! source (including Elixir map terms via `tarnish-nif/src/view.rs` and [`tarnish::Value`]).
//!
//! Shares all XML escaping, indentation, ID formatting, and edge-whitespace rules with [`crate::xml`]
//! while avoiding intermediate `tarnish::Node` / `Chunk` construction on stateless read paths.

use std::borrow::Cow;

use tarnish::js::stack;
use tarnish::json::Value;
use tarnish::model::read::{Json, PropertyRef};
use tarnish::{Error, NodeType, Result, Schema, Whitespace, json};

use crate::id_list::IdList;
use crate::xml::{
    ESTIMATED_XML_BYTES_PER_POS, EdgeWhitespace, INDENT_STEP, MIN_XML_BUFFER_BYTES, XmlOptions,
    is_xml_space, is_xml_space_byte, write_block_id, write_indent, write_text_segment,
    write_xml_attribute,
};

/// Cap initial output buffer pre-allocation before document length is validated against `id_list`.
const MAX_INITIAL_XML_CAPACITY: usize = 64 * 1024;

fn write_prop_ref_xml(key: &str, prop_ref: PropertyRef<'_>, out: &mut String) {
    match prop_ref {
        PropertyRef::Text(s) => write_xml_attribute(key, s, out),
        PropertyRef::Value(Value::String(s)) => write_xml_attribute(key, s.as_str(), out),
        PropertyRef::Value(other) => {
            let encoded = json::to_string(other);
            write_xml_attribute(key, &encoded, out);
        }
    }
}

fn write_value_xml(key: &str, val: &Value, out: &mut String) {
    match val {
        Value::String(s) => write_xml_attribute(key, s.as_str(), out),
        other => {
            let encoded = json::to_string(other);
            write_xml_attribute(key, &encoded, out);
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct ResolvedMark<'s> {
    rank: usize,
    name: &'s str,
    attrs: Vec<(&'s str, Value)>,
}

enum InlineItem<'s, 'j, J> {
    Text {
        text: Cow<'j, str>,
        utf16_len: usize,
        marks: Vec<ResolvedMark<'s>>,
    },
    Node {
        node_type: NodeType<'s>,
        attrs: Option<J>,
        content: Option<J>,
        marks: Vec<ResolvedMark<'s>>,
    },
}

/// Serialize a ProseMirror JSON document directly into articulated XML without allocating an
/// intermediate `tarnish::Node` chunk.
///
/// Validates root type, every node and mark type against `schema`, all schema attribute checks,
/// non-empty text nodes, and exact `id_list.len() == content_size` parity before returning `Ok`.
pub fn to_xml_from_json<'s, 'j, J: Json<'j>>(
    schema: &'s Schema,
    root: J,
    id_list: &IdList,
    opts: &XmlOptions,
) -> Result<String> {
    let fields = root.fields(["type", "text", "content", "marks", "attrs"]);
    if fields.iter().all(Option::is_none) && !root.truthy() {
        return Err(Error::Range("Invalid input for Node.fromJSON".into()));
    }
    let [name_f, _text_f, content_f, marks_f, attrs_f] = fields;
    let _ = resolve_marks(schema, marks_f)?;
    let name = name_f.map_or(Ok(Cow::Borrowed("undefined")), Json::string)?;
    let top_type = schema.top_node_type();
    if name.as_ref() != top_type.name() {
        return Err(Error::Range(format!(
            "document root must be <{}>, got <{name}>",
            top_type.name()
        )));
    }
    top_type.visit_non_default_json_attrs(attrs_f, |_, _| {})?;

    let doc_name = top_type.name();
    let Some(content_val) = content_f.filter(|c| c.truthy()) else {
        if !id_list.is_empty() {
            return Err(Error::Range(format!(
                "the document has {} character ids for 0 positions",
                id_list.len()
            )));
        }
        return Ok(format!("<{doc_name}></{doc_name}>"));
    };

    let items = content_val
        .items()
        .ok_or_else(|| Error::Range("Invalid input for Fragment.fromJSON".into()))?;
    let mut iter = items.peekable();
    if iter.peek().is_none() {
        if !id_list.is_empty() {
            return Err(Error::Range(format!(
                "the document has {} character ids for 0 positions",
                id_list.len()
            )));
        }
        return Ok(format!("<{doc_name}></{doc_name}>"));
    }

    let capacity = id_list
        .len()
        .min(MAX_INITIAL_XML_CAPACITY / ESTIMATED_XML_BYTES_PER_POS)
        .saturating_mul(ESTIMATED_XML_BYTES_PER_POS)
        .max(MIN_XML_BUFFER_BYTES);
    let mut out = String::with_capacity(capacity);
    out.push('<');
    out.push_str(doc_name);
    out.push_str(">\n");

    let mut offset = 0usize;
    for (index, child) in iter.enumerate() {
        if index > 0 {
            out.push('\n');
        }
        offset += write_block_json(schema, child, offset, id_list, INDENT_STEP, opts, &mut out)?;
    }

    if id_list.len() != offset {
        return Err(Error::Range(format!(
            "the document has {} character ids for {offset} positions",
            id_list.len()
        )));
    }

    out.push_str("\n</");
    out.push_str(doc_name);
    out.push('>');
    Ok(out)
}

fn write_json_attrs<'s, 'j, J: Json<'j>>(
    node_type: &NodeType<'s>,
    attrs_f: Option<J>,
    block_filter: Option<(&str, &XmlOptions)>,
    out: &mut String,
) -> Result<()> {
    node_type.visit_non_default_json_attrs(attrs_f, |key, prop_ref| {
        if let Some((node_name, opts)) = block_filter
            && (key == "id" || opts.is_managed(node_name, key))
        {
            return;
        }
        write_prop_ref_xml(key, prop_ref, out);
    })
}

fn resolve_marks<'s, 'j, J: Json<'j>>(
    schema: &'s Schema,
    marks_f: Option<J>,
) -> Result<Vec<ResolvedMark<'s>>> {
    let Some(marks_val) = marks_f.filter(|m| m.truthy()) else {
        return Ok(Vec::new());
    };
    let items = marks_val
        .items()
        .ok_or_else(|| Error::Range("Invalid mark data for Node.fromJSON".into()))?;
    let mut set: Vec<ResolvedMark<'s>> = Vec::new();
    for item in items {
        if !item.truthy() {
            return Err(Error::Range("Invalid input for Mark.fromJSON".into()));
        }
        let [type_f, attrs_f] = item.fields(["type", "attrs"]);
        let name = type_f.map_or(Ok(Cow::Borrowed("undefined")), Json::string)?;
        let mark_type = schema
            .mark_type(&name)
            .ok_or_else(|| Error::Range(format!("There is no mark type {name} in this schema")))?;
        let mut attrs: Vec<(&'s str, Value)> = Vec::new();
        mark_type.visit_non_default_json_attrs(attrs_f, |key, prop_ref| {
            let val = match prop_ref {
                PropertyRef::Text(s) => Value::String(s.into()),
                PropertyRef::Value(v) => v.clone(),
            };
            attrs.push((key, val));
        })?;
        set.push(ResolvedMark {
            rank: mark_type.rank(),
            name: mark_type.name(),
            attrs,
        });
    }
    if set.len() > 1 {
        set.sort_by_key(|m| m.rank);
    }
    Ok(set)
}

fn validate_ignored_fragment<'s, 'j, J: Json<'j>>(
    schema: &'s Schema,
    content_f: Option<J>,
) -> Result<()> {
    let Some(content_val) = content_f.filter(|c| c.truthy()) else {
        return Ok(());
    };
    stack::grow(|| validate_ignored_fragment_inner(schema, content_val))
}

fn validate_ignored_fragment_inner<'s, 'j, J: Json<'j>>(
    schema: &'s Schema,
    content_val: J,
) -> Result<()> {
    let items = content_val
        .items()
        .ok_or_else(|| Error::Range("Invalid input for Fragment.fromJSON".into()))?;
    for child in items {
        let fields = child.fields(["type", "text", "content", "marks", "attrs"]);
        if fields.iter().all(Option::is_none) && !child.truthy() {
            return Err(Error::Range("Invalid input for Node.fromJSON".into()));
        }
        let [name_f, text_f, child_content, marks_f, attrs_f] = fields;
        let _ = resolve_marks(schema, marks_f)?;
        let name = name_f.map_or(Ok(Cow::Borrowed("undefined")), Json::string)?;
        if name.as_ref() == "text" {
            let text = text_f
                .and_then(Json::text)
                .ok_or_else(|| Error::Range("Invalid text node in JSON".into()))?;
            if text.is_empty() {
                return Err(Error::Range("Empty text nodes are not allowed".into()));
            }
            continue;
        }
        validate_ignored_fragment(schema, child_content)?;
        let node_type = schema
            .node_type(&name)
            .ok_or_else(|| Error::Range(format!("Unknown node type: {name}")))?;
        node_type.visit_non_default_json_attrs(attrs_f, |_, _| {})?;
    }
    Ok(())
}

fn write_block_json<'s, 'j, J: Json<'j>>(
    schema: &'s Schema,
    node: J,
    pos: usize,
    id_list: &IdList,
    indent: usize,
    opts: &XmlOptions,
    out: &mut String,
) -> Result<usize> {
    stack::grow(|| write_block_json_inner(schema, node, pos, id_list, indent, opts, out))
}

fn write_block_json_inner<'s, 'j, J: Json<'j>>(
    schema: &'s Schema,
    node: J,
    pos: usize,
    id_list: &IdList,
    indent: usize,
    opts: &XmlOptions,
    out: &mut String,
) -> Result<usize> {
    let fields = node.fields(["type", "text", "content", "marks", "attrs"]);
    if fields.iter().all(Option::is_none) && !node.truthy() {
        return Err(Error::Range("Invalid input for Node.fromJSON".into()));
    }
    let [name_f, text_f, content_f, marks_f, attrs_f] = fields;
    let _ = resolve_marks(schema, marks_f)?;
    let name_cow = name_f.map_or(Ok(Cow::Borrowed("undefined")), Json::string)?;
    let node_type = schema
        .node_type(&name_cow)
        .ok_or_else(|| Error::Range(format!("Unknown node type: {name_cow}")))?;
    let name = node_type.name();

    if node_type.is_text() {
        let text = text_f
            .and_then(Json::text)
            .ok_or_else(|| Error::Range("Invalid text node in JSON".into()))?;
        if text.is_empty() {
            return Err(Error::Range("Empty text nodes are not allowed".into()));
        }
        write_indent(indent, out);
        out.push('<');
        out.push_str(name);
        write_block_id(pos, id_list, out)?;
        out.push_str("/>");
        let len = if text.is_ascii() {
            text.len()
        } else {
            text.encode_utf16().count()
        };
        return Ok(len);
    }

    write_indent(indent, out);
    out.push('<');
    out.push_str(name);
    write_block_id(pos, id_list, out)?;
    let filter = (!node_type.is_inline()).then_some((name, opts));
    write_json_attrs(&node_type, attrs_f, filter, out)?;

    if node_type.is_leaf() {
        validate_ignored_fragment(schema, content_f)?;
        out.push_str("/>");
        return Ok(1);
    }

    if node_type.inline_content() {
        out.push('>');
        let escape_edges = if node_type.whitespace() == Whitespace::Pre {
            EdgeWhitespace::Preserve
        } else {
            EdgeWhitespace::Escape
        };
        let inner_size = write_inline_json(schema, content_f, escape_edges, out)?;
        out.push_str("</");
        out.push_str(name);
        out.push('>');
        return Ok(2 + inner_size);
    }

    let Some(content_val) = content_f.filter(|c| c.truthy()) else {
        out.push_str("></");
        out.push_str(name);
        out.push('>');
        return Ok(2);
    };
    let items = content_val
        .items()
        .ok_or_else(|| Error::Range("Invalid input for Fragment.fromJSON".into()))?;
    let mut iter = items.peekable();
    if iter.peek().is_none() {
        out.push_str("></");
        out.push_str(name);
        out.push('>');
        return Ok(2);
    }

    out.push_str(">\n");
    let mut offset = 0usize;
    for (index, child) in iter.enumerate() {
        if index > 0 {
            out.push('\n');
        }
        offset += write_block_json(
            schema,
            child,
            pos + 1 + offset,
            id_list,
            indent + INDENT_STEP,
            opts,
            out,
        )?;
    }
    out.push('\n');
    write_indent(indent, out);
    out.push_str("</");
    out.push_str(name);
    out.push('>');
    Ok(2 + offset)
}

fn write_inline_json<'s, 'j, J: Json<'j>>(
    schema: &'s Schema,
    content_f: Option<J>,
    escape_edges: EdgeWhitespace,
    out: &mut String,
) -> Result<usize> {
    stack::grow(|| write_inline_json_inner(schema, content_f, escape_edges, out))
}

fn write_inline_json_inner<'s, 'j, J: Json<'j>>(
    schema: &'s Schema,
    content_f: Option<J>,
    escape_edges: EdgeWhitespace,
    out: &mut String,
) -> Result<usize> {
    let Some(content_val) = content_f.filter(|c| c.truthy()) else {
        return Ok(0);
    };
    let raw_items = content_val
        .items()
        .ok_or_else(|| Error::Range("Invalid input for Fragment.fromJSON".into()))?;

    let mut items: Vec<InlineItem<'s, 'j, J>> = Vec::new();
    for child in raw_items {
        let fields = child.fields(["type", "text", "content", "marks", "attrs"]);
        if fields.iter().all(Option::is_none) && !child.truthy() {
            return Err(Error::Range("Invalid input for Node.fromJSON".into()));
        }
        let [name_f, text_f, child_content, marks_f, attrs_f] = fields;
        let marks = resolve_marks(schema, marks_f)?;
        let name = name_f.map_or(Ok(Cow::Borrowed("undefined")), Json::string)?;
        if name.as_ref() == "text" {
            let text = text_f
                .and_then(Json::text)
                .ok_or_else(|| Error::Range("Invalid text node in JSON".into()))?;
            if text.is_empty() {
                return Err(Error::Range("Empty text nodes are not allowed".into()));
            }
            let utf16_len = if text.is_ascii() {
                text.len()
            } else {
                text.encode_utf16().count()
            };
            if let Some(InlineItem::Text {
                text: prev_text,
                utf16_len: prev_len,
                marks: prev_marks,
            }) = items.last_mut()
                && *prev_marks == marks
            {
                prev_text.to_mut().push_str(&text);
                *prev_len += utf16_len;
            } else {
                items.push(InlineItem::Text {
                    text,
                    utf16_len,
                    marks,
                });
            }
        } else {
            let node_type = schema
                .node_type(&name)
                .ok_or_else(|| Error::Range(format!("Unknown node type: {name}")))?;
            items.push(InlineItem::Node {
                node_type,
                attrs: attrs_f,
                content: child_content,
                marks,
            });
        }
    }

    if items.is_empty() {
        return Ok(0);
    }

    let (lead_end, tail_start_item) = if escape_edges == EdgeWhitespace::Escape {
        edge_bounds_inline(&items)
    } else {
        (0, None)
    };

    let mut open: Vec<ResolvedMark<'s>> = Vec::new();
    let mut offset = 0usize;

    for (idx, item) in items.into_iter().enumerate() {
        let child_marks = match &item {
            InlineItem::Text { marks, .. } | InlineItem::Node { marks, .. } => marks,
        };
        if !open.is_empty() || !child_marks.is_empty() {
            let common = open
                .iter()
                .zip(child_marks.iter())
                .take_while(|(left, right)| *left == *right)
                .count();
            for mark in open.drain(common..).rev() {
                out.push_str("</");
                out.push_str(mark.name);
                out.push('>');
            }
            for mark in child_marks.iter().skip(common) {
                out.push('<');
                out.push_str(mark.name);
                for (k, v) in &mark.attrs {
                    write_value_xml(k, v, out);
                }
                out.push('>');
                open.push(mark.clone());
            }
        }

        match item {
            InlineItem::Text {
                text, utf16_len, ..
            } => {
                let item_tail_start = match tail_start_item {
                    Some((tail_idx, cut_in_item)) if idx == tail_idx => offset + cut_in_item,
                    Some((tail_idx, _)) if idx > tail_idx => offset,
                    _ => usize::MAX,
                };
                write_text_segment(&text, offset, lead_end, item_tail_start, out);
                offset += utf16_len;
            }
            InlineItem::Node {
                node_type,
                attrs,
                content,
                ..
            } => {
                let name = node_type.name();
                out.push('<');
                out.push_str(name);
                write_json_attrs(&node_type, attrs, None, out)?;
                if node_type.is_leaf() {
                    validate_ignored_fragment(schema, content)?;
                    out.push_str("/>");
                    offset += 1;
                } else {
                    out.push('>');
                    let inner = write_inline_json(schema, content, EdgeWhitespace::Preserve, out)?;
                    out.push_str("</");
                    out.push_str(name);
                    out.push('>');
                    offset += 2 + inner;
                }
            }
        }
    }

    for mark in open.into_iter().rev() {
        out.push_str("</");
        out.push_str(mark.name);
        out.push('>');
    }

    Ok(offset)
}

/// Returns `(lead_end_utf16, Some((tail_item_index, utf16_offset_within_tail_item)))`.
fn edge_bounds_inline<J>(items: &[InlineItem<'_, '_, J>]) -> (usize, Option<(usize, usize)>) {
    let mut lead_end = 0usize;
    if let Some(InlineItem::Text { text, .. }) = items.first()
        && text
            .as_bytes()
            .first()
            .copied()
            .is_some_and(is_xml_space_byte)
    {
        for item in items {
            let InlineItem::Text { text, .. } = item else {
                break;
            };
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
    }

    let mut tail_start: Option<(usize, usize)> = None;
    if let Some(InlineItem::Text { text, .. }) = items.last()
        && text
            .as_bytes()
            .last()
            .copied()
            .is_some_and(is_xml_space_byte)
    {
        for (idx, item) in items.iter().enumerate().rev() {
            let InlineItem::Text {
                text, utf16_len, ..
            } = item
            else {
                break;
            };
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
            if space16 > 0 {
                tail_start = Some((idx, utf16_len.saturating_sub(space16)));
            }
            if !all_space {
                break;
            }
        }
    }

    (lead_end, tail_start)
}
