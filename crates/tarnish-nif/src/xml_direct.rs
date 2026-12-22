//! Direct Elixir map -> articulated XML serializer.
//!
//! Skips `Node::from_json` / `Chunk` construction on `articulated_to_xml` for well-formed
//! ProseMirror JSON maps (string keys, known schema types), falling back to the full
//! `Node::from_json` + `to_xml` path on any irregular input or validation error.

use std::fmt::Write as _;

use rustler::types::atom;
use rustler::types::map::MapIterator;
use rustler::{Binary, Encoder, Env, Term, TermType};
use tarnish::{AttributeDefault, AttributeSpec, Schema, Value, Whitespace, json};
use tarnish_articulated::id_list::IdList;
use tarnish_articulated::xml::{XmlOptions, write_text_segment, write_xml_attribute};

use crate::term::Reader;

pub enum DirectOutcome {
    Ok(String),
    Heavy,
    Fallback,
}

struct DirectWriter<'a, 's> {
    schema: &'s Schema,
    id_list: &'s IdList,
    opts: &'s XmlOptions,
    keys: [Term<'a>; 5],
    left: usize,
    out: String,
}

#[derive(Clone)]
struct MarkEntry<'a> {
    name: &'a str,
    rank: usize,
    attrs_term: Option<Term<'a>>,
    rendered_attrs: String,
}

impl PartialEq for MarkEntry<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.rank == other.rank && self.rendered_attrs == other.rendered_attrs
    }
}

enum Fail {
    Heavy,
    Fallback,
}

impl<'a, 's> DirectWriter<'a, 's> {
    fn new(
        env: Env<'a>,
        schema: &'s Schema,
        id_list: &'s IdList,
        opts: &'s XmlOptions,
        weight_limit: usize,
    ) -> Self {
        let keys = [
            "type".encode(env),
            "text".encode(env),
            "content".encode(env),
            "marks".encode(env),
            "attrs".encode(env),
        ];
        DirectWriter {
            schema,
            id_list,
            opts,
            keys,
            left: weight_limit,
            out: String::with_capacity(id_list.len().saturating_mul(6).max(256)),
        }
    }

    #[inline]
    fn weigh(&mut self, w: usize) -> Result<(), Fail> {
        match self.left.checked_sub(w) {
            Some(rem) => {
                self.left = rem;
                Ok(())
            }
            None => Err(Fail::Heavy),
        }
    }

