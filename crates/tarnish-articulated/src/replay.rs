//! Content-agnostic atomic replay of articulated `Update`s onto a ProseMirror document + `IdList`.

use rustc_hash::FxHashSet;
use tarnish::js::stack;
use tarnish::transform::{MarkOp, Step, StepResult, Transform};
use tarnish::{AttributeDefault, Error, Mark, Node, Result, Slice, Value, json};

use crate::attr_schema::{AttrSchemas, TypeKind};
use crate::id_list::{self, Bias, Bind, ElementId, IdList};
use crate::object_id;
use crate::xml::XmlOptions;

/// Whether insertion anchors must still exist (not tombstoned) during atomic replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum AnchorPolicy {
    #[default]
    Required,
    Optional,
}

/// Whether updates must carry optimistic-concurrency targets (`expected` / `targetIds`),
/// matching `articulated-ops`'s `hasUpdateTargets`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum TargetsPolicy {
    #[default]
    Required,
    Optional,
}

/// Direction along the document when locating or mutating replace ranges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Direction {
    Forwards,
    Backwards,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplaceKind {
    Normal,
    Retype,
}

/// Policy passed to [`apply_updates_atomic`].
#[derive(Clone, Copy, Debug, Default)]
#[non_exhaustive]
pub struct ApplyOptions<'a> {
    anchor: AnchorPolicy,
    targets: TargetsPolicy,
    xml_opts: Option<&'a XmlOptions>,
    attr_schemas: Option<&'a AttrSchemas>,
    unique_object_id_attr: Option<&'a str>,
}

impl<'a> ApplyOptions<'a> {
    /// Construct default [`ApplyOptions`] (`AnchorPolicy::Required`, `TargetsPolicy::Required`).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Configure whether insertion anchors must still exist.
    #[must_use]
    pub fn with_anchor(mut self, anchor: AnchorPolicy) -> Self {
        self.anchor = anchor;
        self
    }

    /// Configure whether updates must carry optimistic-concurrency target checks.
    #[must_use]
    pub fn with_targets(mut self, targets: TargetsPolicy) -> Self {
        self.targets = targets;
        self
    }

    /// Configure managed block attributes that updates cannot mutate.
    #[must_use]
    pub fn with_xml_opts(mut self, xml_opts: &'a XmlOptions) -> Self {
        self.xml_opts = Some(xml_opts);
        self
    }

    /// Configure compiled JSON Schema attribute validators checked on changed nodes and marks.
    #[must_use]
    pub fn with_attr_schemas(mut self, attr_schemas: &'a AttrSchemas) -> Self {
        self.attr_schemas = Some(attr_schemas);
        self
    }

    /// Enforce unique lowercase 24-hex ObjectIds on `attr` for newly created managed blocks.
    #[must_use]
    pub fn with_unique_object_id_attr(mut self, attr: &'a str) -> Self {
        self.unique_object_id_attr = Some(attr);
        self
    }
}

/// Result of replaying a batch of updates atomically.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum ApplyResult<'a> {
    Ok { doc: Node<'a>, id_list: IdList },
    Conflict { reason: String },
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
        let counter_val = obj
            .get("counter")
            .ok_or_else(|| Error::Type("targetId missing counter".into()))?;
        let count_val = obj
            .get("count")
            .ok_or_else(|| Error::Type("targetId missing count".into()))?;
        let counter = id_list::value_to_u64(counter_val, "targetId.counter")?;
        let count = id_list::value_to_usize(count_val, "targetId.count")?;
        counter
            .checked_add(count as u64)
            .ok_or_else(|| Error::Range("targetId counter overflow".into()))?;
        Ok(Self {
            bunch_id: bunch_id.to_owned(),
            counter,
            count,
        })
    }
}

