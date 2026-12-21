//! Content-agnostic `updates_from_edit` and `generate_updates` on `tarnish`.

use std::collections::HashSet;

use tarnish::transform::{MarkOp, Step, Transform};
use tarnish::{Error, Fragment, Mark, Node, Result, Slice, Value, json};

use crate::id_list::{Bias, Bind, ElementId, ElementIdGenerator, IdList};
use crate::replay::capture_target_ids;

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

/// Convert a `Transform` into articulated `Update[]` with `captureTargets: true` + updated `IdList`.
pub fn generate_updates(
    tr: &Transform<'_>,
    mut id_list: IdList,
    id_gen: &mut ElementIdGenerator,
) -> Result<(IdList, Vec<Value>)> {
    let start_doc = tr.docs().first().unwrap_or_else(|| tr.doc());
    if id_list.len() != start_doc.content().size() {
        return Err(Error::Range(
            "IdList does not match the starting doc's length".into(),
        ));
    }

    let mut updates = Vec::with_capacity(tr.steps().len());
    for (i, step) in tr.steps().iter().enumerate() {
        let doc = &tr.docs()[i];
        match step {
            Step::Replace {
                from,
                to,
                slice,
                structure,
            } => {
                if *from == *to && slice.size() == 0 {
                    continue;
                }
                let (new_ids, range) =
                    generate_replace_range(*from, *to, slice.size(), true, id_list, doc, id_gen)?;
                let mut obj = json::Map::new();
                obj.insert("type".into(), Value::String("replace".into()));
                obj.insert("range".into(), range);
                if slice.size() > 0 {
                    obj.insert("slice".into(), slice.to_json().to_value());
                }
                if *structure {
                    obj.insert("structure".into(), Value::Bool(true));
                }
                updates.push(Value::Object(obj));
                id_list = new_ids;
            }
            Step::ReplaceAround {
                from,
                to,
                gap_from,
                gap_to,
                slice,
                insert,
                structure,
            } => {
                let (ids1, right_range) = generate_replace_around_range(
                    *gap_to,
                    *to,
                    slice.size().saturating_sub(*insert),
                    false,
                    id_list,
                    doc,
                    id_gen,
                )?;
                let (ids2, left_range) = generate_replace_around_range(
                    *from, *gap_from, *insert, true, ids1, doc, id_gen,
                )?;
                let mut obj = json::Map::new();
                obj.insert("type".into(), Value::String("replaceAround".into()));
                obj.insert("leftRange".into(), left_range);
                obj.insert("rightRange".into(), right_range);
                if slice.size() > 0 {
                    obj.insert("slice".into(), slice.to_json().to_value());
                }
                obj.insert("insert".into(), Value::Number((*insert as i64).into()));
                if *structure {
                    obj.insert("structure".into(), Value::Bool(true));
                }
                updates.push(Value::Object(obj));
                id_list = ids2;
            }
            Step::Mark { op, from, to, mark } => {
                let from_id = id_list.at_id(*from)?.to_json();
                let to_id = if *to == id_list.len() {
                    Value::Null
                } else {
                    id_list.at_id(*to)?.to_json()
                };
                let target_ids = capture_target_ids(&id_list, *from, *to);
                let action = match op {
                    MarkOp::Add => "add",
                    MarkOp::Remove => "remove",
                };
                updates.push(json::json!({
                    "type": "changeMark",
                    "fromId": from_id,
                    "toId": to_id,
                    "targetIds": target_ids,
                    "mark": mark.to_json().to_value(),
                    "action": action
                }));
            }
            Step::NodeMark { op, pos, mark } => {
                let action = match op {
                    MarkOp::Add => "add",
                    MarkOp::Remove => "remove",
                };
                updates.push(json::json!({
                    "type": "changeNodeMark",
                    "elementId": id_list.at_id(*pos)?.to_json(),
                    "mark": mark.to_json().to_value(),
                    "action": action
                }));
            }
            Step::Attr { pos, attr, value } => {
                let expected = doc
                    .node_at(*pos)?
                    .and_then(|n| n.attrs().get(attr).map(|v| v.to_value()))
                    .unwrap_or(Value::Null);
                updates.push(json::json!({
                    "type": "nodeAttr",
                    "elementId": id_list.at_id(*pos)?.to_json(),
                    "expected": expected,
                    "attr": attr,
                    "value": value.clone().unwrap_or(Value::Null)
                }));
            }
            Step::DocAttr { attr, value } => {
                updates.push(json::json!({
                    "type": "docAttr",
                    "attr": attr,
                    "value": value.clone().unwrap_or(Value::Null)
                }));
            }
            Step::Custom(_) => {
                return Err(Error::Other("Unsupported custom ProseMirror step".into()));
            }
        }
    }

    Ok((id_list, updates))
}

