//! Content-agnostic atomic replay of articulated `Update`s onto a ProseMirror document + `IdList`.

use tarnish::transform::{MarkOp, Step, StepResult, Transform};
use tarnish::{Error, Mark, Node, Result, Slice, Value, json};

use crate::id_list::{Bias, Bind, ElementId, IdList};

/// Result of replaying a batch of updates atomically.
pub enum ApplyResult<'a> {
    Ok { doc: Node<'a>, id_list: IdList },
    Conflict { reason: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    Forwards,
    Backwards,
}

#[derive(Clone, Debug)]
struct TargetRun {
    bunch_id: String,
    counter: u64,
    count: usize,
}

impl TargetRun {
    fn from_json(val: &Value) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Type("targetId run must be an object".into()))?;
        let bunch_id = obj
            .get("bunchId")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Type("targetId missing bunchId".into()))?;
        let counter =
            obj.get("counter")
                .and_then(Value::as_f64)
                .ok_or_else(|| Error::Type("targetId missing counter".into()))? as u64;
        let count =
            obj.get("count")
                .and_then(Value::as_f64)
                .ok_or_else(|| Error::Type("targetId missing count".into()))? as usize;
        Ok(TargetRun {
            bunch_id: bunch_id.to_owned(),
            counter,
            count,
        })
    }
}

pub fn capture_target_ids(id_list: &IdList, from: usize, to: usize) -> Vec<Value> {
    let mut runs: Vec<(String, u64, usize)> = Vec::new();
    for pos in from..to {
        if let Ok((b, c)) = id_list.at(pos) {
            if let Some(last) = runs.last_mut()
                && last.0 == b
                && last.1 + last.2 as u64 == c
            {
                last.2 += 1;
            } else {
                runs.push((b.to_owned(), c, 1));
            }
        }
    }
    runs.into_iter()
        .map(|(bunch_id, counter, count)| {
            json::json!({
                "bunchId": bunch_id,
                "counter": counter as i64,
                "count": count as i64
            })
        })
        .collect()
}

fn verify_targets(id_list: &IdList, from: isize, targets_val: Option<&Value>) -> Result<usize> {
    if from < 0 {
        return Err(Error::Other("target no longer exists".into()));
    }
    let Some(arr) = targets_val.and_then(Value::as_array) else {
        return Err(Error::Other("missing targetIds".into()));
    };
    if arr.is_empty() {
        return Err(Error::Other("empty targetIds".into()));
    }
    let mut pos = from as usize;
    for item in arr {
        let run = TargetRun::from_json(item)?;
        if pos + run.count > id_list.len() {
            return Err(Error::Other("target range out of bounds".into()));
        }
        for off in 0..run.count {
            let (b, c) = id_list.at(pos)?;
            if b != run.bunch_id || c != run.counter + off as u64 {
                return Err(Error::Other("target ids changed".into()));
            }
            pos += 1;
        }
    }
    Ok(pos)
}

fn find_replace_range(
    range: &json::Map,
    dir: Direction,
    ids: &IdList,
    doc: &Node<'_>,
    require_anchor: bool,
) -> Result<(usize, usize)> {
    let kind = range
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("range missing type".into()))?;

    if kind == "insert" || kind == "empty" {
        let anchor = match range.get("anchorId") {
            Some(Value::Null) | None => None,
            Some(v) => Some(ElementId::from_json(v)?),
        };
        if require_anchor
            && let Some(ref a) = anchor
            && !ids.has(a)
        {
            return Err(Error::Other("insertion anchor no longer exists".into()));
        }
        let bind = match dir {
            Direction::Forwards => Bind::Left,
            Direction::Backwards => Bind::Right,
        };
        let pos = ids.cursor_index(anchor.as_ref(), bind)?;
        return Ok((pos, pos));
    }

    let anchor = ElementId::from_json(
        range
            .get("anchorId")
            .ok_or_else(|| Error::Type("range missing anchorId".into()))?,
    )?;
    let head = ElementId::from_json(
        range
            .get("headInclId")
            .ok_or_else(|| Error::Type("range missing headInclId".into()))?,
    )?;
    let (first, last) = match dir {
        Direction::Forwards => (&anchor, &head),
        Direction::Backwards => (&head, &anchor),
    };
    let from = ids
        .index_of(first, Bias::Right)
        .ok_or_else(|| Error::Other("replacement start not found".into()))?;
    let to = ids
        .index_of(last, Bias::Left)
        .ok_or_else(|| Error::Other("replacement end not found".into()))?
        + 1;
    if verify_targets(ids, from, range.get("targetIds"))? != to as usize {
        return Err(Error::Other("replacement target changed".into()));
    }
    let from = from as usize;
    let to = to as usize;
    if let Some(expected_val) = range.get("expected") {
        let expected = Slice::from_json(doc.schema(), expected_val)?;
        if doc.slice(from, to, false)? != expected {
            return Err(Error::Other("replacement content changed".into()));
        }
    }
    Ok((from, to))
}

