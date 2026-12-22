//! Converts a `tarnish::Transform` into articulated JSON `Update[]` with captured target IDs
//! and an updated `IdList`.

use tarnish::transform::{MarkOp, Step, Transform};
use tarnish::{Error, Node, Result, Value, json};

use crate::id_list::{Bind, ElementIdGenerator, IdList};
use crate::replay::{self, Direction};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StepIntent {
    Before,
    Retype,
}

/// Output of converting a ProseMirror `Transform` into articulated updates and the new `IdList`.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct GeneratedUpdates {
    pub id_list: IdList,
    pub updates: Vec<Value>,
}

/// Convert a `Transform` into articulated `Update[]` with `captureTargets: true` + updated `IdList`.
pub fn generate_updates(
    tr: &Transform<'_>,
    id_list: IdList,
    id_gen: &mut ElementIdGenerator,
) -> Result<GeneratedUpdates> {
    generate_updates_with_meta(tr, id_list, id_gen, &[], &[])
}

pub(crate) fn generate_updates_with_meta(
    tr: &Transform<'_>,
    mut id_list: IdList,
    id_gen: &mut ElementIdGenerator,
    intents: &[Option<StepIntent>],
    matches: &[(usize, usize)],
) -> Result<GeneratedUpdates> {
    let start_doc = tr.docs().first().unwrap_or_else(|| tr.doc());
    if id_list.len() != start_doc.content().size() {
        return Err(Error::Range(
            "IdList does not match the starting doc's length".into(),
        ));
    }

    let match_entries = if !matches.is_empty() {
        let mut arr = Vec::with_capacity(matches.len());
        for &(from, to) in matches {
            let ids = replay::capture_target_ids(&id_list, from, to);
            let slice = start_doc.slice(from, to, false)?.to_json().to_value();
            arr.push(json::json!({ "ids": ids, "slice": slice }));
        }
        Some(arr)
    } else {
        None
    };

    let mut updates = Vec::with_capacity(tr.steps().len());
    for (index, step) in tr.steps().iter().enumerate() {
        let doc = &tr.docs()[index];
        let intent = intents.get(index).copied().flatten();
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
                let direction = if intent == Some(StepIntent::Before) {
                    Direction::Backwards
                } else {
                    Direction::Forwards
                };
                let (new_ids, range) = generate_replace_range(
                    *from,
                    *to,
                    slice.size(),
                    direction,
                    id_list,
                    doc,
                    id_gen,
                )?;
                let mut obj = json::Map::new();
                obj.insert("type".into(), Value::String("replace".into()));
                if let Some(step_intent) = intent {
                    obj.insert(
                        "intent".into(),
                        Value::String(
                            match step_intent {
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
                let (ids_after_right, right_range) = generate_replace_around_range(
                    *gap_to,
                    *to,
                    slice.size().saturating_sub(*insert),
                    Direction::Backwards,
                    id_list,
                    doc,
                    id_gen,
                )?;
                let (ids_after_left, left_range) = generate_replace_around_range(
                    *from,
                    *gap_from,
                    *insert,
                    Direction::Forwards,
                    ids_after_right,
                    doc,
                    id_gen,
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
                id_list = ids_after_left;
            }
            Step::Mark { op, from, to, mark } => {
                let from_id = id_list.at_id(*from)?.to_json();
                let to_id = if *to == id_list.len() {
                    Value::Null
                } else {
                    id_list.at_id(*to)?.to_json()
                };
                let target_ids = replay::capture_target_ids(&id_list, *from, *to);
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
                    .and_then(|node| node.attrs().get(attr).map(|val| val.to_value()));
                let mut obj = json::Map::new();
                obj.insert("type".into(), Value::String("nodeAttr".into()));
                obj.insert("elementId".into(), id_list.at_id(*pos)?.to_json());
                match expected {
                    Some(exp) => {
                        obj.insert("expected".into(), exp);
                    }
                    None => {
                        obj.insert("expectedAbsent".into(), Value::Bool(true));
                    }
                }
                obj.insert("attr".into(), Value::String(attr.as_str().into()));
                if let Some(val) = value {
                    obj.insert("value".into(), val.clone());
                }
                updates.push(Value::Object(obj));
            }
            Step::DocAttr { attr, value } => {
                let expected = doc.attrs().get(attr).map(|val| val.to_value());
                let mut obj = json::Map::new();
                obj.insert("type".into(), Value::String("docAttr".into()));
                if let Some(exp) = expected {
                    obj.insert("expected".into(), exp);
                }
                obj.insert("attr".into(), Value::String(attr.as_str().into()));
                if let Some(val) = value {
                    obj.insert("value".into(), val.clone());
                }
                updates.push(Value::Object(obj));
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

    Ok(GeneratedUpdates { id_list, updates })
}

fn generate_replace_around_range(
    from: usize,
    to: usize,
    slice_size: usize,
    direction: Direction,
    id_list: IdList,
    doc: &Node<'_>,
    id_gen: &mut ElementIdGenerator,
) -> Result<(IdList, Value)> {
    if from == to && slice_size == 0 {
        let bind = match direction {
            Direction::Forwards => Bind::Left,
            Direction::Backwards => Bind::Right,
        };
        let anchor = id_list.cursor_at(from, bind)?;
        return Ok((
            id_list,
            json::json!({
                "type": "empty",
                "anchorId": anchor.map(|a| a.to_json()).unwrap_or(Value::Null)
            }),
        ));
    }
    generate_replace_range(from, to, slice_size, direction, id_list, doc, id_gen)
}

fn generate_replace_range(
    from: usize,
    to: usize,
    slice_size: usize,
    direction: Direction,
    mut id_list: IdList,
    doc: &Node<'_>,
    id_gen: &mut ElementIdGenerator,
) -> Result<(IdList, Value)> {
    let deletes = from < to;
    let inserts = slice_size > 0;
    let forwards = direction == Direction::Forwards;

    if inserts && deletes {
        let target_ids = replay::capture_target_ids(&id_list, from, to);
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

    let target_ids = replay::capture_target_ids(&id_list, from, to);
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