    #[inline]
    fn term_str(&mut self, term: Term<'a>) -> Result<&'a str, Fail> {
        let bin = Binary::from_term(term).map_err(|_| Fail::Fallback)?;
        let bytes = bin.as_slice();
        self.weigh(1 + bytes.len())?;
        std::str::from_utf8(bytes).map_err(|_| Fail::Fallback)
    }

    #[inline]
    fn map_get_str(&mut self, map: Term<'a>, key_idx: usize) -> Result<Option<&'a str>, Fail> {
        match map.map_get(self.keys[key_idx]) {
            Ok(v) => Ok(Some(self.term_str(v)?)),
            Err(_) => Ok(None),
        }
    }

    fn run(mut self, doc_term: Term<'a>) -> DirectOutcome {
        match self.write_doc(doc_term) {
            Ok(()) => DirectOutcome::Ok(self.out),
            Err(Fail::Heavy) => DirectOutcome::Heavy,
            Err(Fail::Fallback) => DirectOutcome::Fallback,
        }
    }

    fn write_doc(&mut self, doc_term: Term<'a>) -> Result<(), Fail> {
        if doc_term.get_type() != TermType::Map {
            return Err(Fail::Fallback);
        }
        let Some(doc_name) = self.map_get_str(doc_term, 0)? else {
            return Err(Fail::Fallback);
        };
        if doc_name != self.schema.top_node_type().name() {
            return Err(Fail::Fallback);
        }
        let content_list = doc_term.map_get(self.keys[2]).ok();
        let mut children: Vec<Term<'a>> = Vec::new();
        if let Some(mut rest) = content_list {
            if !rest.is_list() {
                return Err(Fail::Fallback);
            }
            while let Ok((head, tail)) = rest.list_get_cell() {
                self.weigh(1)?;
                children.push(head);
                rest = tail;
            }
            if !rest.is_empty_list() {
                return Err(Fail::Fallback);
            }
        }

        if children.is_empty() {
            if !self.id_list.is_empty() {
                return Err(Fail::Fallback);
            }
            self.out.push('<');
            self.out.push_str(doc_name);
            self.out.push_str("></");
            self.out.push_str(doc_name);
            self.out.push('>');
            return Ok(());
        }

        self.out.push('<');
        self.out.push_str(doc_name);
        self.out.push_str(">\n");

        let mut offset = 0usize;
        for (i, child) in children.into_iter().enumerate() {
            if i > 0 {
                self.out.push('\n');
            }
            let size = self.write_block(child, offset, 2)?;
            offset += size;
        }

        if offset != self.id_list.len() {
            return Err(Fail::Fallback);
        }

        self.out.push_str("\n</");
        self.out.push_str(doc_name);
        self.out.push('>');
        Ok(())
    }

    fn write_block(&mut self, node: Term<'a>, pos: usize, indent: usize) -> Result<usize, Fail> {
        if node.get_type() != TermType::Map {
            return Err(Fail::Fallback);
        }
        self.weigh(2)?;
        let Some(name) = self.map_get_str(node, 0)? else {
            return Err(Fail::Fallback);
        };
        let Some(nt) = self.schema.node_type(name) else {
            return Err(Fail::Fallback);
        };
        if nt.is_text() || nt.is_inline() {
            return Err(Fail::Fallback);
        }
        let (bunch_id, counter) = self.id_list.at(pos).map_err(|_| Fail::Fallback)?;

        for _ in 0..indent {
            self.out.push(' ');
        }
        self.out.push('<');
        self.out.push_str(name);
        if bunch_id.contains('"') || bunch_id.contains('&') || bunch_id.contains('<') {
            let mut id_buf = String::with_capacity(bunch_id.len() + 12);
            let _ = write!(&mut id_buf, "{bunch_id}:{counter}");
            write_xml_attribute("id", &id_buf, &mut self.out);
        } else {
            self.out.push_str(" id=\"");
            self.out.push_str(bunch_id);
            self.out.push(':');
            let _ = write!(&mut self.out, "{counter}\"");
        }

        let attrs_term = node.map_get(self.keys[4]).ok();
        self.write_attrs(attrs_term, &nt.spec().attrs, Some(name))?;

        if nt.is_leaf() {
            if node.map_get(self.keys[2]).is_ok() {
                return Err(Fail::Fallback);
            }
            self.out.push_str("/>");
            return Ok(1);
        }

        let content_list = node.map_get(self.keys[2]).ok();

        if nt.inline_content() {
            self.out.push('>');
            let inner_size = match content_list {
                Some(list) => self.write_inline(list, nt.whitespace() != Whitespace::Pre)?,
                None => 0,
            };
            self.out.push_str("</");
            self.out.push_str(name);
            self.out.push('>');
            return Ok(inner_size + 2);
        }

        let mut children: Vec<Term<'a>> = Vec::new();
        if let Some(mut rest) = content_list {
            if !rest.is_list() {
                return Err(Fail::Fallback);
            }
            while let Ok((head, tail)) = rest.list_get_cell() {
                self.weigh(1)?;
                children.push(head);
                rest = tail;
            }
            if !rest.is_empty_list() {
                return Err(Fail::Fallback);
            }
        }

        if children.is_empty() {
            self.out.push_str("></");
            self.out.push_str(name);
            self.out.push('>');
            return Ok(2);
        }

        self.out.push_str(">\n");
        let mut inner = 0usize;
        for (i, child) in children.into_iter().enumerate() {
            if i > 0 {
                self.out.push('\n');
            }
            let sz = self.write_block(child, pos + 1 + inner, indent + 2)?;
            inner += sz;
        }
        self.out.push('\n');
        for _ in 0..indent {
            self.out.push(' ');
        }
        self.out.push_str("</");
        self.out.push_str(name);
        self.out.push('>');
        Ok(inner + 2)
    }

    fn write_inline(&mut self, list: Term<'a>, escape_edges: bool) -> Result<usize, Fail> {
        if !list.is_list() {
            return Err(Fail::Fallback);
        }
        let mut items: Vec<Term<'a>> = Vec::new();
        let mut rest = list;
        while let Ok((head, tail)) = rest.list_get_cell() {
            self.weigh(1)?;
            items.push(head);
            rest = tail;
        }
        if !rest.is_empty_list() {
            return Err(Fail::Fallback);
        }
        if items.is_empty() {
            return Ok(0);
        }

        // Fast-path: check if any text item has edge whitespace (`\n` at edges only matters if `\n` exists).
        let mut has_newline = false;
        let mut total_size = 0usize;
        let mut text_cache: Vec<Option<&'a str>> = Vec::with_capacity(items.len());
        let mut type_cache: Vec<&'a str> = Vec::with_capacity(items.len());

        for &item in &items {
            if item.get_type() != TermType::Map {
                return Err(Fail::Fallback);
            }
            let Some(name) = self.map_get_str(item, 0)? else {
                return Err(Fail::Fallback);
            };
            type_cache.push(name);
            if name == "text" {
                let Some(text) = self.map_get_str(item, 1)? else {
                    return Err(Fail::Fallback);
                };
                if text.is_empty() {
                    return Err(Fail::Fallback);
                }
                if escape_edges && text.as_bytes().contains(&b'\n') {
                    has_newline = true;
                }
                let u16_len = if text.is_ascii() {
                    text.len()
                } else {
                    text.encode_utf16().count()
                };
                total_size += u16_len;
                text_cache.push(Some(text));
            } else {
                let Some(nt) = self.schema.node_type(name) else {
                    return Err(Fail::Fallback);
                };
                if !nt.is_inline() || !nt.is_leaf() {
                    return Err(Fail::Fallback);
                }
                total_size += 1;
                text_cache.push(None);
            }
        }

        let (lead_end, tail_start) = if escape_edges && has_newline {
            compute_edge_bounds(&text_cache, total_size)
        } else {
            (0, total_size)
        };

        let mut open: Vec<MarkEntry<'a>> = Vec::new();
        let mut offset = 0usize;

        for (idx, &item) in items.iter().enumerate() {
            let child_marks = self.read_marks(item)?;
            if !open.is_empty() || !child_marks.is_empty() {
                let mut common = 0usize;
                while common < open.len()
                    && common < child_marks.len()
                    && open[common] == child_marks[common]
                {
                    common += 1;
                }
                while open.len() > common {
                    let m = open.pop().expect("open mark");
                    self.out.push_str("</");
                    self.out.push_str(m.name);
                    self.out.push('>');
                }
                for m in child_marks.into_iter().skip(common) {
                    self.out.push('<');
                    self.out.push_str(m.name);
                    self.out.push_str(&m.rendered_attrs);
                    self.out.push('>');
                    open.push(m);
                }
            }

            if let Some(text) = text_cache[idx] {
                write_text_segment(text, offset, lead_end, tail_start, &mut self.out);
                let u16_len = if text.is_ascii() {
                    text.len()
                } else {
                    text.encode_utf16().count()
                };
                offset += u16_len;
            } else {
                let name = type_cache[idx];
                let nt = self.schema.node_type(name).ok_or(Fail::Fallback)?;
                self.out.push('<');
                self.out.push_str(name);
                let attrs_term = item.map_get(self.keys[4]).ok();
                self.write_attrs(attrs_term, &nt.spec().attrs, None)?;
                self.out.push_str("/>");
                offset += 1;
            }
        }

        while let Some(m) = open.pop() {
            self.out.push_str("</");
            self.out.push_str(m.name);
            self.out.push('>');
        }
        Ok(total_size)
    }

    fn read_marks(&mut self, item: Term<'a>) -> Result<Vec<MarkEntry<'a>>, Fail> {
        let Ok(mut rest) = item.map_get(self.keys[3]) else {
            return Ok(Vec::new());
        };
        if !rest.is_list() {
            return Err(Fail::Fallback);
        }
        if rest.is_empty_list() {
            return Ok(Vec::new());
        }
        let mut marks: Vec<MarkEntry<'a>> = Vec::new();
        while let Ok((head, tail)) = rest.list_get_cell() {
            self.weigh(1)?;
            if head.get_type() != TermType::Map {
                return Err(Fail::Fallback);
            }
            let Some(name) = self.map_get_str(head, 0)? else {
                return Err(Fail::Fallback);
            };
            let Some(mt) = self.schema.mark_type(name) else {
                return Err(Fail::Fallback);
            };
            let attrs_term = head.map_get(self.keys[4]).ok();
            let mut rendered_attrs = String::new();
            format_attrs_into(
                attrs_term,
                &mt.spec().attrs,
                None,
                self.opts,
                &mut self.left,
                &mut rendered_attrs,
            )?;
            marks.push(MarkEntry {
                name,
                rank: mt.rank(),
                attrs_term,
                rendered_attrs,
            });
            rest = tail;
        }
        if !rest.is_empty_list() {
            return Err(Fail::Fallback);
        }
        if marks.len() > 1 {
            marks.sort_by_key(|m| m.rank);
            // Duplicate marks or excludes: let full ProseMirror mark normalization handle it.
            for w in marks.windows(2) {
                if w[0].rank == w[1].rank {
                    return Err(Fail::Fallback);
                }
            }
            let _ = marks[0].attrs_term;
        }
        Ok(marks)
    }

    fn write_attrs(
        &mut self,
        attrs_term: Option<Term<'a>>,
        spec_attrs: &[(String, AttributeSpec)],
        block_node_name: Option<&str>,
    ) -> Result<(), Fail> {
        format_attrs_into(
            attrs_term,
            spec_attrs,
            block_node_name,
            self.opts,
            &mut self.left,
            &mut self.out,
        )
    }
}

fn format_attrs_into<'a>(
    attrs_term: Option<Term<'a>>,
    spec_attrs: &[(String, AttributeSpec)],
    block_node_name: Option<&str>,
    opts: &XmlOptions,
    left: &mut usize,
    out: &mut String,
) -> Result<(), Fail> {
    if spec_attrs.is_empty() {
        return Ok(());
    }
    let Some(map) = attrs_term else {
        // Missing attrs map is valid only if all spec attrs have defaults (then none are written).
        for (_, spec) in spec_attrs {
            if !matches!(spec.default, AttributeDefault::Value(_)) {
                return Err(Fail::Fallback);
            }
        }
        return Ok(());
    };
    if map.get_type() != TermType::Map {
        return Err(Fail::Fallback);
    }
    let Ok(size) = map.map_size() else {
        return Err(Fail::Fallback);
    };
    *left = left.checked_sub(1 + size).ok_or(Fail::Heavy)?;

    let Some(iter) = MapIterator::new(map) else {
        return Err(Fail::Fallback);
    };

    let mut entries: Vec<(&'a str, Term<'a>)> = Vec::new();
    let mut seen_spec_count = 0usize;

    for (k_term, v_term) in iter {
        let Ok(k_bin) = Binary::from_term(k_term) else {
            return Err(Fail::Fallback);
        };
        let k_bytes = k_bin.as_slice();
        *left = left.checked_sub(1 + k_bytes.len()).ok_or(Fail::Heavy)?;
        let Ok(key) = std::str::from_utf8(k_bytes) else {
            return Err(Fail::Fallback);
        };

        let Some((_, spec)) = spec_attrs.iter().find(|(sk, _)| sk == key) else {
            // Extra unknown attr: ignored by ProseMirror `computeAttrs`, skip.
            continue;
        };
        seen_spec_count += 1;

        if let Some(node_name) = block_node_name
            && (key == "id" || opts.is_managed(node_name, key))
        {
            continue;
        }
        if let AttributeDefault::Value(ref def) = spec.default
            && term_eq_default(v_term, def)
        {
            continue;
        }
        entries.push((key, v_term));
    }

    // If any spec attr was omitted, verify it has a default (if so, its default is omitted anyway).
    if seen_spec_count < spec_attrs.len() {
        for (sk, spec) in spec_attrs {
            if !matches!(spec.default, AttributeDefault::Value(_))
                && !entries.iter().any(|(k, _)| *k == sk.as_str())
                && block_node_name.is_none_or(|nn| sk != "id" && !opts.is_managed(nn, sk))
            {
                return Err(Fail::Fallback);
            }
        }
    }

    if entries.is_empty() {
        return Ok(());
    }
    if entries.len() > 1 {
        entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
    }

    for (key, v_term) in entries {
        match v_term.get_type() {
            TermType::Binary => {
                let Ok(bin) = Binary::from_term(v_term) else {
                    return Err(Fail::Fallback);
                };
                let bytes = bin.as_slice();
                *left = left.checked_sub(1 + bytes.len()).ok_or(Fail::Heavy)?;
                let Ok(s) = std::str::from_utf8(bytes) else {
                    return Err(Fail::Fallback);
                };
                write_xml_attribute(key, s, out);
            }
            TermType::Atom if atom::nil() == v_term => write_xml_attribute(key, "null", out),
            TermType::Atom if atom::true_() == v_term => write_xml_attribute(key, "true", out),
            TermType::Atom if atom::false_() == v_term => write_xml_attribute(key, "false", out),
            TermType::Integer => {
                if let Ok(i) = v_term.decode::<i64>() {
                    let mut buf = String::with_capacity(20);
                    let _ = write!(&mut buf, "{i}");
                    write_xml_attribute(key, &buf, out);
                } else {
                    return Err(Fail::Fallback);
                }
            }
            _ => {
                let mut reader = Reader::new(*left);
                let val = match reader.read(v_term) {
                    Ok(v) => v,
                    Err(crate::term::Unread::Heavy) => return Err(Fail::Heavy),
                    Err(crate::term::Unread::NotJson) => return Err(Fail::Fallback),
                };
                let encoded = json::to_string(&val);
                write_xml_attribute(key, &encoded, out);
            }
        }
    }
    Ok(())
}

#[inline]
fn term_eq_default(term: Term<'_>, def: &Value) -> bool {
    match (term.get_type(), def) {
        (TermType::Atom, Value::Null) => atom::nil() == term,
        (TermType::Atom, Value::Bool(b)) => {
            if *b {
                atom::true_() == term
            } else {
                atom::false_() == term
            }
        }
        (TermType::Binary, Value::String(s)) => Binary::from_term(term)
            .ok()
            .is_some_and(|b| b.as_slice() == s.as_bytes()),
        (TermType::Integer, Value::Number(n)) => term
            .decode::<i64>()
            .ok()
            .is_some_and(|i| (i as f64) == n.as_f64()),
        (TermType::Float, Value::Number(n)) => {
            term.decode::<f64>().ok().is_some_and(|f| f == n.as_f64())
        }
        (TermType::List, Value::Array(arr)) if arr.is_empty() => term.is_empty_list(),
        (TermType::Map, Value::Object(map)) if map.is_empty() => term.map_size().ok() == Some(0),
        _ => false,
    }
}

fn compute_edge_bounds(texts: &[Option<&str>], total_size: usize) -> (usize, usize) {
    let mut lead_end = 0usize;
    for entry in texts {
        let Some(text) = entry else { break };
        let mut space16 = 0usize;
        let mut all_space = true;
        for c in text.chars() {
            if matches!(c, ' ' | '\t' | '\r' | '\n') {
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

    let mut tail_start = total_size;
    for entry in texts.iter().rev() {
        let Some(text) = entry else { break };
        let mut space16 = 0usize;
        let mut all_space = true;
        for c in text.chars().rev() {
            if matches!(c, ' ' | '\t' | '\r' | '\n') {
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
    (lead_end, tail_start)
}

pub fn try_to_xml<'a>(
    env: Env<'a>,
    schema: &Schema,
    doc_term: Term<'a>,
    id_list: &IdList,
    opts: &XmlOptions,
    weight_limit: usize,
) -> DirectOutcome {
    DirectWriter::new(env, schema, id_list, opts, weight_limit).run(doc_term)
}