fn generate_replace_around_range(
    from: usize,
    to: usize,
    slice_size: usize,
    forwards: bool,
    id_list: IdList,
    doc: &Node<'_>,
    id_gen: &mut ElementIdGenerator,
) -> Result<(IdList, Value)> {
    if from == to && slice_size == 0 {
        let anchor = id_list.cursor_at(from, if forwards { Bind::Left } else { Bind::Right })?;
        return Ok((
            id_list,
            json::json!({
                "type": "empty",
                "anchorId": anchor.map(|a| a.to_json()).unwrap_or(Value::Null)
            }),
        ));
    }
    generate_replace_range(from, to, slice_size, forwards, id_list, doc, id_gen)
}

fn generate_replace_range(
    from: usize,
    to: usize,
    slice_size: usize,
    forwards: bool,
    mut id_list: IdList,
    doc: &Node<'_>,
    id_gen: &mut ElementIdGenerator,
) -> Result<(IdList, Value)> {
    let deletes = from < to;
    let inserts = slice_size > 0;

    if inserts && deletes {
        let target_ids = capture_target_ids(&id_list, from, to);
        let expected = doc.slice(from, to, false)?.to_json().to_value();
        let (anchor, head) = if forwards {
            (id_list.at_id(from)?, id_list.at_id(to - 1)?)
        } else {
            (id_list.at_id(to - 1)?, id_list.at_id(from)?)
        };
        let new_id = id_gen.next_id();
        id_list.delete_range(from, to)?;
        if forwards {
            id_list.insert_after(Some(&head), new_id.clone(), slice_size)?;
        } else {
            id_list.insert_before(Some(&head), new_id.clone(), slice_size)?;
        }
        return Ok((
            id_list,
            json::json!({
                "type": "replace",
                "anchorId": anchor.to_json(),
                "headInclId": head.to_json(),
                "targetIds": target_ids,
                "expected": expected,
                "newId": new_id.to_json()
            }),
        ));
    }

    if inserts {
        let anchor = if forwards {
            if from == 0 {
                None
            } else {
                Some(id_list.at_id(from - 1)?)
            }
        } else if to == id_list.len() {
            None
        } else {
            Some(id_list.at_id(to)?)
        };
        let new_id = id_gen.next_id();
        if forwards {
            id_list.insert_after(anchor.as_ref(), new_id.clone(), slice_size)?;
        } else {
            id_list.insert_before(anchor.as_ref(), new_id.clone(), slice_size)?;
        }
        return Ok((
            id_list,
            json::json!({
                "type": "insert",
                "anchorId": anchor.map(|a| a.to_json()).unwrap_or(Value::Null),
                "newId": new_id.to_json()
            }),
        ));
    }

    // Delete only
    let target_ids = capture_target_ids(&id_list, from, to);
    let expected = doc.slice(from, to, false)?.to_json().to_value();
    let (anchor, head) = if forwards {
        (id_list.at_id(from)?, id_list.at_id(to - 1)?)
    } else {
        (id_list.at_id(to - 1)?, id_list.at_id(from)?)
    };
    id_list.delete_range(from, to)?;
    Ok((
        id_list,
        json::json!({
            "type": "delete",
            "anchorId": anchor.to_json(),
            "headInclId": head.to_json(),
            "targetIds": target_ids,
            "expected": expected
        }),
    ))
}

fn collect_block_ids(doc: &Node<'_>, id_list: &IdList) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    walk_block_ids(doc, 0, id_list, &mut ids)?;
    Ok(ids)
}

fn walk_block_ids(
    node: &Node<'_>,
    base_pos: usize,
    id_list: &IdList,
    out: &mut Vec<String>,
) -> Result<()> {
    let mut offset = 0usize;
    for i in 0..node.child_count() {
        let child = node.child(i)?;
        if !child.node_type().is_inline() {
            let pos = base_pos + offset;
            out.push(id_list.at_id(pos)?.format());
            if !child.node_type().inline_content() && !child.node_type().is_leaf() {
                walk_block_ids(&child, pos + 1, id_list, out)?;
            }
        }
        offset += child.node_size();
    }
    Ok(())
}

