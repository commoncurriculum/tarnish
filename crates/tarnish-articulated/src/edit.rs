//! Content-agnostic `updates_from_edit` covering all 7 articulated XML ops (`replace`, `mark`,
//! `set`, `insert`, `delete`, `split`, `join`, `rewrite`) on `tarnish`.

use std::collections::HashSet;

use tarnish::transform::{Mappable, MarkOp, Step, StepResult, Transform};
use tarnish::{Error, Fragment, Mark, Node, NodeType, Result, Slice, Value, json};

use crate::find::{collect_block_ids, find_match, locate_block, whole_text_block};
use crate::generate::{StepIntent, generate_updates_with_meta};
use crate::id_list::{ElementIdGenerator, IdList};
use crate::xml_parse::{
    build_attrs_map, build_block_shell, parse_block_nodes, parse_inline_nodes, parse_xml_fragment,
};

/// Outcome of preparing articulated updates from a structured edit.
pub enum EditResult {
    Ok {
        updates: Vec<Value>,
        new_ids: Vec<String>,
    },
    Refused {
        reason: String,
    },
}

/// Apply any structured articulated XML edit (`replace`, `mark`, `set`, `insert`, `delete`,
/// `split`, `join`, `rewrite`) to `(doc, id_list)` and generate articulated `Update[]` + `newIds`.
pub fn updates_from_edit(
    doc: Node<'_>,
    id_list: IdList,
    edit: &Value,
    bunch_prefix: &str,
) -> EditResult {
    match run_edit(doc, id_list, edit, bunch_prefix) {
        Ok((updates, new_ids)) => EditResult::Ok { updates, new_ids },
        Err(err) => EditResult::Refused {
            reason: err.to_string(),
        },
    }
}

fn parse_attr_entries(val: Option<&Value>) -> Result<Vec<(String, String)>> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut entries = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| Error::Type("attr entry must be an object".into()))?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Type("attr entry missing name".into()))?;
        let value = obj
            .get("value")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Type("attr entry missing value".into()))?;
        entries.push((name.to_owned(), value.to_owned()));
    }
    Ok(entries)
}

fn is_container(nt: &NodeType<'_>) -> bool {
    !nt.is_leaf() && !nt.inline_content()
}

fn apply_checked<'a>(tr: &mut Transform<'a>, step: Step<'a>, what: &str) -> Result<()> {
    match tr.maybe_step(step)? {
        StepResult::Ok(_) => Ok(()),
        StepResult::Failed(reason) => Err(Error::Other(format!("cannot {what}: {reason}").into())),
    }
}

/// Computes the marks common to every inline node inside `fragment`.
fn common_marks<'a>(fragment: &Fragment<'a>) -> Result<Vec<Mark<'a>>> {
    let count = fragment.child_count();
    if count == 0 {
        return Ok(Vec::new());
    }
    let first = fragment.child(0)?;
    let mut common: Vec<Mark<'a>> = first.marks().iter().collect();
    for i in 1..count {
        let child = fragment.child(i)?;
        let marks = child.marks();
        common.retain(|m| marks.iter().any(|other| other == *m));
        if common.is_empty() {
            break;
        }
    }
    Ok(common)
}

