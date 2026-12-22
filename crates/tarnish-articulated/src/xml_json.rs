//! Direct, schema-validated streaming XML serialization from any [`tarnish::model::read::Json`]
//! source (including Elixir map terms via `tarnish-nif/src/view.rs` and [`tarnish::Value`]).
//!
//! Shares all XML escaping, indentation, ID formatting, and edge-whitespace rules with [`crate::xml`]
//! while avoiding intermediate `tarnish::Node` / `Chunk` construction on stateless read paths.

use std::borrow::Cow;

use tarnish::js::stack;
use tarnish::json::{Key, Value};
use tarnish::model::read::{Given, Json, Property};
use tarnish::{AttributeDefault, AttributeSpec, Error, NodeType, Result, Schema, Whitespace, json};

use crate::id_list::IdList;
use crate::xml::{
    ESTIMATED_XML_BYTES_PER_POS, EdgeWhitespace, INDENT_STEP, MIN_XML_BUFFER_BYTES, XmlOptions,
    is_xml_space, is_xml_space_byte, write_block_id, write_indent, write_text_segment,
    write_xml_attribute,
};

#[derive(Clone, Debug, PartialEq)]
enum AttrVal<'a> {
    Text(&'a str),
    Value(Value),
}

impl<'a> AttrVal<'a> {
    fn from_property(prop: Property<'a>) -> Self {
        match prop {
            Property::Text(s) => Self::Text(s),
            Property::Value(v) => Self::Value(v),
        }
    }

    fn eq_default(&self, default: &Value) -> bool {
        match (self, default) {
            (Self::Text(s), Value::String(d)) => *s == d.as_str(),
            (Self::Value(v), d) => v == d,
            _ => false,
        }
    }

