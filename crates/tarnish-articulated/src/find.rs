//! Block location and container-aware plain-text search for articulated ProseMirror documents.

use tarnish::js::stack;
use tarnish::{Error, Node, Result, Schema};

use crate::id_list::{Bias, ElementId, ElementIdGenerator, IdList};
use crate::xml_parse::{self, XmlNode};

pub const OBJECT_CHARACTER: char = '\u{FFFC}';

#[derive(Clone, Debug)]
pub struct LocatedBlock<'a> {
    pub node: Node<'a>,
    pub pos: usize,
}

#[derive(Clone, Debug)]
pub struct TextHit<'a> {
    pub block: Node<'a>,
    pub pos: usize,
    pub start: usize,
    pub end: usize,
}

pub fn locate_block<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    raw_id: &str,
) -> Result<LocatedBlock<'a>> {
    let element_id: ElementId = raw_id.parse()?;
    let pos = id_list.index_of(&element_id, Bias::None).ok_or_else(|| {
        Error::Other(format!(
            "{raw_id} is not in the document; it may have been deleted, so read the document again"
        ))
    })? as usize;
    let node = doc.node_at(pos)?.ok_or_else(|| {
        Error::Other(format!(
            "{raw_id} is not a block id; copy ids from the id attributes in the document"
        ))
    })?;
    if node.node_type().is_inline() {
        return Err(Error::Other(format!(
            "{raw_id} is not a block id; copy ids from the id attributes in the document"
        )));
    }
    Ok(LocatedBlock { node, pos })
}

pub(crate) fn collect_new_block_ids(
    doc: &Node<'_>,
    id_list: &IdList,
    id_gen: &ElementIdGenerator,
) -> Result<Vec<String>> {
    if id_gen.emitted_count() == 0 {
        return Ok(Vec::new());
    }
    let mut ids = Vec::new();
    walk_new_block_ids(doc, 0, id_list, id_gen, &mut ids)?;
    Ok(ids)
}

fn walk_new_block_ids(
    node: &Node<'_>,
    base_pos: usize,
    id_list: &IdList,
    id_gen: &ElementIdGenerator,
    out: &mut Vec<String>,
) -> Result<()> {
    stack::grow(|| {
        let mut offset = 0usize;
        for index in 0..node.child_count() {
            let child = node.child(index)?;
            if !child.node_type().is_inline() {
                let pos = base_pos + offset;
                let (bunch_id, counter) = id_list.at(pos)?;
                if id_gen.owns_bunch(bunch_id) {
                    out.push(format!("{bunch_id}:{counter}"));
                }
                if !child.node_type().inline_content() && !child.node_type().is_leaf() {
                    walk_new_block_ids(&child, pos + 1, id_list, id_gen, out)?;
                }
            }
            offset += child.node_size();
        }
        Ok(())
    })
}

pub fn whole_text_block<'a>(doc: &Node<'a>, id_list: &IdList, within: &str) -> Result<TextHit<'a>> {
    let located = locate_block(doc, id_list, within)?;
    if !located.node.node_type().inline_content() {
        return Err(Error::Other(format!(
            "{within} is a <{}>, not a text block; replace without find rewrites one text block",
            located.node.node_type().name()
        )));
    }
    let end = located.node.content().size();
    Ok(TextHit {
        block: located.node,
        pos: located.pos,
        start: 0,
        end,
    })
}

/// Convert a `find` string copied from articulated XML into its plain text if it parses as valid
/// XML containing only known schema nodes/marks; otherwise treat it as literal plain text.
/// Matches `articulated-ops/src/xml/read.ts`'s `Xml.find()`.
#[must_use]
pub fn normalize_find_needle(schema: &Schema, source: &str) -> String {
    if !source.contains('<') && !source.contains('&') {
        return source.to_owned();
    }
    let Ok(children) = xml_parse::parse_xml_fragment(source) else {
        return source.to_owned();
    };
    if has_unknown_tag(schema, &children) {
        return source.to_owned();
    }
    let mut out = String::with_capacity(source.len());
    collect_find_plain_text(schema, &children, &mut out);
    out
}

fn has_unknown_tag(schema: &Schema, nodes: &[XmlNode]) -> bool {
    stack::grow(|| {
        for node in nodes {
            if let XmlNode::Element { tag, children, .. } = node {
                let is_known_node = schema
                    .node_type(tag)
                    .is_some_and(|node_type| !node_type.is_text());
                let is_known_mark = schema.mark_type(tag).is_some();
                if (!is_known_node && !is_known_mark) || has_unknown_tag(schema, children) {
                    return true;
                }
            }
        }
        false
    })
}

fn collect_find_plain_text(schema: &Schema, nodes: &[XmlNode], out: &mut String) {
    stack::grow(|| {
        for node in nodes {
            match node {
                XmlNode::Text(text) | XmlNode::EscapedText(text) => out.push_str(text),
                XmlNode::Element { tag, children, .. } => {
                    if let Some(node_type) = schema.node_type(tag) {
                        if node_type.is_leaf() {
                            out.push(OBJECT_CHARACTER);
                        } else {
                            collect_find_plain_text(schema, children, out);
                        }
                    } else {
                        collect_find_plain_text(schema, children, out);
                    }
                }
            }
        }
    });
}