/// Replaces `[start, end)` inside `block` with `parsed_nodes`. When `parsed_nodes` is plain
/// unmarked text (`inherit == true`), trims unchanged common prefix/suffix characters so
/// untouched words keep their marks and articulated IDs, and inherits the common marks of the
/// replaced span.
pub(crate) fn replace_inline<'a>(
    tr: &mut Transform<'a>,
    block: &Node<'a>,
    block_pos: usize,
    start: usize,
    end: usize,
    parsed_nodes: Vec<Node<'a>>,
    allow_inherit: bool,
) -> Result<()> {
    let schema = block.schema();
    let content_start = block_pos + 1;
    let inherit = allow_inherit
        && parsed_nodes
            .iter()
            .all(|n| n.is_text() && n.marks().is_empty());

    if inherit {
        let mut new_text = String::new();
        for n in &parsed_nodes {
            if let Some(s) = n.text().and_then(|t| t.as_str()) {
                new_text.push_str(s);
            }
        }

        let old_frag = block.content().cut(start, end);
        let (old_plain, old_offsets) =
            crate::find::inline_plain_text(&block.copy(old_frag.clone()))?;
        let old_chars: Vec<char> = old_plain.chars().collect();
        let new_chars: Vec<char> = new_text.chars().collect();

        // Trim unchanged prefix & suffix (only across non-object characters so inline leaf nodes stay exact).
        let mut prefix = 0usize;
        while prefix < old_chars.len()
            && prefix < new_chars.len()
            && old_chars[prefix] == new_chars[prefix]
            && old_chars[prefix] != crate::find::OBJECT_CHARACTER
        {
            prefix += 1;
        }
        let mut suffix = 0usize;
        while suffix < old_chars.len() - prefix
            && suffix < new_chars.len() - prefix
            && old_chars[old_chars.len() - 1 - suffix] == new_chars[new_chars.len() - 1 - suffix]
            && old_chars[old_chars.len() - 1 - suffix] != crate::find::OBJECT_CHARACTER
        {
            suffix += 1;
        }

        let sub_start = start + old_offsets[prefix];
        let sub_end = start + old_offsets[old_chars.len() - suffix];
        let middle: String = new_chars[prefix..new_chars.len() - suffix].iter().collect();

        if sub_start == sub_end && middle.is_empty() {
            return Ok(());
        }

        let slice = if middle.is_empty() {
            Slice::empty()
        } else {
            let replaced_frag = block.content().cut(sub_start, sub_end);
            let marks = if replaced_frag.child_count() > 0 {
                common_marks(&replaced_frag)?
            } else {
                let resolved = block.resolve(sub_start)?;
                resolved.marks().iter().collect()
            };
            let text_node = schema.text(middle.as_str(), &marks)?;
            Slice::new(Fragment::from_node(text_node), 0, 0)
        };
        tr.replace(content_start + sub_start, content_start + sub_end, &slice)?;
        return Ok(());
    }

    let slice = if parsed_nodes.is_empty() {
        Slice::empty()
    } else {
        Slice::new(Fragment::from_array(parsed_nodes), 0, 0)
    };
    tr.replace(content_start + start, content_start + end, &slice)?;
    Ok(())
}

fn run_edit(
    doc: Node<'_>,
    id_list: IdList,
    edit: &Value,
    bunch_prefix: &str,
) -> Result<(Vec<Value>, Vec<String>)> {
    if id_list.len() != doc.content().size() {
        return Err(Error::Range(
            format!(
                "the document has {} character ids for {} positions",
                id_list.len(),
                doc.content().size()
            )
            .into(),
        ));
    }

    let obj = edit
        .as_object()
        .ok_or_else(|| Error::Type("edit must be an object".into()))?;
    let op = obj
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("edit missing op".into()))?;

    let before_ids: HashSet<String> = collect_block_ids(&doc, &id_list)?.into_iter().collect();
    let schema = doc.schema().clone();
    let mut tr = Transform::new(doc.clone());
    let mut intents: Vec<Option<StepIntent>> = Vec::new();
    let mut matches: Vec<(usize, usize)> = Vec::new();

    match op {
        "replace" => op_replace(&doc, &id_list, &schema, obj, &mut tr, &mut matches)?,
        "mark" => op_mark(&doc, &id_list, &schema, obj, &mut tr, &mut matches)?,
        "set" => op_set(&doc, &id_list, &schema, obj, &mut tr, &mut intents)?,
        "insert" => op_insert(&doc, &id_list, &schema, obj, &mut tr, &mut intents)?,
        "delete" => op_delete(&doc, &id_list, obj, &mut tr)?,
        "split" => op_split(&doc, &id_list, &schema, obj, &mut tr)?,
        "join" => op_join(&doc, &id_list, &schema, obj, &mut tr)?,
        "rewrite" => {
            let content_xml = obj
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::Type("rewrite edit missing \"content\"".into()))?;
            crate::rewrite::run_rewrite(&doc, &id_list, &schema, content_xml, &mut tr)?;
        }
        other => {
            return Err(Error::Other(format!("unsupported edit op: {other}").into()));
        }
    }

    if !tr.doc_changed() {
        return Ok((Vec::new(), Vec::new()));
    }

    let mut id_gen = ElementIdGenerator::new(bunch_prefix);
    let (new_id_list, updates) =
        generate_updates_with_meta(&tr, id_list, &mut id_gen, &intents, &matches)?;
    let new_ids: Vec<String> = collect_block_ids(tr.doc(), &new_id_list)?
        .into_iter()
        .filter(|id| !before_ids.contains(id))
        .collect();

    Ok((updates, new_ids))
}