#[must_use]
pub fn capture_target_ids(id_list: &IdList, from: usize, to: usize) -> Vec<Value> {
    let mut runs: Vec<TargetRun> = Vec::new();
    for pos in from..to {
        if let Ok((bunch_id, counter)) = id_list.at(pos) {
            if let Some(last) = runs.last_mut()
                && last.bunch_id == bunch_id
                && last.counter.checked_add(last.count as u64) == Some(counter)
            {
                last.count += 1;
            } else {
                runs.push(TargetRun {
                    bunch_id: bunch_id.to_owned(),
                    counter,
                    count: 1,
                });
            }
        }
    }
    runs.into_iter()
        .map(|run| {
            json::json!({
                "bunchId": run.bunch_id,
                "counter": run.counter as f64,
                "count": run.count as f64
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
        let end = pos
            .checked_add(run.count)
            .ok_or_else(|| Error::Other("target range overflow".into()))?;
        if end > id_list.len() {
            return Err(Error::Other("target range out of bounds".into()));
        }
        for off in 0..run.count {
            let (bunch_id, counter) = id_list.at(pos)?;
            if bunch_id != run.bunch_id || counter != run.counter + off as u64 {
                return Err(Error::Other("target ids changed".into()));
            }
            pos += 1;
        }
    }
    Ok(pos)
}

fn find_replace_range(
    range: &json::Map,
    direction: Direction,
    ids: &IdList,
    doc: &Node<'_>,
    opts: &ApplyOptions<'_>,
) -> Result<(usize, usize)> {
    let kind = range
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("range missing type".into()))?;

    if kind == "insert" || kind == "empty" {
        let anchor = match range.get("anchorId") {
            Some(Value::Null) | None => None,
            Some(val) => Some(ElementId::from_json(val)?),
        };
        if opts.anchor == AnchorPolicy::Required
            && let Some(ref anchor_id) = anchor
            && !ids.has(anchor_id)
        {
            return Err(Error::Other("insertion anchor no longer exists".into()));
        }
        let bind = match direction {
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
    let (first, last) = match direction {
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
    match range.get("expected") {
        Some(expected_val) => {
            let expected = Slice::from_json(doc.schema(), expected_val)?;
            if doc.slice(from, to, false)? != expected {
                return Err(Error::Other("replacement content changed".into()));
            }
        }
        None if opts.targets == TargetsPolicy::Required => {
            return Err(Error::Other(
                "update range requires expected original slice".into(),
            ));
        }
        None => {}
    }
    Ok((from, to))
}

fn apply_replace_range(
    range: &json::Map,
    from: usize,
    to: usize,
    slice_size: usize,
    direction: Direction,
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
    let relative_key = if kind == "insert" {
        "anchorId"
    } else {
        "headInclId"
    };
    let relative = match range.get(relative_key) {
        Some(Value::Null) | None => None,
        Some(val) => Some(ElementId::from_json(val)?),
    };
    match direction {
        Direction::Forwards => ids.insert_after(relative.as_ref(), new_id, slice_size),
        Direction::Backwards => ids.insert_before(relative.as_ref(), new_id, slice_size),
    }
}

fn apply_step<'a>(tr: &mut Transform<'a>, step: Step<'a>) -> Result<()> {
    match tr.maybe_step(step)? {
        StepResult::Ok(_) => Ok(()),
        StepResult::Failed(reason) => Err(Error::Other(reason)),
    }
}

fn assert_declared_attr(node: &Node<'_>, attr: &str) -> Result<()> {
    if !node
        .node_type()
        .spec()
        .attrs
        .iter()
        .any(|(name, _)| name == attr)
    {
        return Err(Error::Other(format!(
            "<{}> has no attribute \"{attr}\"",
            node.node_type().name()
        )));
    }
    Ok(())
}

/// Collect existing values of `unique_object_id_attr` on all nodes in `doc` whose type manages that
/// attribute, so delete+recreate cannot reuse an existing ID in the same batch.
fn collect_existing_object_ids(
    doc: &Node<'_>,
    xml_opts: &XmlOptions,
    id_attr: &str,
) -> Result<FxHashSet<String>> {
    let mut seen = FxHashSet::default();
    doc.descendants(&mut |node, _, _, _| {
        if xml_opts.is_managed(node.node_type().name(), id_attr)
            && let Some(val) = node.attrs().get(id_attr)
            && let tarnish::chunk::Kind::String(text) = val.kind()
        {
            seen.insert(text.to_owned());
        }
        Ok(true)
    })?;
    Ok(seen)
}

/// Exact port of `articulated-ops/src/managed-attrs.ts`'s `checkManagedAttrs` plus
/// `allowInitialAttribute` for unique ObjectId + schema defaults on new managed nodes.
fn check_managed_attrs(
    doc: &Node<'_>,
    span: std::ops::Range<usize>,
    slice: &Slice<'_>,
    kind: ReplaceKind,
    opts: &ApplyOptions<'_>,
    seen_ids: &mut FxHashSet<String>,
) -> Result<()> {
    let Some(xml_opts) = opts.xml_opts else {
        return Ok(());
    };
    let is_retype = kind == ReplaceKind::Retype;
    let original = if is_retype {
        doc.node_at(span.start)?
    } else {
        None
    };
    if is_retype {
        let valid_retype = original.as_ref().is_some_and(|orig| {
            span.start + orig.node_size() == span.end
                && slice.content().child_count() == 1
                && slice.open_start() == 0
                && slice.open_end() == 0
        });
        if !valid_retype {
            return Err(Error::Other("A retype must replace one block".into()));
        }
    }

    let open_start = slice.open_start();
    slice.content().descendants(&mut |node, pos, _, _| {
        if pos < open_start {
            return Ok(true);
        }
        let node_type = node.node_type();
        let managed = xml_opts.managed_for(node_type.name());
        if managed.is_empty() {
            return Ok(true);
        }
        for name in managed {
            let new_val = node.attrs().get(name).map(|v| v.to_value());
            if pos == 0
                && let Some(ref orig) = original
                && let Some(orig_val) = orig.attrs().get(name).map(|v| v.to_value())
            {
                if new_val.as_ref() != Some(&orig_val) {
                    return Err(Error::Other(format!(
                        "Cannot change managed attribute {name}"
                    )));
                }
                continue;
            }
            if opts.unique_object_id_attr == Some(name.as_str()) {
                let Some(Value::String(ref id_str)) = new_val else {
                    return Err(Error::Other(format!(
                        "Invalid initial managed attribute {name}"
                    )));
                };
                if !object_id::is_object_id(id_str.as_str()) || !seen_ids.insert(id_str.to_string())
                {
                    return Err(Error::Other(format!(
                        "Invalid initial managed attribute {name}"
                    )));
                }
            } else {
                let default = node_type
                    .spec()
                    .attrs
                    .iter()
                    .find(|(k, _)| k == name)
                    .map(|(_, spec)| &spec.default);
                let matches_default = match (default, new_val.as_ref()) {
                    (Some(AttributeDefault::Value(def)), Some(actual)) => actual == def,
                    (Some(AttributeDefault::Undefined), None) => true,
                    _ => false,
                };
                if !matches_default {
                    return Err(Error::Other(format!(
                        "Invalid initial managed attribute {name}"
                    )));
                }
            }
        }
        Ok(true)
    })
}

/// Exact port of `articulated-ops/src/replay.ts`'s `changedAttrError`: validates only nodes and
/// marks that were created or whose markup/attrs changed relative to `(before_doc, before_ids)`.
fn changed_attr_error(
    before_doc: &Node<'_>,
    before_ids: &IdList,
    after_doc: &Node<'_>,
    after_ids: &IdList,
    schemas: &AttrSchemas,
) -> Result<Option<String>> {
    if schemas.is_empty() {
        return Ok(None);
    }
    let root_changed = before_doc.node_type().name() != after_doc.node_type().name()
        || before_doc.attrs().to_map() != after_doc.attrs().to_map();
    if root_changed
        && let Err(err) = schemas.validate_attrs(
            TypeKind::Node,
            after_doc.node_type().name(),
            &after_doc.attrs(),
        )
    {
        return Ok(Some(err.to_string()));
    }

    let mut error: Option<String> = None;
    stack::grow(|| {
        after_doc.descendants(&mut |node, pos, _, _| {
            if error.is_some() {
                return Ok(false);
            }
            let id = after_ids.at_id(pos)?;
            let previous = match before_ids.index_of(&id, Bias::None) {
                Some(old_pos) => before_doc.node_at(old_pos as usize)?,
                None => None,
            };
            if previous.as_ref().is_some_and(|prev| *prev == *node) {
                return Ok(false);
            }

            let markup_changed = match previous.as_ref() {
                None => true,
                Some(prev) => {
                    prev.node_type().name() != node.node_type().name()
                        || prev.attrs().to_map() != node.attrs().to_map()
                }
            };
            if markup_changed
                && let Err(reason) =
                    schemas.validate_attrs(TypeKind::Node, node.node_type().name(), &node.attrs())
            {
                error = Some(reason.to_string());
                return Ok(false);
            }

            for mark in node.marks().iter() {
                let Err(failure) =
                    schemas.validate_attrs(TypeKind::Mark, mark.mark_type().name(), &mark.attrs())
                else {
                    continue;
                };
                let end = pos + if node.is_text() { node.node_size() } else { 1 };
                for offset in pos..end {
                    let char_id = after_ids.at_id(offset)?;
                    let old_node = match before_ids.index_of(&char_id, Bias::None) {
                        Some(old_pos) => before_doc.node_at(old_pos as usize)?,
                        None => None,
                    };
                    let had_mark = old_node
                        .as_ref()
                        .is_some_and(|old| old.marks().iter().any(|existing| existing == mark));
                    if !had_mark {
                        error = Some(failure.to_string());
                        return Ok(false);
                    }
                }
            }
            Ok(true)
        })
    })?;
    Ok(error)
}

/// Replay an array of articulated `Update` JSON objects atomically onto `(before_doc, before_ids)`.
#[must_use]
pub fn apply_updates_atomic<'a>(
    updates: &[Value],
    before_doc: &Node<'a>,
    before_id_list: &IdList,
    opts: &ApplyOptions<'_>,
) -> ApplyResult<'a> {
    if before_id_list.len() != before_doc.content().size() {
        return ApplyResult::Conflict {
            reason: format!(
                "IdList length {} does not match document size {}",
                before_id_list.len(),
                before_doc.content().size()
            ),
        };
    }

    if updates.is_empty() {
        return ApplyResult::Ok {
            doc: before_doc.clone(),
            id_list: before_id_list.clone(),
        };
    }

    let mut id_list = before_id_list.clone();
    let mut tr = Transform::new(before_doc.clone());

    let mut seen_ids = match (opts.xml_opts, opts.unique_object_id_attr) {
        (Some(xml_opts), Some(id_attr)) => {
            match collect_existing_object_ids(before_doc, xml_opts, id_attr) {
                Ok(set) => set,
                Err(err) => {
                    return ApplyResult::Conflict {
                        reason: err.to_string(),
                    };
                }
            }
        }
        _ => FxHashSet::default(),
    };

    for update in updates {
        if let Err(err) = apply_one(update, &mut tr, &mut id_list, opts, &mut seen_ids) {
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
    if tr.doc_changed() {
        if let Err(err) = after_doc.check() {
            return ApplyResult::Conflict {
                reason: err.to_string(),
            };
        }
        if let Some(schemas) = opts.attr_schemas {
            match changed_attr_error(before_doc, before_id_list, &after_doc, &id_list, schemas) {
                Ok(None) => {}
                Ok(Some(reason)) => return ApplyResult::Conflict { reason },
                Err(err) => {
                    return ApplyResult::Conflict {
                        reason: err.to_string(),
                    };
                }
            }
        }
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
    opts: &ApplyOptions<'_>,
    seen_ids: &mut FxHashSet<String>,
) -> Result<()> {
    let obj = update
        .as_object()
        .ok_or_else(|| Error::Type("update must be an object".into()))?;

    if let Some(matches) = obj.get("matches").and_then(Value::as_array) {
        for entry in matches {
            let match_obj = entry
                .as_object()
                .ok_or_else(|| Error::Type("match must be an object".into()))?;
            let target_ids = match_obj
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
            let to = verify_targets(ids, from, match_obj.get("ids"))?;
            let slice_val = match_obj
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
            let direction = if obj.get("intent").and_then(Value::as_str) == Some("before") {
                Direction::Backwards
            } else {
                Direction::Forwards
            };
            let replace_kind = if obj.get("intent").and_then(Value::as_str) == Some("retype") {
                ReplaceKind::Retype
            } else {
                ReplaceKind::Normal
            };
            let (from, to) = find_replace_range(range, direction, ids, tr.doc(), opts)?;
            let slice = match obj.get("slice") {
                Some(val) if !val.is_null() => Slice::from_json(&schema, val)?,
                _ => Slice::empty(),
            };
            check_managed_attrs(tr.doc(), from..to, &slice, replace_kind, opts, seen_ids)?;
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
            apply_replace_range(range, from, to, slice_size, direction, ids)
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
            let replace_kind = if obj.get("intent").and_then(Value::as_str) == Some("retype") {
                ReplaceKind::Retype
            } else {
                ReplaceKind::Normal
            };
            let (gap_to, to) =
                find_replace_range(right_range, Direction::Backwards, ids, tr.doc(), opts)?;
            let (from, gap_from) =
                find_replace_range(left_range, Direction::Forwards, ids, tr.doc(), opts)?;
            let slice = match obj.get("slice") {
                Some(val) if !val.is_null() => Slice::from_json(&schema, val)?,
                _ => Slice::empty(),
            };
            check_managed_attrs(tr.doc(), from..to, &slice, replace_kind, opts, seen_ids)?;
            let slice_size = slice.size();
            let insert_val = obj
                .get("insert")
                .ok_or_else(|| Error::Type("replaceAround missing insert".into()))?;
            let insert = id_list::value_to_usize(insert_val, "replaceAround.insert")?;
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
            let element_id = ElementId::from_json(
                obj.get("elementId")
                    .ok_or_else(|| Error::Type("changeNodeMark missing elementId".into()))?,
            )?;
            let pos = ids
                .index_of(&element_id, Bias::None)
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
            let element_id = ElementId::from_json(
                obj.get("elementId")
                    .ok_or_else(|| Error::Type("nodeAttr missing elementId".into()))?,
            )?;
            let pos = ids
                .index_of(&element_id, Bias::None)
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
            assert_declared_attr(&node, attr)?;
            if let Some(xml_opts) = opts.xml_opts
                && xml_opts.is_managed(node.node_type().name(), attr)
            {
                return Err(Error::Other(format!(
                    "Cannot change managed attribute {attr}"
                )));
            }
            let current = node.attrs().get(attr).map(|val| val.to_value());
            match obj.get("expected") {
                Some(expected) => {
                    if current.as_ref() != Some(expected) {
                        return Err(Error::Other(format!("attribute changed: {attr}")));
                    }
                }
                None if opts.targets == TargetsPolicy::Required => {
                    // JSON strips `"expected": undefined` for `AttributeDefault::Undefined` attrs
                    // (e.g. `flatListItem*` `indent`). Accept absent `expected` only when the
                    // schema default is `Undefined` AND the attribute is still unset on `node`.
                    let allows_undefined = node
                        .node_type()
                        .spec()
                        .attrs
                        .iter()
                        .find(|(k, _)| k == attr)
                        .is_some_and(|(_, spec)| {
                            matches!(spec.default, AttributeDefault::Undefined)
                        });
                    if !(allows_undefined && current.is_none()) {
                        return Err(Error::Other(
                            "nodeAttr update requires expected original value".into(),
                        ));
                    }
                }
                None => {}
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
            assert_declared_attr(tr.doc(), attr)?;
            let value = obj.get("value").cloned();
            apply_step(
                tr,
                Step::DocAttr {
                    attr: attr.to_owned(),
                    value,
                },
            )
        }
        other => Err(Error::Type(format!("Unknown update type: {other}"))),
    }
}