fn apply_replace_range(
    range: &json::Map,
    from: usize,
    to: usize,
    slice_size: usize,
    dir: Direction,
    ids: &mut IdList,
) -> Result<()> {
    let kind = range.get("type").and_then(Value::as_str).unwrap_or("empty");
    if kind == "empty" {
        return Ok(());
    }
    ids.delete_range(from, to)?;
    if kind == "delete" {
        return Ok(());
    }
    let new_id = ElementId::from_json(
        range
            .get("newId")
            .ok_or_else(|| Error::Type("replace/insert range missing newId".into()))?,
    )?;
    let rel_key = if kind == "insert" {
        "anchorId"
    } else {
        "headInclId"
    };
    let rel = match range.get(rel_key) {
        Some(Value::Null) | None => None,
        Some(v) => Some(ElementId::from_json(v)?),
    };
    match dir {
        Direction::Forwards => ids.insert_after(rel.as_ref(), new_id, slice_size),
        Direction::Backwards => ids.insert_before(rel.as_ref(), new_id, slice_size),
    }
}

fn apply_step<'a>(tr: &mut Transform<'a>, step: Step<'a>) -> Result<()> {
    match tr.maybe_step(step)? {
        StepResult::Ok(_) => Ok(()),
        StepResult::Failed(reason) => Err(Error::Other(reason.into())),
    }
}

/// Replay an array of articulated `Update` JSON objects atomically onto `(doc, id_list)`.
pub fn apply_updates_atomic<'a>(
    updates: &[Value],
    before_doc: Node<'a>,
    mut id_list: IdList,
    require_anchor: bool,
) -> ApplyResult<'a> {
    if id_list.len() != before_doc.content().size() {
        return ApplyResult::Conflict {
            reason: format!(
                "IdList length {} does not match document size {}",
                id_list.len(),
                before_doc.content().size()
            ),
        };
    }

    let mut tr = Transform::new(before_doc.clone());

    for update in updates {
        if let Err(err) = apply_one(update, &mut tr, &mut id_list, require_anchor) {
            return ApplyResult::Conflict {
                reason: err.to_string(),
            };
        }
        if id_list.len() != tr.doc().content().size() {
            return ApplyResult::Conflict {
                reason: "IdList does not match the doc's length after update".to_owned(),
            };
        }
    }

    let after_doc = tr.doc().clone();
    if tr.doc_changed()
        && let Err(err) = after_doc.check()
    {
        return ApplyResult::Conflict {
            reason: err.to_string(),
        };
    }

    ApplyResult::Ok {
        doc: after_doc,
        id_list,
    }
}