fn op_replace<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    schema: &tarnish::Schema,
    obj: &json::Map,
    tr: &mut Transform<'a>,
    matches: &mut Vec<(usize, usize)>,
) -> Result<()> {
    let block_id_str = obj
        .get("in")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("replace edit missing \"in\"".into()))?;
    let content = obj
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("replace edit missing \"content\"".into()))?;
    let find = obj.get("find").and_then(Value::as_str);
    let nth = obj.get("nth").and_then(Value::as_f64).map(|n| n as usize);

    let hit = if let Some(needle) = find {
        let h = find_match(doc, id_list, block_id_str, needle, nth)?;
        matches.push((h.pos + 1 + h.start, h.pos + 1 + h.end));
        h
    } else {
        let h = whole_text_block(doc, id_list, block_id_str)?;
        matches.push((h.pos, h.pos + h.block.node_size()));
        h
    };

    let parsed_nodes = parse_inline_nodes(schema, content, find.is_none())?;
    replace_inline(
        tr,
        &hit.block,
        hit.pos,
        hit.start,
        hit.end,
        parsed_nodes,
        true,
    )
}

fn op_mark<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    schema: &tarnish::Schema,
    obj: &json::Map,
    tr: &mut Transform<'a>,
    matches: &mut Vec<(usize, usize)>,
) -> Result<()> {
    let block_id_str = obj
        .get("in")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("mark edit missing \"in\"".into()))?;
    let needle = obj
        .get("find")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("mark edit missing \"find\"".into()))?;
    let action = obj
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("mark edit missing \"action\"".into()))?;
    let mark_name = obj
        .get("mark")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("mark edit missing \"mark\"".into()))?;
    let nth = obj.get("nth").and_then(Value::as_f64).map(|n| n as usize);

    let hit = find_match(doc, id_list, block_id_str, needle, nth)?;
    let from = hit.pos + 1 + hit.start;
    let to = hit.pos + 1 + hit.end;
    matches.push((from, to));

    let mt = schema
        .mark_type(mark_name)
        .ok_or_else(|| Error::Other(format!("unknown mark <{mark_name}>").into()))?;
    let entries = parse_attr_entries(obj.get("attrs"))?;
    let attr_map = build_attrs_map(&mt.spec().attrs, &entries, false)?;
    let mark = schema.mark(&mt, Some(&attr_map))?;

    let mark_op = match action {
        "add" => MarkOp::Add,
        "remove" => MarkOp::Remove,
        other => {
            return Err(Error::Other(
                format!("invalid mark action \"{other}\"").into(),
            ));
        }
    };
    apply_checked(
        tr,
        Step::Mark {
            op: mark_op,
            from,
            to,
            mark,
        },
        "change mark",
    )
}