/// Finds `needle` in the plain text of `within` (or all text blocks inside it if `within` is a
/// container), returning the exact child text block and ProseMirror content offsets.
pub fn find_match<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    within: &str,
    raw_needle: &str,
    nth: Option<usize>,
) -> Result<TextHit<'a>> {
    let needle = normalize_find_needle(doc.schema(), raw_needle);
    if needle.is_empty() {
        return Err(Error::Other("find is empty".into()));
    }
    let scope = locate_block(doc, id_list, within)?;
    let mut text_blocks = Vec::new();
    collect_text_blocks(&scope.node, scope.pos, &mut text_blocks)?;

    let needle_chars = needle.chars().count();
    let mut hits = Vec::new();
    for located in text_blocks {
        let (plain, offsets) = inline_plain_text(&located.node)?;
        let mut search_from = 0usize;
        let mut char_cursor = 0usize;
        while let Some(rel) = plain[search_from..].find(&needle) {
            let byte_start = search_from + rel;
            let byte_end = byte_start + needle.len();
            char_cursor += plain[search_from..byte_start].chars().count();
            let char_start = char_cursor;
            let char_end = char_start + needle_chars;
            hits.push(TextHit {
                block: located.node.clone(),
                pos: located.pos,
                start: offsets[char_start],
                end: offsets[char_end],
            });
            char_cursor = char_end;
            search_from = byte_end;
        }
    }

    if hits.is_empty() {
        return Err(Error::Other(format!("\"{raw_needle}\" is not in {within}")));
    }
    match nth {
        None if hits.len() > 1 => Err(Error::Other(format!(
            "\"{raw_needle}\" appears {} times; add nth or a longer find",
            hits.len()
        ))),
        Some(n) if n == 0 || n > hits.len() => Err(Error::Other(format!(
            "\"{raw_needle}\" appears {} times, so there is no match {n}",
            hits.len()
        ))),
        Some(n) => Ok(hits.swap_remove(n - 1)),
        None => Ok(hits.swap_remove(0)),
    }
}

fn collect_text_blocks<'a>(
    node: &Node<'a>,
    pos: usize,
    out: &mut Vec<LocatedBlock<'a>>,
) -> Result<()> {
    stack::grow(|| {
        if node.node_type().inline_content() {
            out.push(LocatedBlock {
                node: node.clone(),
                pos,
            });
            return Ok(());
        }
        if node.node_type().is_leaf() {
            return Ok(());
        }
        let mut offset = 0usize;
        for index in 0..node.child_count() {
            let child = node.child(index)?;
            collect_text_blocks(&child, pos + 1 + offset, out)?;
            offset += child.node_size();
        }
        Ok(())
    })
}

/// Builds the plain-text string for a textblock's inline content along with the ProseMirror
/// content offset at every Rust `char` boundary (plus one sentinel entry at the end).
pub(crate) fn inline_plain_text(block: &Node<'_>) -> Result<(String, Vec<usize>)> {
    let size = block.content().size();
    let mut plain = String::with_capacity(size);
    let mut offsets = Vec::with_capacity(size + 1);
    let mut pm_pos = 0usize;

    for index in 0..block.child_count() {
        let child = block.child(index)?;
        if child.is_text() {
            if let Some(text) = child.text() {
                let lossy = text.to_string_lossy();
                for ch in lossy.chars() {
                    offsets.push(pm_pos);
                    plain.push(ch);
                    pm_pos += ch.len_utf16();
                }
            }
        } else {
            offsets.push(pm_pos);
            plain.push(OBJECT_CHARACTER);
            pm_pos += child.node_size();
        }
    }
    offsets.push(pm_pos);
    Ok((plain, offsets))
}

#[cfg(test)]
mod tests {
    use tarnish::{Schema, SchemaSpec, json};

    use super::{OBJECT_CHARACTER, normalize_find_needle};

    #[test]
    fn normalizes_known_xml_markup_and_keeps_unknown_tags_literal() {
        let spec = SchemaSpec::from_json(&json::json!({
            "nodes": {
                "doc": { "content": "paragraph+" },
                "paragraph": { "content": "inline*" },
                "text": { "group": "inline" },
                "hardBreak": { "inline": true, "group": "inline" }
            },
            "marks": {
                "bold": {}
            }
        }))
        .expect("spec");
        let schema = Schema::new(spec).expect("schema");

        assert_eq!(
            normalize_find_needle(&schema, "hello <bold>world</bold>"),
            "hello world"
        );
        assert_eq!(
            normalize_find_needle(&schema, "a<hardBreak/>b"),
            format!("a{OBJECT_CHARACTER}b")
        );
        assert_eq!(
            normalize_find_needle(&schema, "1 <unknown> 2"),
            "1 <unknown> 2"
        );
    }
}
