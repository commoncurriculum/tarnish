//! Content-agnostic `updates_from_edit` (all 7 articulated XML ops: `replace`, `mark`, `set`,
//! `insert`, `delete`, `split`, `join`, `rewrite`) and `generate_updates` on `tarnish`.

use std::collections::HashSet;

use tarnish::transform::{Mappable, MarkOp, Step, StepResult, Transform};
use tarnish::{Error, Fragment, Mark, Node, NodeType, Result, Slice, Value, json};

use crate::id_list::{Bias, Bind, ElementId, ElementIdGenerator, IdList};
use crate::replay::capture_target_ids;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StepIntent {
    Before,
    Retype,
}

/// Convert a `Transform` into articulated `Update[]` with `captureTargets: true` + updated `IdList`.
pub fn generate_updates(
    tr: &Transform<'_>,
    id_list: IdList,
    id_gen: &mut ElementIdGenerator,
) -> Result<(IdList, Vec<Value>)> {
    generate_updates_with_meta(tr, id_list, id_gen, &[], &[])
}

fn generate_updates_with_meta(
    tr: &Transform<'_>,
    mut id_list: IdList,
    id_gen: &mut ElementIdGenerator,
    intents: &[Option<StepIntent>],
    matches: &[(usize, usize)],
) -> Result<(IdList, Vec<Value>)> {
    let start_doc = tr.docs().first().unwrap_or_else(|| tr.doc());
    if id_list.len() != start_doc.content().size() {
        return Err(Error::Range(
            "IdList does not match the starting doc's length".into(),
        ));
    }

    let original_ids = id_list.clone();
    let mut updates = Vec::with_capacity(tr.steps().len());
    for (i, step) in tr.steps().iter().enumerate() {
        let doc = &tr.docs()[i];
        let intent = intents.get(i).copied().flatten();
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
                let forwards = intent != Some(StepIntent::Before);
                let (new_ids, range) = generate_replace_range(
                    *from,
                    *to,
                    slice.size(),
                    forwards,
                    id_list,
                    doc,
                    id_gen,
                )?;
                let mut obj = json::Map::new();
                obj.insert("type".into(), Value::String("replace".into()));
                if let Some(int) = intent {
                    obj.insert(
                        "intent".into(),
                        Value::String(
                            match int {
                                StepIntent::Before => "before",
                                StepIntent::Retype => "retype",
                            }
                            .into(),
                        ),
                    );
                }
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
                if intent == Some(StepIntent::Retype) {
                    obj.insert("intent".into(), Value::String("retype".into()));
                }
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

    if !matches.is_empty()
        && let Some(Value::Object(first)) = updates.first_mut()
    {
        let mut match_arr = Vec::with_capacity(matches.len());
        for &(from, to) in matches {
            let ids = capture_target_ids(&original_ids, from, to);
            let slice = start_doc.slice(from, to, false)?.to_json().to_value();
            match_arr.push(json::json!({ "ids": ids, "slice": slice }));
        }
        first.insert("matches".into(), Value::Array(match_arr));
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

fn find_text_match(
    block: &Node<'_>,
    block_id_str: &str,
    needle: &str,
    nth: Option<usize>,
) -> Result<(usize, usize)> {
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
    let start_off: usize = text_str[..chosen_byte].encode_utf16().count();
    let needle_len16: usize = needle.encode_utf16().count();
    Ok((start_off, start_off + needle_len16))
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
            if !block.node_type().inline_content() {
                return Err(Error::Other(
                    format!("{block_id_str} is not a text block").into(),
                ));
            }
            let content_start = block_pos + 1;
            let (from, to) = if let Some(needle) = find {
                let (s, e) = find_text_match(&block, block_id_str, needle, nth)?;
                let f = content_start + s;
                let t = content_start + e;
                matches.push((f, t));
                (f, t)
            } else {
                matches.push((block_pos, block_pos + block.node_size()));
                (content_start, content_start + block.content().size())
            };

            let parsed_nodes = parse_inline_nodes(&schema, content, find.is_none())?;
            let inherit = parsed_nodes
                .iter()
                .all(|n| n.is_text() && n.marks().is_empty());
            let final_nodes = if inherit && !parsed_nodes.is_empty() {
                let resolved = doc.resolve(from)?;
                let active: Vec<Mark<'_>> = resolved.marks().iter().collect();
                let mut marked = Vec::with_capacity(parsed_nodes.len());
                for n in parsed_nodes {
                    let t = n.text().and_then(|tx| tx.as_str()).unwrap_or("");
                    marked.push(schema.text(t, &active)?);
                }
                marked
            } else {
                parsed_nodes
            };

            let slice = if final_nodes.is_empty() {
                Slice::empty()
            } else {
                Slice::new(Fragment::from_array(final_nodes), 0, 0)
            };
            tr.replace(from, to, &slice)?;
        }
        "mark" => {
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

            let (block, block_pos) = locate_block(&doc, &id_list, block_id_str)?;
            let (s, e) = find_text_match(&block, block_id_str, needle, nth)?;
            let from = block_pos + 1 + s;
            let to = block_pos + 1 + e;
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
                &mut tr,
                Step::Mark {
                    op: mark_op,
                    from,
                    to,
                    mark,
                },
                "change mark",
            )?;
        }
        "set" => {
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
                located.push((s.to_owned(), locate_block(&doc, &id_list, s)?));
            }

            for (_id_str, (node, pos)) in located {
                let target_type = match new_type_name {
                    Some(name) => schema.node_type(name).ok_or_else(|| {
                        Error::Other(format!("unknown block type <{name}>").into())
                    })?,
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
                        &mut tr,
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
                    while intents.len() < tr.steps().len() {
                        intents.push(if intents.len() == prev_len {
                            Some(StepIntent::Retype)
                        } else {
                            None
                        });
                    }
                } else {
                    let old_map = node.attrs().to_map();
                    for (k, v) in parsed_attrs {
                        if old_map.get(k.as_str()) != Some(&v) {
                            tr.set_node_attribute(mapped, k.as_str(), Some(v))?;
                            intents.push(None);
                        }
                    }
                }
            }
        }
        "insert" => {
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

            let blocks = parse_block_nodes(&schema, content_xml)?;
            if blocks.is_empty() {
                return Err(Error::Other("insert holds no blocks".into()));
            }
            let fragment = Fragment::from_array(blocks);
            let (target, pos) = locate_block(&doc, &id_list, id_str)?;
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
                &mut tr,
                Step::Replace {
                    from: insert_pos,
                    to: insert_pos,
                    slice,
                    structure: false,
                },
                "insert those blocks there",
            )?;
            if at == "before" {
                intents.push(Some(StepIntent::Before));
            }
        }
        "delete" => {
            let ids_arr = obj
                .get("ids")
                .and_then(Value::as_array)
                .ok_or_else(|| Error::Type("delete edit missing ids".into()))?;
            if ids_arr.is_empty() {
                return Err(Error::Other("delete names no blocks".into()));
            }
            let mut located: Vec<(usize, usize)> = Vec::with_capacity(ids_arr.len());
            for v in ids_arr {
                let s = v
                    .as_str()
                    .ok_or_else(|| Error::Type("delete id must be a string".into()))?;
                let (node, pos) = locate_block(&doc, &id_list, s)?;
                located.push((pos, pos + node.node_size()));
            }
            located.sort_by_key(|&(from, _)| from);
            // Coalesce adjacent/nested runs so a single ReplaceStep removes each contiguous run
            let mut runs: Vec<(usize, usize)> = Vec::new();
            for (from, to) in located {
                if let Some(last) = runs.last_mut() {
                    if from < last.1 {
                        continue;
                    }
                    if from == last.1 {
                        last.1 = to;
                        continue;
                    }
                }
                runs.push((from, to));
            }
            // Delete from back to front so earlier positions stay valid
            for (from, to) in runs.into_iter().rev() {
                apply_checked(
                    &mut tr,
                    Step::Replace {
                        from,
                        to,
                        slice: Slice::empty(),
                        structure: false,
                    },
                    "delete those blocks",
                )?;
            }
        }
        "split" => {
            let before_str = obj
                .get("before")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::Type("split edit missing \"before\"".into()))?;
            let into_xml = obj
                .get("into")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::Type("split edit missing \"into\"".into()))?;

            let (_, pos) = locate_block(&doc, &id_list, before_str)?;
            let resolved = doc.resolve(pos)?;
            if resolved.depth() == 0 {
                return Err(Error::Other(
                    format!("{before_str} is not inside a block to split").into(),
                ));
            }
            let parent = resolved.parent();
            let parsed = parse_xml_fragment(into_xml)?;
            let elems: Vec<_> = parsed
                .into_iter()
                .filter(|n| !matches!(n, crate::xml_parse::XmlNode::Text(t) if t.trim().is_empty()))
                .collect();
            if elems.len() != 1 {
                return Err(Error::Other(
                    "split \"into\" must be a single container element".into(),
                ));
            }
            let into_node = build_block_shell(&schema, &elems[0])?;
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
                &mut tr,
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
            )?;
        }
        "join" => {
            let first_str = obj
                .get("first")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::Type("join edit missing \"first\"".into()))?;
            let second_str = obj
                .get("second")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::Type("join edit missing \"second\"".into()))?;
            let separator = obj.get("separator").and_then(Value::as_str);

            let (first, first_pos) = locate_block(&doc, &id_list, first_str)?;
            let (second, second_pos) = locate_block(&doc, &id_list, second_str)?;
            let first_text = first.node_type().inline_content();
            let second_text = second.node_type().inline_content();
            if first.node_type().is_leaf()
                || second.node_type().is_leaf()
                || first_text != second_text
            {
                return Err(Error::Other(
                    "join takes two text blocks or two containers".into(),
                ));
            }
            if !first_text && separator.is_some_and(|s| !s.is_empty()) {
                return Err(Error::Other(
                    "separator only applies when joining text blocks".into(),
                ));
            }
            if second_pos != first_pos + first.node_size() {
                return Err(Error::Other(
                    format!("{second_str} does not come right after {first_str}").into(),
                ));
            }
            let between = match (first_text, separator) {
                (true, Some(sep)) if !sep.is_empty() => Fragment::from_node(schema.text(sep, &[])?),
                _ => Fragment::empty(),
            };
            apply_checked(
                &mut tr,
                Step::Replace {
                    from: second_pos - 1,
                    to: second_pos + 1,
                    slice: Slice::new(between, 0, 0),
                    structure: true,
                },
                "join those blocks",
            )?;
        }
        "rewrite" => {
            let content_xml = obj
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::Type("rewrite edit missing \"content\"".into()))?;
            let blocks = parse_block_nodes(&schema, content_xml)?;
            // If wrapped in topNode (<doc>...</doc>), unwrap its children
            let top_name = schema.top_node_type().name();
            let fragment = if blocks.len() == 1 && blocks[0].node_type().name() == top_name {
                blocks[0].content().clone()
            } else {
                Fragment::from_array(blocks)
            };
            apply_checked(
                &mut tr,
                Step::Replace {
                    from: 0,
                    to: doc.content().size(),
                    slice: Slice::new(fragment, 0, 0),
                    structure: false,
                },
                "rewrite document",
            )?;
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