fn op_set<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    schema: &tarnish::Schema,
    obj: &json::Map,
    tr: &mut Transform<'a>,
    intents: &mut Vec<Option<StepIntent>>,
) -> Result<()> {
    let ids_arr = obj
        .get("ids")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Type("set edit missing ids".into()))?;
    if ids_arr.is_empty() {
        return Err(Error::Other("set names no blocks".into()));
    }
    let new_type_name = obj.get("type").and_then(Value::as_str);
    let entries = parse_attr_entries(obj.get("attrs"))?;
    if new_type_name.is_none() && entries.is_empty() {
        return Err(Error::Other("set takes a type, attributes, or both".into()));
    }

    let mut seen = HashSet::new();
    let mut located = Vec::with_capacity(ids_arr.len());
    for v in ids_arr {
        let s = v
            .as_str()
            .ok_or_else(|| Error::Type("set id must be a string".into()))?;
        if !seen.insert(s.to_owned()) {
            return Err(Error::Other(
                format!("{s} set twice in the same set").into(),
            ));
        }
        located.push(locate_block(doc, id_list, s)?);
    }

    for (node, pos) in located {
        let target_type = match new_type_name {
            Some(name) => schema
                .node_type(name)
                .ok_or_else(|| Error::Other(format!("unknown block type <{name}>").into()))?,
            None => node.node_type(),
        };
        let retype = target_type.name() != node.node_type().name();
        let parsed_attrs = build_attrs_map(&target_type.spec().attrs, &entries, true)?;

        let mapped = tr.mapping().map(pos, 1);
        if retype {
            let mut merged = json::Map::new();
            let old_map = node.attrs().to_map();
            for (k, _) in &target_type.spec().attrs {
                if let Some(v) = old_map.get(k.as_str()) {
                    merged.insert(k.as_str().into(), v.clone());
                }
            }
            for (k, v) in parsed_attrs {
                merged.insert(k, v);
            }
            let full_attrs = target_type.compute_attrs(Some(&merged))?;
            let cur_node = tr
                .doc()
                .node_at(mapped)?
                .ok_or_else(|| Error::Other("block missing during set".into()))?;
            let wrapper = target_type.create(Some(&full_attrs), Fragment::empty(), &[])?;
            let slice = Slice::new(Fragment::from_node(wrapper), 0, 0);
            let node_size = cur_node.node_size();
            let prev_len = tr.steps().len();
            apply_checked(
                tr,
                Step::ReplaceAround {
                    from: mapped,
                    to: mapped + node_size,
                    gap_from: mapped + 1,
                    gap_to: mapped + node_size - 1,
                    slice,
                    insert: 1,
                    structure: true,
                },
                "retype block",
            )?;
            while intents.len() < prev_len {
                intents.push(None);
            }
            intents.push(Some(StepIntent::Retype));
        } else {
            for (k, v) in parsed_attrs {
                let current = node.attrs().get(k.as_str()).map(|val| val.to_value());
                if current.as_ref() != Some(&v) {
                    apply_checked(
                        tr,
                        Step::Attr {
                            pos: mapped,
                            attr: k.into(),
                            value: Some(v),
                        },
                        "set attribute",
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn op_insert<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    schema: &tarnish::Schema,
    obj: &json::Map,
    tr: &mut Transform<'a>,
    intents: &mut Vec<Option<StepIntent>>,
) -> Result<()> {
    let at = obj
        .get("at")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("insert edit missing \"at\"".into()))?;
    let id_str = obj
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("insert edit missing \"id\"".into()))?;
    let content_xml = obj
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("insert edit missing \"content\"".into()))?;

    let blocks = parse_block_nodes(schema, content_xml)?;
    if blocks.is_empty() {
        return Err(Error::Other("insert content is empty".into()));
    }
    let fragment = Fragment::from_array(blocks);
    let (target, pos) = locate_block(doc, id_list, id_str)?;
    let insert_pos = match at {
        "before" => pos,
        "after" => pos + target.node_size(),
        "start" | "end" => {
            if !is_container(&target.node_type()) {
                return Err(Error::Other(
                    format!("{id_str} holds no blocks; use before or after").into(),
                ));
            }
            let inside = doc.resolve(pos + 1)?;
            let count = target.child_count();
            let depth = inside.depth();
            let mut chosen = if at == "end" {
                inside.pos_at_index(count, depth)
            } else {
                inside.pos_at_index(0, depth)
            };
            for step in 0..=count {
                let idx = if at == "end" { count - step } else { step };
                if target.can_replace(idx, idx, &fragment, 0, fragment.child_count())? {
                    chosen = inside.pos_at_index(idx, depth);
                    break;
                }
            }
            chosen
        }
        other => {
            return Err(Error::Other(
                format!("invalid insert at \"{other}\"").into(),
            ));
        }
    };

    let slice = Slice::new(fragment, 0, 0);
    apply_checked(
        tr,
        Step::Replace {
            from: insert_pos,
            to: insert_pos,
            slice,
            structure: false,
        },
        "insert blocks",
    )?;
    if at == "before" {
        intents.push(Some(StepIntent::Before));
    }
    Ok(())
}

fn op_delete<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    obj: &json::Map,
    tr: &mut Transform<'a>,
) -> Result<()> {
    let ids_arr = obj
        .get("ids")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Type("delete edit missing ids".into()))?;
    if ids_arr.is_empty() {
        return Err(Error::Other("delete names no blocks".into()));
    }
    let mut seen = HashSet::new();
    let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(ids_arr.len());
    for v in ids_arr {
        let s = v
            .as_str()
            .ok_or_else(|| Error::Type("delete id must be a string".into()))?;
        if !seen.insert(s.to_owned()) {
            return Err(Error::Other(
                format!("{s} listed twice in the same delete").into(),
            ));
        }
        let (node, pos) = locate_block(doc, id_list, s)?;
        ranges.push((pos, pos + node.node_size()));
    }
    ranges.sort_by_key(|&(from, _)| from);
    // Drop nested ranges already covered by an outer deleted ancestor
    let mut outer: Vec<(usize, usize)> = Vec::new();
    for (from, to) in ranges {
        if let Some(&(_, last_to)) = outer.last()
            && to <= last_to
        {
            continue;
        }
        outer.push((from, to));
    }
    // Coalesce adjacent ranges sharing the same parent
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (from, to) in outer {
        if let Some(last) = runs.last_mut()
            && last.1 == from
            && doc.resolve(last.0)?.same_parent(&doc.resolve(from)?)
        {
            last.1 = to;
        } else {
            runs.push((from, to));
        }
    }
    for (from, to) in runs.into_iter().rev() {
        apply_checked(
            tr,
            Step::Replace {
                from,
                to,
                slice: Slice::empty(),
                structure: false,
            },
            "delete block",
        )?;
    }
    Ok(())
}