/// Apply a structured edit (`replace`, `delete`, `mark`) to `(doc, id_list)` and generate
/// articulated `Update[]` + `newIds`.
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

    match op {
        "replace" => {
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

            let (block, block_pos) = locate_block(&doc, &id_list, block_id_str)?;
            let content_start = block_pos + 1;

            if let Some(needle) = find {
                let text = block.text_content()?;
                let text_str = text.as_str().unwrap_or("");
                let matches: Vec<usize> = text_str.match_indices(needle).map(|(i, _)| i).collect();
                if matches.is_empty() {
                    return Err(Error::Other(
                        format!("\"{needle}\" not found in {block_id_str}").into(),
                    ));
                }
                let chosen_byte = match nth {
                    Some(n) if n >= 1 && n <= matches.len() => matches[n - 1],
                    Some(n) => {
                        return Err(Error::Other(
                            format!("occurrence {n} not found in {block_id_str}").into(),
                        ));
                    }
                    None if matches.len() == 1 => matches[0],
                    None => {
                        return Err(Error::Other(
                            format!(
                                "\"{needle}\" appears {} times in {block_id_str}; pass nth",
                                matches.len()
                            )
                            .into(),
                        ));
                    }
                };
                // Convert UTF-8 byte offsets to ProseMirror UTF-16 positions inside block
                let start_off: usize = text_str[..chosen_byte].encode_utf16().count();
                let needle_len16: usize = needle.encode_utf16().count();
                let from = content_start + start_off;
                let to = from + needle_len16;
                let resolved = doc.resolve(from)?;
                let marks: Vec<Mark<'_>> = resolved.marks().iter().collect();
                let slice = if content.is_empty() {
                    Slice::empty()
                } else {
                    let text_node = schema.text(content, &marks)?;
                    Slice::new(Fragment::from_node(text_node), 0, 0)
                };
                tr.replace(from, to, &slice)?;
            } else {
                // Replace entire block inline content
                let from = content_start;
                let to = content_start + block.content().size();
                let slice = if content.is_empty() {
                    Slice::empty()
                } else {
                    let text_node = schema.text(content, &[])?;
                    Slice::new(Fragment::from_node(text_node), 0, 0)
                };
                tr.replace(from, to, &slice)?;
            }
        }
        "delete" => {
            let ids_arr = obj
                .get("ids")
                .and_then(Value::as_array)
                .ok_or_else(|| Error::Type("delete edit missing ids".into()))?;
            let mut positions: Vec<(usize, usize)> = Vec::with_capacity(ids_arr.len());
            for v in ids_arr {
                let s = v
                    .as_str()
                    .ok_or_else(|| Error::Type("delete id must be a string".into()))?;
                let (node, pos) = locate_block(&doc, &id_list, s)?;
                positions.push((pos, pos + node.node_size()));
            }
            // Delete from back to front so earlier positions remain valid
            positions.sort_by(|a, b| b.0.cmp(&a.0));
            for (from, to) in positions {
                tr.delete(from, to)?;
            }
        }
        other => {
            return Err(Error::Other(
                format!("unsupported edit op in tarnish-articulated: {other}").into(),
            ));
        }
    }

    if !tr.doc_changed() {
        return Ok((Vec::new(), Vec::new()));
    }

    let mut id_gen = ElementIdGenerator::new(bunch_prefix);
    let (new_id_list, updates) = generate_updates(&tr, id_list, &mut id_gen)?;
    let new_ids: Vec<String> = collect_block_ids(tr.doc(), &new_id_list)?
        .into_iter()
        .filter(|id| !before_ids.contains(id))
        .collect();

    Ok((updates, new_ids))
}

fn locate_block<'a>(doc: &Node<'a>, id_list: &IdList, raw_id: &str) -> Result<(Node<'a>, usize)> {
    let el_id = ElementId::parse(raw_id)?;
    let pos = id_list.index_of(&el_id, Bias::None).ok_or_else(|| {
        Error::Other(
            format!(
                "{raw_id} is not in the document; it may have been deleted, so read the document again"
            )
            .into(),
        )
    })? as usize;
    let node = doc.node_at(pos)?.ok_or_else(|| {
        Error::Other(
            format!("{raw_id} is not a block id; copy ids from the id attributes in the document")
                .into(),
        )
    })?;
    if node.node_type().is_inline() {
        return Err(Error::Other(
            format!("{raw_id} is not a block id; copy ids from the id attributes in the document")
                .into(),
        ));
    }
    Ok((node, pos))
}
