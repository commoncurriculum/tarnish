//! Block location and container-aware plain-text search for articulated ProseMirror documents.

use tarnish::{Error, Node, Result};

use crate::id_list::{Bias, ElementId, IdList};

pub const OBJECT_CHARACTER: char = '\u{FFFC}';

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
) -> Result<(Node<'a>, usize)> {
    let el_id = ElementId::parse(raw_id)?;
    let pos = id_list.index_of(&el_id, Bias::None).ok_or_else(|| {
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
    Ok((node, pos))
}

pub fn collect_new_block_ids(
    doc: &Node<'_>,
    id_list: &IdList,
    id_gen: &crate::id_list::ElementIdGenerator,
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
    id_gen: &crate::id_list::ElementIdGenerator,
    out: &mut Vec<String>,
) -> Result<()> {
    let mut offset = 0usize;
    for i in 0..node.child_count() {
        let child = node.child(i)?;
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
}

pub fn whole_text_block<'a>(doc: &Node<'a>, id_list: &IdList, within: &str) -> Result<TextHit<'a>> {
    let (block, pos) = locate_block(doc, id_list, within)?;
    if !block.node_type().inline_content() {
        return Err(Error::Other(format!(
            "{within} is a <{}>, not a text block; replace without find rewrites one text block",
            block.node_type().name()
        )));
    }
    let end = block.content().size();
    Ok(TextHit {
        block,
        pos,
        start: 0,
        end,
    })
}

/// Finds `needle` in the plain text of `within` (or all text blocks inside it if `within` is a
/// container), returning the exact child text block and ProseMirror content offsets.
pub fn find_match<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    within: &str,
    needle: &str,
    nth: Option<usize>,
) -> Result<TextHit<'a>> {
    if needle.is_empty() {
        return Err(Error::Other("find is empty".into()));
    }
    let (scope, scope_pos) = locate_block(doc, id_list, within)?;
    let mut text_blocks = Vec::new();
    collect_text_blocks(&scope, scope_pos, &mut text_blocks)?;

    let mut hits = Vec::new();
    for (block, pos) in text_blocks {
        let (plain, offsets) = inline_plain_text(&block)?;
        let mut search_from = 0usize;
        while let Some(rel) = plain[search_from..].find(needle) {
            let byte_start = search_from + rel;
            let byte_end = byte_start + needle.len();
            let char_start = plain[..byte_start].chars().count();
            let char_end = char_start + needle.chars().count();
            hits.push(TextHit {
                block: block.clone(),
                pos,
                start: offsets[char_start],
                end: offsets[char_end],
            });
            search_from = byte_end;
        }
    }

    if hits.is_empty() {
        return Err(Error::Other(format!("\"{needle}\" is not in {within}")));
    }
    match nth {
        None if hits.len() > 1 => Err(Error::Other(format!(
            "\"{needle}\" appears {} times; add nth or a longer find",
            hits.len()
        ))),
        Some(n) if n == 0 || n > hits.len() => Err(Error::Other(format!(
            "\"{needle}\" appears {} times, so there is no match {n}",
            hits.len()
        ))),
        Some(n) => Ok(hits.swap_remove(n - 1)),
        None => Ok(hits.swap_remove(0)),
    }
}

fn collect_text_blocks<'a>(
    node: &Node<'a>,
    pos: usize,
    out: &mut Vec<(Node<'a>, usize)>,
) -> Result<()> {
    if node.node_type().inline_content() {
        out.push((node.clone(), pos));
        return Ok(());
    }
    if node.node_type().is_leaf() {
        return Ok(());
    }
    let mut offset = 0usize;
    for i in 0..node.child_count() {
        let child = node.child(i)?;
        collect_text_blocks(&child, pos + 1 + offset, out)?;
        offset += child.node_size();
    }
    Ok(())
}

/// Builds the plain-text string for a textblock's inline content along with the ProseMirror
/// content offset at every Rust `char` boundary (plus one sentinel entry at the end).
pub fn inline_plain_text(block: &Node<'_>) -> Result<(String, Vec<usize>)> {
    let mut plain = String::new();
    let mut offsets = Vec::new();
    let mut pm_pos = 0usize;

    for i in 0..block.child_count() {
        let child = block.child(i)?;
        if child.is_text() {
            if let Some(s) = child.text().and_then(|t| t.as_str()) {
                for ch in s.chars() {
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