fn op_split<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    schema: &tarnish::Schema,
    obj: &json::Map,
    tr: &mut Transform<'a>,
) -> Result<()> {
    let before_str = obj
        .get("before")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("split edit missing \"before\"".into()))?;
    let into_xml = obj
        .get("into")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("split edit missing \"into\"".into()))?;

    let (_before_node, pos) = locate_block(doc, id_list, before_str)?;
    let resolved = doc.resolve(pos)?;
    if resolved.depth() == 0 {
        return Err(Error::Other(
            format!("{before_str} is at the top of the document, so there is no block around it to split")
                .into(),
        ));
    }
    let parent = resolved.parent();
    let ast = parse_xml_fragment(into_xml)?;
    let elems: Vec<_> = ast
        .into_iter()
        .filter(|n| !matches!(n, crate::xml_parse::XmlNode::Text(t) if t.trim().is_empty()))
        .collect();
    if elems.len() != 1 {
        return Err(Error::Other(
            "split \"into\" must be a single container element".into(),
        ));
    }
    let into_node = build_block_shell(schema, &elems[0])?;
    if !is_container(&into_node.node_type()) {
        return Err(Error::Other(
            format!(
                "<{}> holds no blocks, so it can't take the blocks from {before_str} on",
                into_node.node_type().name()
            )
            .into(),
        ));
    }
    let end = resolved.end(resolved.depth());
    let into_content_size = into_node.content().size();
    let parent_empty = parent.copy(Fragment::empty());
    let slice = Slice::new(Fragment::from_array(vec![parent_empty, into_node]), 1, 0);
    apply_checked(
        tr,
        Step::ReplaceAround {
            from: pos,
            to: end + 1,
            gap_from: pos,
            gap_to: end,
            slice,
            insert: 2 + into_content_size,
            structure: true,
        },
        "split block",
    )
}