    fn write_xml(&self, key: &str, out: &mut String) {
        match self {
            Self::Text(s) => write_xml_attribute(key, s, out),
            Self::Value(Value::String(s)) => write_xml_attribute(key, s.as_str(), out),
            Self::Value(other) => {
                let encoded = json::to_string(other);
                write_xml_attribute(key, &encoded, out);
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct ResolvedMark<'s, 'j> {
    rank: usize,
    name: &'s str,
    attrs: Vec<(&'s str, AttrVal<'j>)>,
}

enum InlineItem<'s, 'j, J> {
    Text {
        text: Cow<'j, str>,
        utf16_len: usize,
        marks: Vec<ResolvedMark<'s, 'j>>,
    },
    Node {
        node_type: NodeType<'s>,
        attrs: Option<J>,
        content: Option<J>,
        marks: Vec<ResolvedMark<'s, 'j>>,
    },
}

/// Serialize a ProseMirror JSON document directly into articulated XML without allocating an
/// intermediate `tarnish::Node` chunk.
///
/// Validates root type, every node and mark type against `schema`, required attributes, non-empty
/// text nodes, and exact `id_list.len() == content_size` parity before returning `Ok`.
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
    let [name_f, _text_f, content_f, _marks_f, attrs_f] = fields;
    let name = name_f.map_or(Ok(Cow::Borrowed("undefined")), Json::string)?;
    let top_type = schema.top_node_type();
    if name.as_ref() != top_type.name() {
        return Err(Error::Range(format!(
            "document root must be <{}>, got <{name}>",
            top_type.name()
        )));
    }
    validate_required_attrs(attrs_f, &top_type.spec().attrs)?;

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

fn validate_required_attrs<'a, J: Json<'a>>(
    attrs_f: Option<J>,
    spec_attrs: &[(String, AttributeSpec)],
) -> Result<()> {
    if spec_attrs.is_empty() {
        return Ok(());
    }
    let Some(attrs_val) = attrs_f else {
        for (key, spec) in spec_attrs {
            if matches!(spec.default, AttributeDefault::Required) {
                return Err(Error::Range(format!(
                    "No value supplied for attribute {key}"
                )));
            }
        }
        return Ok(());
    };
    let has_required = spec_attrs
        .iter()
        .any(|(_, spec)| matches!(spec.default, AttributeDefault::Required));
    if !has_required {
        return Ok(());
    }
    let names: Vec<Key> = spec_attrs
        .iter()
        .map(|(k, _)| Key::from(k.as_str()))
        .collect();
    let given = attrs_val.attrs(&names);
    for (idx, (key, spec)) in spec_attrs.iter().enumerate() {
        if !matches!(spec.default, AttributeDefault::Required) {
            continue;
        }
        let present = match &given {
            Given::Falsy(_) => false,
            Given::Object(map) => map.contains_key(key.as_str()),
            Given::Named(props) => props.get(idx).is_some_and(Option::is_some),
        };
        if !present {
            return Err(Error::Range(format!(
                "No value supplied for attribute {key}"
            )));
        }
    }
    Ok(())
}

fn resolve_non_default_attrs<'s, 'j, J: Json<'j>>(
    attrs_f: Option<J>,
    spec_attrs: &'s [(String, AttributeSpec)],
    block_filter: Option<(&str, &XmlOptions)>,
) -> Result<Vec<(&'s str, AttrVal<'j>)>> {
    if spec_attrs.is_empty() {
        return Ok(Vec::new());
    }
    let Some(attrs_val) = attrs_f else {
        for (key, spec) in spec_attrs {
            if matches!(spec.default, AttributeDefault::Required) {
                return Err(Error::Range(format!(
                    "No value supplied for attribute {key}"
                )));
            }
        }
        return Ok(Vec::new());
    };

    let names: Vec<Key> = spec_attrs
        .iter()
        .map(|(k, _)| Key::from(k.as_str()))
        .collect();
    let given = attrs_val.attrs(&names);
    let mut entries: Vec<(&'s str, AttrVal<'j>)> = Vec::new();

    match given {
        Given::Falsy(_) => {
            for (key, spec) in spec_attrs {
                if matches!(spec.default, AttributeDefault::Required) {
                    return Err(Error::Range(format!(
                        "No value supplied for attribute {key}"
                    )));
                }
            }
        }
        Given::Object(map) => {
            for (key, spec) in spec_attrs {
                let Some(val) = map.get(key.as_str()) else {
                    if matches!(spec.default, AttributeDefault::Required) {
                        return Err(Error::Range(format!(
                            "No value supplied for attribute {key}"
                        )));
                    }
                    continue;
                };
                if let Some((node_name, opts)) = block_filter
                    && (key == "id" || opts.is_managed(node_name, key))
                {
                    continue;
                }
                if matches!(&spec.default, AttributeDefault::Value(def) if val == def) {
                    continue;
                }
                entries.push((key.as_str(), AttrVal::Value(val.clone())));
            }
        }
        Given::Named(props) => {
            for ((key, spec), prop_opt) in spec_attrs.iter().zip(props.into_iter()) {
                let Some(prop) = prop_opt else {
                    if matches!(spec.default, AttributeDefault::Required) {
                        return Err(Error::Range(format!(
                            "No value supplied for attribute {key}"
                        )));
                    }
                    continue;
                };
                if let Some((node_name, opts)) = block_filter
                    && (key == "id" || opts.is_managed(node_name, key))
                {
                    continue;
                }
                let attr_val = AttrVal::from_property(prop);
                if matches!(&spec.default, AttributeDefault::Value(def) if attr_val.eq_default(def))
                {
                    continue;
                }
                entries.push((key.as_str(), attr_val));
            }
        }
    }

    if entries.len() > 1 {
        entries.sort_unstable_by(|left, right| left.0.cmp(right.0));
    }
    Ok(entries)
}

fn write_json_attrs<'s, 'j, J: Json<'j>>(
    attrs_f: Option<J>,
    spec_attrs: &'s [(String, AttributeSpec)],
    block_filter: Option<(&str, &XmlOptions)>,
    out: &mut String,
) -> Result<()> {
    let entries = resolve_non_default_attrs(attrs_f, spec_attrs, block_filter)?;
    for (key, val) in entries {
        val.write_xml(key, out);
    }
    Ok(())
}

fn resolve_marks<'s, 'j, J: Json<'j>>(
    schema: &'s Schema,
    marks_f: Option<J>,
) -> Result<Vec<ResolvedMark<'s, 'j>>> {
    let Some(marks_val) = marks_f.filter(|m| m.truthy()) else {
        return Ok(Vec::new());
    };
    let items = marks_val
        .items()
        .ok_or_else(|| Error::Range("Invalid mark list in JSON".into()))?;
    let mut set: Vec<ResolvedMark<'s, 'j>> = Vec::new();
    for item in items {
        if !item.truthy() {
            return Err(Error::Range("Invalid input for Mark.fromJSON".into()));
        }
        let [type_f, attrs_f] = item.fields(["type", "attrs"]);
        let name = type_f.map_or(Ok(Cow::Borrowed("undefined")), Json::string)?;
        let mark_type = schema
            .mark_type(&name)
            .ok_or_else(|| Error::Range(format!("There is no mark type {name} in this schema")))?;
        let attrs = resolve_non_default_attrs(attrs_f, &mark_type.spec().attrs, None)?;
        let next = ResolvedMark {
            rank: mark_type.rank(),
            name: mark_type.name(),
            attrs,
        };
        if set.contains(&next) {
            continue;
        }
        set.retain(|existing| {
            schema
                .mark_type(existing.name)
                .is_none_or(|existing_type| !mark_type.excludes(&existing_type))
        });
        set.push(next);
    }
    if set.len() > 1 {
        set.sort_by_key(|m| m.rank);
    }
    Ok(set)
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
    write_json_attrs(attrs_f, &node_type.spec().attrs, filter, out)?;

    if node_type.is_leaf() {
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
            items.push(InlineItem::Text {
                text,
                utf16_len,
                marks,
            });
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

    let mut open: Vec<ResolvedMark<'s, 'j>> = Vec::new();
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
                    v.write_xml(k, out);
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
                write_json_attrs(attrs, &node_type.spec().attrs, None, out)?;
                if node_type.is_leaf() {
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
