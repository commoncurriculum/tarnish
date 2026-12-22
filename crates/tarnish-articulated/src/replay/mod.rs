//! Content-agnostic atomic replay of articulated [`Update`]s onto a ProseMirror document +
//! [`IdList`].
//!
//! External update JSON is parsed once at the boundary into the closed [`Update`] and
//! [`ReplaceRange`] enums so impossible field combinations and `undefined`-vs-`null` ambiguity on
//! boxed `expected` cannot reach step execution.

mod parse;
mod validate;

pub use parse::{ExpectedAttr, MatchCheck, ReplaceRange, TargetRun, Update, UpdateKind};

use tarnish::transform::{Step, StepResult, Transform};
use tarnish::{Error, Mark, Node, Result, Slice, Value, json};

use crate::attr_schema::AttrSchemas;
use crate::id_list::{Bias, Bind, IdList};
use crate::validated::ValidatedDoc;
use crate::xml::XmlOptions;
use validate::{
    LazyObjectIds, assert_declared_attr, changed_attr_error, check_managed_attrs,
    verify_target_runs,
};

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
#[non_exhaustive]
pub enum Direction {
    Forwards,
    Backwards,
}

/// Whether a replace/replaceAround step is a normal replacement or a block retype.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReplaceKind {
    Normal,
    Retype,
}

/// Policy passed to [`apply_updates_atomic`] and [`apply_typed_updates_atomic`].
#[derive(Clone, Copy, Debug, Default)]
#[non_exhaustive]
pub struct ApplyOptions<'a> {
    pub(crate) anchor: AnchorPolicy,
    pub(crate) targets: TargetsPolicy,
    pub(crate) xml_opts: Option<&'a XmlOptions>,
    pub(crate) attr_schemas: Option<&'a AttrSchemas>,
    pub(crate) unique_object_id_attr: Option<&'a str>,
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

/// Result of replaying updates onto an already-validated [`ValidatedDoc`], avoiding a redundant
/// post-apply `doc.check()` when constructing the resulting [`ValidatedDoc`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum ValidatedApplyResult<'a> {
    Ok(ValidatedDoc<'a>),
    Conflict { reason: String },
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

fn find_replace_range(
    range: &ReplaceRange,
    direction: Direction,
    ids: &IdList,
    doc: &Node<'_>,
    opts: &ApplyOptions<'_>,
) -> Result<(usize, usize)> {
    match range {
        ReplaceRange::Empty { anchor_id } | ReplaceRange::Insert { anchor_id, .. } => {
            if opts.anchor == AnchorPolicy::Required
                && let Some(anchor) = anchor_id
                && !ids.has(anchor)
            {
                return Err(Error::Other("insertion anchor no longer exists".into()));
            }
            let bind = match direction {
                Direction::Forwards => Bind::Left,
                Direction::Backwards => Bind::Right,
            };
            let pos = ids.cursor_index(anchor_id.as_ref(), bind)?;
            Ok((pos, pos))
        }
        ReplaceRange::Delete {
            anchor_id,
            head_incl_id,
            target_ids,
            expected,
        }
        | ReplaceRange::Replace {
            anchor_id,
            head_incl_id,
            target_ids,
            expected,
            ..
        } => {
            let (first, last) = match direction {
                Direction::Forwards => (anchor_id, head_incl_id),
                Direction::Backwards => (head_incl_id, anchor_id),
            };
            let from = ids
                .index_of(first, Bias::Right)
                .ok_or_else(|| Error::Other("replacement start not found".into()))?;
            let to = ids
                .index_of(last, Bias::Left)
                .ok_or_else(|| Error::Other("replacement end not found".into()))?
                + 1;
            if opts.targets == TargetsPolicy::Required || target_ids.is_some() {
                if verify_target_runs(ids, from, target_ids.as_deref())? != to as usize {
                    return Err(Error::Other("replacement target changed".into()));
                }
            } else if from < 0 || to < from {
                return Err(Error::Other("target no longer exists".into()));
            }
            let from = from as usize;
            let to = to as usize;
            match expected {
                Some(expected_val) => {
                    let expected_slice = Slice::from_json(doc.schema(), expected_val)?;
                    if doc.slice(from, to, false)? != expected_slice {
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
    }
}

fn apply_replace_range(
    range: &ReplaceRange,
    from: usize,
    to: usize,
    slice_size: usize,
    direction: Direction,
    ids: &mut IdList,
) -> Result<()> {
    match range {
        ReplaceRange::Empty { .. } => Ok(()),
        ReplaceRange::Delete { .. } => ids.delete_range(from, to),
        ReplaceRange::Insert { anchor_id, new_id } => {
            ids.delete_range(from, to)?;
            match direction {
                Direction::Forwards => {
                    ids.insert_after(anchor_id.as_ref(), new_id.clone(), slice_size)
                }
                Direction::Backwards => {
                    ids.insert_before(anchor_id.as_ref(), new_id.clone(), slice_size)
                }
            }
        }
        ReplaceRange::Replace {
            head_incl_id,
            new_id,
            ..
        } => {
            ids.delete_range(from, to)?;
            match direction {
                Direction::Forwards => {
                    ids.insert_after(Some(head_incl_id), new_id.clone(), slice_size)
                }
                Direction::Backwards => {
                    ids.insert_before(Some(head_incl_id), new_id.clone(), slice_size)
                }
            }
        }
    }
}

fn apply_step<'a>(tr: &mut Transform<'a>, step: Step<'a>) -> Result<()> {
    match tr.maybe_step(step)? {
        StepResult::Ok(_) => Ok(()),
        StepResult::Failed(reason) => Err(Error::Other(reason)),
    }
}

/// Parse an array of articulated `Update` JSON objects and replay them atomically onto
/// `(before_doc, before_id_list)`.
#[must_use]
pub fn apply_updates_atomic<'a>(
    updates: &[Value],
    before_doc: &Node<'a>,
    before_id_list: &IdList,
    opts: &ApplyOptions<'_>,
) -> ApplyResult<'a> {
    let mut parsed = Vec::with_capacity(updates.len());
    for raw in updates {
        match Update::from_json(raw) {
            Ok(update) => parsed.push(update),
            Err(err) => {
                return ApplyResult::Conflict {
                    reason: err.to_string(),
                };
            }
        }
    }
    apply_typed_updates_atomic(&parsed, before_doc, before_id_list, opts)
}

/// Replay a slice of already-parsed [`Update`]s atomically onto `(before_doc, before_id_list)`.
#[must_use]
pub fn apply_typed_updates_atomic<'a>(
    updates: &[Update],
    before_doc: &Node<'a>,
    before_id_list: &IdList,
    opts: &ApplyOptions<'_>,
) -> ApplyResult<'a> {
    match apply_typed_updates_inner(updates, before_doc, before_id_list, opts) {
        Ok((doc, id_list)) => ApplyResult::Ok { doc, id_list },
        Err(reason) => ApplyResult::Conflict { reason },
    }
}