fn op_join<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    schema: &tarnish::Schema,
    obj: &json::Map,
    tr: &mut Transform<'a>,
) -> Result<()> {
    let first_str = obj
        .get("first")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("join edit missing \"first\"".into()))?;
    let second_str = obj
        .get("second")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("join edit missing \"second\"".into()))?;
    let separator = obj.get("separator").and_then(Value::as_str);

    let (first_node, first_pos) = locate_block(doc, id_list, first_str)?;
    let (second_node, second_pos) = locate_block(doc, id_list, second_str)?;
    if first_pos + first_node.node_size() != second_pos
        || !doc
            .resolve(first_pos)?
            .same_parent(&doc.resolve(second_pos)?)
    {
        return Err(Error::Other(
            format!("{first_str} and {second_str} aren't next to each other").into(),
        ));
    }
    if first_node.node_type().is_leaf() || second_node.node_type().is_leaf() {
        return Err(Error::Other(
            "cannot join leaf blocks with no content".into(),
        ));
    }
    if first_node.node_type().inline_content() != second_node.node_type().inline_content() {
        return Err(Error::Other(
            format!(
                "cannot join <{}> and <{}>",
                first_node.node_type().name(),
                second_node.node_type().name()
            )
            .into(),
        ));
    }
    let between = match separator {
        Some(sep) if !sep.is_empty() => {
            if !first_node.node_type().inline_content() {
                return Err(Error::Other(
                    "separator only applies when joining text blocks".into(),
                ));
            }
            Fragment::from_node(schema.text(sep, &[])?)
        }
        _ => Fragment::empty(),
    };
    apply_checked(
        tr,
        Step::Replace {
            from: second_pos - 1,
            to: second_pos + 1,
            slice: Slice::new(between, 0, 0),
            structure: true,
        },
        "join those blocks",
    )
}

#[cfg(test)]
mod tests {
    use tarnish::{Schema, SchemaSpec};

    use super::*;
    use crate::replay::{ApplyResult, apply_updates_atomic};
    use crate::xml::{XmlOptions, to_xml};

    fn test_schema() -> Schema {
        let spec = SchemaSpec::from_json(&json::json!({
            "nodes": {
                "doc": { "content": "section+" },
                "section": { "content": "block+", "attrs": { "title": { "default": "" } } },
                "paragraph": { "group": "block", "content": "inline*" },
                "heading": { "group": "block", "content": "inline*", "attrs": { "level": { "default": 1 } } },
                "text": { "group": "inline" }
            },
            "marks": {
                "strong": {},
                "em": {}
            }
        }))
        .expect("spec");
        Schema::new(spec).expect("schema")
    }

    fn sample_doc(schema: &tarnish::Schema) -> (Node<'static>, IdList) {
        let doc_json = json::json!({
            "type": "doc",
            "content": [{
                "type": "section",
                "attrs": { "title": "A" },
                "content": [
                    { "type": "paragraph", "content": [{ "type": "text", "text": "Hello world" }] },
                    { "type": "paragraph", "content": [{ "type": "text", "text": "Second line" }] }
                ]
            }]
        });
        let doc = Node::from_json(schema, &doc_json).expect("doc");
        let n = doc.content().size() as i64;
        let state = json::json!({
            "bunchIds": ["base.0"],
            "signedCounts": [n],
            "startCounterDeltas": [],
            "startCounterValues": []
        });
        let ids = IdList::from_compact_value(&state).expect("ids");
        (doc, ids)
    }