#[cfg(test)]
mod tests {
    use tarnish::api;

    use super::*;
    use crate::replay::{ApplyResult, apply_updates_atomic};
    use crate::xml::{XmlOptions, to_xml};

    fn test_schema() -> tarnish::Schema {
        let spec = json::json!({
            "nodes": {
                "doc": { "content": "section+" },
                "section": {
                    "group": "block",
                    "content": "block+",
                    "attrs": { "title": { "default": "" } }
                },
                "paragraph": { "group": "block", "content": "inline*" },
                "heading": {
                    "group": "block",
                    "content": "inline*",
                    "attrs": { "level": { "default": 1 } }
                },
                "text": { "group": "inline" }
            },
            "marks": {
                "strong": {},
                "em": {}
            }
        });
        api::schema(&spec).expect("schema")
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

        // 1. replace (with inline XML mark!)
        let (doc, ids, xml) = apply_edit_roundtrip(
            doc,
            ids,
            json::json!({ "op": "replace", "in": "base.0:1", "find": "world", "content": "<strong>Rust</strong>" }),
            "e1",
        );
        assert!(xml.contains("Hello <strong>Rust</strong>"));

        // 2. mark add + remove
        let (doc, ids, xml) = apply_edit_roundtrip(
            doc,
            ids,
            json::json!({ "op": "mark", "in": "base.0:1", "find": "Hello", "action": "add", "mark": "em" }),
            "e2",
        );
        assert!(xml.contains("<em>Hello</em>"));

        // 3. set (retype paragraph -> heading level=2)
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

        // 4. insert after
        let (doc, ids, xml) = apply_edit_roundtrip(
            doc,
            ids,
            json::json!({ "op": "insert", "at": "after", "id": "base.0:14", "content": "<paragraph>Third line</paragraph>" }),
            "e4",
        );
        assert!(xml.contains("Third line"));

        // 5. join two adjacent paragraphs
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

        // 6. split section before second block into a new section
        let (doc, ids, xml) = apply_edit_roundtrip(
            doc,
            ids,
            json::json!({ "op": "split", "before": "base.0:14", "into": "<section title=\"B\"></section>" }),
            "e6",
        );
        assert!(xml.contains("title=\"B\""));

        // 7. delete + rewrite
        let (doc, ids, xml) = apply_edit_roundtrip(
            doc,
            ids,
            json::json!({ "op": "delete", "ids": ["base.0:0"] }),
            "e7",
        );
        assert!(!xml.contains("title=\"A\""));

        let (_doc, _ids, xml) = apply_edit_roundtrip(
            doc,
            ids,
            json::json!({ "op": "rewrite", "content": "<section title=\"Final\"><paragraph>Done</paragraph></section>" }),
            "e8",
        );
        assert!(xml.contains("title=\"Final\""));
        assert!(xml.contains("Done"));
    }
}