fn apply_one<'a>(
    update: &Value,
    tr: &mut Transform<'a>,
    ids: &mut IdList,
    require_anchor: bool,
) -> Result<()> {
    let obj = update
        .as_object()
        .ok_or_else(|| Error::Type("update must be an object".into()))?;

    // Check `matches` preconditions first
    if let Some(matches) = obj.get("matches").and_then(Value::as_array) {
        for m in matches {
            let m_obj = m
                .as_object()
                .ok_or_else(|| Error::Type("match must be an object".into()))?;
            let target_ids = m_obj
                .get("ids")
                .and_then(Value::as_array)
                .ok_or_else(|| Error::Type("match missing ids".into()))?;
            let first = target_ids
                .first()
                .ok_or_else(|| Error::Type("match ids empty".into()))?;
            let first_id = ElementId::from_json(first)?;
            let from = ids
                .index_of(&first_id, Bias::None)
                .ok_or_else(|| Error::Other("matched content changed".into()))?;
            let to = verify_targets(ids, from, m_obj.get("ids"))?;
            let slice_val = m_obj
                .get("slice")
                .ok_or_else(|| Error::Type("match missing slice".into()))?;
            let expected = Slice::from_json(tr.doc().schema(), slice_val)?;
            if tr.doc().slice(from as usize, to, false)? != expected {
                return Err(Error::Other("matched content changed".into()));
            }
        }
    }

    let kind = obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("update missing type".into()))?;

    let schema = tr.doc().schema().clone();

    match kind {
        "replace" => {
            let range = obj
                .get("range")
                .and_then(Value::as_object)
                .ok_or_else(|| Error::Type("replace update missing range".into()))?;
            let dir = if obj.get("intent").and_then(Value::as_str) == Some("before") {
                Direction::Backwards
            } else {
                Direction::Forwards
            };
            let (from, to) = find_replace_range(range, dir, ids, tr.doc(), require_anchor)?;
            let slice = match obj.get("slice") {
                Some(v) if !v.is_null() => Slice::from_json(&schema, v)?,
                _ => Slice::empty(),
            };
            let slice_size = slice.size();
            let structure = obj
                .get("structure")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            apply_step(
                tr,
                Step::Replace {
                    from,
                    to,
                    slice,
                    structure,
                },
            )?;
            apply_replace_range(range, from, to, slice_size, dir, ids)
        }
        "replaceAround" => {
            let left_range = obj
                .get("leftRange")
                .and_then(Value::as_object)
                .ok_or_else(|| Error::Type("replaceAround missing leftRange".into()))?;
            let right_range = obj
                .get("rightRange")
                .and_then(Value::as_object)
                .ok_or_else(|| Error::Type("replaceAround missing rightRange".into()))?;
            let (gap_to, to) = find_replace_range(
                right_range,
                Direction::Backwards,
                ids,
                tr.doc(),
                require_anchor,
            )?;
            let (from, gap_from) = find_replace_range(
                left_range,
                Direction::Forwards,
                ids,
                tr.doc(),
                require_anchor,
            )?;
            let slice = match obj.get("slice") {
                Some(v) if !v.is_null() => Slice::from_json(&schema, v)?,
                _ => Slice::empty(),
            };
            let slice_size = slice.size();
            let insert = obj
                .get("insert")
                .and_then(Value::as_f64)
                .ok_or_else(|| Error::Type("replaceAround missing insert".into()))?
                as usize;
            let structure = obj
                .get("structure")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            apply_step(
                tr,
                Step::ReplaceAround {
                    from,
                    to,
                    gap_from,
                    gap_to,
                    slice,
                    insert,
                    structure,
                },
            )?;
            apply_replace_range(
                right_range,
                gap_to,
                to,
                slice_size.saturating_sub(insert),
                Direction::Backwards,
                ids,
            )?;
            apply_replace_range(left_range, from, gap_from, insert, Direction::Forwards, ids)
        }
        "changeMark" => {
            let from_id = ElementId::from_json(
                obj.get("fromId")
                    .ok_or_else(|| Error::Type("changeMark missing fromId".into()))?,
            )?;
            let from = ids
                .index_of(&from_id, Bias::None)
                .ok_or_else(|| Error::Other("mark target not found".into()))?;
            let to = verify_targets(ids, from, obj.get("targetIds"))?;
            let from = from as usize;
            if from < to {
                let mark = Mark::from_json(
                    &schema,
                    obj.get("mark")
                        .ok_or_else(|| Error::Type("changeMark missing mark".into()))?,
                )?;
                let op = match obj.get("action").and_then(Value::as_str) {
                    Some("add") => MarkOp::Add,
                    Some("remove") => MarkOp::Remove,
                    _ => return Err(Error::Type("changeMark invalid action".into())),
                };
                apply_step(tr, Step::Mark { op, from, to, mark })?;
            }
            Ok(())
        }
        "changeNodeMark" => {
            let el_id = ElementId::from_json(
                obj.get("elementId")
                    .ok_or_else(|| Error::Type("changeNodeMark missing elementId".into()))?,
            )?;
            let pos = ids
                .index_of(&el_id, Bias::None)
                .ok_or_else(|| Error::Other("node mark target not found".into()))?
                as usize;
            let mark = Mark::from_json(
                &schema,
                obj.get("mark")
                    .ok_or_else(|| Error::Type("changeNodeMark missing mark".into()))?,
            )?;
            let op = match obj.get("action").and_then(Value::as_str) {
                Some("add") => MarkOp::Add,
                Some("remove") => MarkOp::Remove,
                _ => return Err(Error::Type("changeNodeMark invalid action".into())),
            };
            apply_step(tr, Step::NodeMark { op, pos, mark })
        }
        "nodeAttr" => {
            let el_id = ElementId::from_json(
                obj.get("elementId")
                    .ok_or_else(|| Error::Type("nodeAttr missing elementId".into()))?,
            )?;
            let pos = ids
                .index_of(&el_id, Bias::None)
                .ok_or_else(|| Error::Other("nodeAttr target not found".into()))?
                as usize;
            let attr = obj
                .get("attr")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::Type("nodeAttr missing attr".into()))?;
            let node = tr
                .doc()
                .node_at(pos)?
                .ok_or_else(|| Error::Other("nodeAttr target missing".into()))?;
            if let Some(expected) = obj.get("expected") {
                let current = node
                    .attrs()
                    .get(attr)
                    .map(|v| v.to_value())
                    .unwrap_or(Value::Null);
                if &current != expected {
                    return Err(Error::Other(format!("attribute changed: {attr}").into()));
                }
            }
            let value = obj.get("value").cloned();
            apply_step(
                tr,
                Step::Attr {
                    pos,
                    attr: attr.to_owned(),
                    value,
                },
            )
        }
        "docAttr" => {
            let attr = obj
                .get("attr")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::Type("docAttr missing attr".into()))?;
            let value = obj.get("value").cloned();
            apply_step(
                tr,
                Step::DocAttr {
                    attr: attr.to_owned(),
                    value,
                },
            )
        }
        other => Err(Error::Type(format!("Unknown update type: {other}").into())),
    }
}