    fn apply_edit_roundtrip(
        doc: Node<'static>,
        ids: IdList,
        edit: Value,
        prefix: &str,
    ) -> (Node<'static>, IdList, String) {
        let updates = match updates_from_edit(doc.clone(), ids.clone(), &edit, prefix) {
            EditResult::Ok { updates, .. } => updates,
            EditResult::Refused { reason } => panic!("edit refused for {edit}: {reason}"),
        };
        let (after, after_ids) = match apply_updates_atomic(&updates, doc, ids, true) {
            ApplyResult::Ok { doc, id_list } => (doc, id_list),
            ApplyResult::Conflict { reason } => panic!("apply conflicted for {edit}: {reason}"),
        };
        let xml = to_xml(&after, &after_ids, &XmlOptions::default()).expect("xml");
        (after, after_ids, xml)
    }

    #[test]
    fn supports_all_seven_xml_edit_ops() {
        let schema = test_schema();
        let (doc, ids) = sample_doc(&schema);

        let (doc, ids, xml) = apply_edit_roundtrip(
            doc,
            ids,
            json::json!({ "op": "replace", "in": "base.0:1", "find": "world", "content": "<strong>Rust</strong>" }),
            "e1",
        );
        assert!(xml.contains("Hello <strong>Rust</strong>"));

        let (doc, ids, xml) = apply_edit_roundtrip(
            doc,
            ids,
            json::json!({ "op": "mark", "in": "base.0:1", "find": "Hello", "action": "add", "mark": "em" }),
            "e2",
        );
        assert!(xml.contains("<em>Hello</em>"));

        let (doc, ids, xml) = apply_edit_roundtrip(
            doc,
            ids,
            json::json!({
                "op": "set",
                "ids": ["base.0:1"],
                "type": "heading",
                "attrs": [{ "name": "level", "value": "2" }]
            }),
            "e3",
        );
        assert!(xml.contains("<heading "));
        assert!(xml.contains("level=\"2\""));

        let (doc, ids, xml) = apply_edit_roundtrip(
            doc,
            ids,
            json::json!({ "op": "insert", "at": "after", "id": "base.0:14", "content": "<paragraph>Third line</paragraph>" }),
            "e4",
        );
        assert!(xml.contains("Third line"));

        let third_id = xml
            .lines()
            .find(|l| l.contains("Third line"))
            .and_then(|l| l.split("id=\"").nth(1))
            .and_then(|s| s.split('"').next())
            .expect("third id")
            .to_owned();
        let (doc, ids, xml) = apply_edit_roundtrip(
            doc,
            ids,
            json::json!({ "op": "join", "first": "base.0:14", "second": third_id, "separator": " / " }),
            "e5",
        );
        assert!(xml.contains("Second line / Third line"));

        let (doc, ids, xml) = apply_edit_roundtrip(
            doc,
            ids,
            json::json!({ "op": "split", "before": "base.0:14", "into": "<section title=\"B\"></section>" }),
            "e6",
        );
        assert!(xml.contains("title=\"B\""));

        let (doc, ids, xml) = apply_edit_roundtrip(
            doc,
            ids,
            json::json!({ "op": "delete", "ids": ["base.0:0"] }),
            "e7",
        );
        assert!(!xml.contains("title=\"A\""));

        let section_b_id = xml
            .lines()
            .find(|l| l.contains("title=\"B\""))
            .and_then(|l| l.split("id=\"").nth(1))
            .and_then(|s| s.split('"').next())
            .expect("section B id")
            .to_owned();

        let (_doc, _ids, xml) = apply_edit_roundtrip(
            doc,
            ids,
            json::json!({
                "op": "rewrite",
                "content": format!("<section id=\"{section_b_id}\" title=\"Final\"><paragraph>Done</paragraph></section>")
            }),
            "e8",
        );
        assert!(xml.contains("title=\"Final\""));
        assert!(xml.contains("Done"));
    }
}
