//! Converts a `tarnish::Transform` into articulated JSON `Update[]` with captured target IDs
//! and an updated `IdList`.

use tarnish::transform::{MarkOp, Step, Transform};
use tarnish::{Error, Node, Result, Value, json};

use crate::id_list::{Bind, ElementIdGenerator, IdList};
use crate::replay::capture_target_ids;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StepIntent {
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

pub(crate) fn generate_updates_with_meta(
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

    // Only capture match target IDs up front when matches exist, avoiding an unconditional IdList clone.
    let match_entries = if !matches.is_empty() {
        let mut arr = Vec::with_capacity(matches.len());
        for &(from, to) in matches {
            let ids = capture_target_ids(&id_list, from, to);
            let slice = start_doc.slice(from, to, false)?.to_json().to_value();
            arr.push(json::json!({ "ids": ids, "slice": slice }));
        }
        Some(arr)
    } else {
        None
    };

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

    if let Some(match_arr) = match_entries
        && let Some(Value::Object(first)) = updates.first_mut()
    {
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