pub(crate) fn apply_validated_updates<'a>(
    updates: &[Update],
    before: &ValidatedDoc<'a>,
    opts: &ApplyOptions<'_>,
) -> ValidatedApplyResult<'a> {
    match apply_typed_updates_inner(updates, before.doc(), before.id_list(), opts) {
        Ok((doc, id_list)) => ValidatedApplyResult::Ok(ValidatedDoc::from_checked(doc, id_list)),
        Err(reason) => ValidatedApplyResult::Conflict { reason },
    }
}

fn apply_typed_updates_inner<'a>(
    updates: &[Update],
    before_doc: &Node<'a>,
    before_id_list: &IdList,
    opts: &ApplyOptions<'_>,
) -> std::result::Result<(Node<'a>, IdList), String> {
    if before_id_list.len() != before_doc.content().size() {
        return Err(format!(
            "IdList length {} does not match document size {}",
            before_id_list.len(),
            before_doc.content().size()
        ));
    }

    if updates.is_empty() {
        return Ok((before_doc.clone(), before_id_list.clone()));
    }

    let mut id_list = before_id_list.clone();
    let mut tr = Transform::new(before_doc.clone());
    let mut seen_ids = LazyObjectIds::new(before_doc);

    for update in updates {
        apply_one(update, &mut tr, &mut id_list, opts, &mut seen_ids)
            .map_err(|err| err.to_string())?;
        if id_list.len() != tr.doc().content().size() {
            return Err("IdList does not match the doc's length after update".to_owned());
        }
    }

    let after_doc = tr.doc().clone();
    if tr.doc_changed() {
        after_doc.check().map_err(|err| err.to_string())?;
        if let Some(schemas) = opts.attr_schemas {
            match changed_attr_error(before_doc, before_id_list, &after_doc, &id_list, schemas) {
                Ok(None) => {}
                Ok(Some(reason)) => return Err(reason),
                Err(err) => return Err(err.to_string()),
            }
        }
    }

    Ok((after_doc, id_list))
}

fn apply_one<'a>(
    update: &Update,
    tr: &mut Transform<'a>,
    ids: &mut IdList,
    opts: &ApplyOptions<'_>,
    seen_ids: &mut LazyObjectIds<'_>,
) -> Result<()> {
    for check in &update.matches {
        let from = ids
            .index_of(&check.first_id, Bias::None)
            .ok_or_else(|| Error::Other("matched content changed".into()))?;
        let to = verify_target_runs(ids, from, Some(&check.target_ids))?;
        let expected = Slice::from_json(tr.doc().schema(), &check.slice)?;
        if tr.doc().slice(from as usize, to, false)? != expected {
            return Err(Error::Other("matched content changed".into()));
        }
    }

    let schema = tr.doc().schema().clone();

    match &update.kind {
        UpdateKind::Replace {
            range,
            direction,
            kind,
            slice: slice_val,
            structure,
        } => {
            let (from, to) = find_replace_range(range, *direction, ids, tr.doc(), opts)?;
            let slice = match slice_val {
                Some(val) => Slice::from_json(&schema, val)?,
                None => Slice::empty(),
            };
            check_managed_attrs(tr.doc(), from..to, &slice, *kind, opts, seen_ids)?;
            let slice_size = slice.size();
            apply_step(
                tr,
                Step::Replace {
                    from,
                    to,
                    slice,
                    structure: *structure,
                },
            )?;
            apply_replace_range(range, from, to, slice_size, *direction, ids)
        }
        UpdateKind::ReplaceAround {
            left_range,
            right_range,
            kind,
            slice: slice_val,
            insert,
            structure,
        } => {
            let (gap_to, to) =
                find_replace_range(right_range, Direction::Backwards, ids, tr.doc(), opts)?;
            let (from, gap_from) =
                find_replace_range(left_range, Direction::Forwards, ids, tr.doc(), opts)?;
            let slice = match slice_val {
                Some(val) => Slice::from_json(&schema, val)?,
                None => Slice::empty(),
            };
            check_managed_attrs(tr.doc(), from..to, &slice, *kind, opts, seen_ids)?;
            let slice_size = slice.size();
            apply_step(
                tr,
                Step::ReplaceAround {
                    from,
                    to,
                    gap_from,
                    gap_to,
                    slice,
                    insert: *insert,
                    structure: *structure,
                },
            )?;
            apply_replace_range(
                right_range,
                gap_to,
                to,
                slice_size.saturating_sub(*insert),
                Direction::Backwards,
                ids,
            )?;
            apply_replace_range(
                left_range,
                from,
                gap_from,
                *insert,
                Direction::Forwards,
                ids,
            )
        }
        UpdateKind::ChangeMark {
            from_id,
            to_id,
            target_ids,
            mark: mark_val,
            op,
        } => {
            let (from, to) = if opts.targets == TargetsPolicy::Required || target_ids.is_some() {
                let from = ids
                    .index_of(from_id, Bias::None)
                    .ok_or_else(|| Error::Other("mark target not found".into()))?;
                let to = verify_target_runs(ids, from, target_ids.as_deref())?;
                (from as usize, to)
            } else {
                let from = ids.cursor_index(Some(from_id), Bind::Right)?;
                let to = ids.cursor_index(to_id.as_ref(), Bind::Right)?;
                (from, to)
            };
            if from < to {
                let mark = Mark::from_json(&schema, mark_val)?;
                apply_step(
                    tr,
                    Step::Mark {
                        op: *op,
                        from,
                        to,
                        mark,
                    },
                )?;
            }
            Ok(())
        }
        UpdateKind::ChangeNodeMark {
            element_id,
            mark: mark_val,
            op,
        } => {
            let pos = ids
                .index_of(element_id, Bias::None)
                .ok_or_else(|| Error::Other("node mark target not found".into()))?
                as usize;
            let mark = Mark::from_json(&schema, mark_val)?;
            apply_step(tr, Step::NodeMark { op: *op, pos, mark })
        }
        UpdateKind::NodeAttr {
            element_id,
            attr,
            expected,
            value,
        } => {
            let pos = ids
                .index_of(element_id, Bias::None)
                .ok_or_else(|| Error::Other("nodeAttr target not found".into()))?
                as usize;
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
            match expected {
                ExpectedAttr::Expect(expected_val) => {
                    if current.as_ref() != expected_val.as_ref() {
                        return Err(Error::Other(format!("attribute changed: {attr}")));
                    }
                }
                ExpectedAttr::Omitted if opts.targets == TargetsPolicy::Required => {
                    return Err(Error::Other(
                        "nodeAttr update requires expected original value".into(),
                    ));
                }
                ExpectedAttr::Omitted => {}
            }
            apply_step(
                tr,
                Step::Attr {
                    pos,
                    attr: attr.clone(),
                    value: value.clone(),
                },
            )
        }
        UpdateKind::DocAttr { attr, value } => {
            assert_declared_attr(tr.doc(), attr)?;
            if let Some(xml_opts) = opts.xml_opts
                && xml_opts.is_managed(tr.doc().node_type().name(), attr)
            {
                return Err(Error::Other(format!(
                    "Cannot change managed attribute {attr}"
                )));
            }
            apply_step(
                tr,
                Step::DocAttr {
                    attr: attr.clone(),
                    value: value.clone(),
                },
            )
        }
    }
}
