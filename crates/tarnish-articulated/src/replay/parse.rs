//! Typed update AST parsed once at the JSON boundary.

use tarnish::transform::MarkOp;
use tarnish::{Error, Result, Value};

use super::{Direction, ReplaceKind};
use crate::id_list::{self, ElementId};

/// A contiguous run of articulated element IDs verified during replay.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct TargetRun {
    pub bunch_id: String,
    pub counter: u64,
    pub count: usize,
}

impl TargetRun {
    pub(crate) fn from_json(val: &Value) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Type("targetIds entry must be an object".into()))?;
        let bunch_id = obj
            .get("bunchId")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Type("targetIds entry missing bunchId".into()))?
            .to_owned();
        let counter_val = obj
            .get("counter")
            .ok_or_else(|| Error::Type("targetIds entry missing counter".into()))?;
        let counter = id_list::value_to_u64(counter_val, "targetIds.counter")?;
        let count_val = obj
            .get("count")
            .ok_or_else(|| Error::Type("targetIds entry missing count".into()))?;
        let count = id_list::value_to_usize(count_val, "targetIds.count")?;
        if count == 0 {
            return Err(Error::Range("targetIds.count must be positive".into()));
        }
        Ok(Self {
            bunch_id,
            counter,
            count,
        })
    }
}

pub(crate) fn parse_target_runs(val: Option<&Value>) -> Result<Option<Vec<TargetRun>>> {
    let Some(val) = val else {
        return Ok(None);
    };
    let arr = val
        .as_array()
        .ok_or_else(|| Error::Type("targetIds must be an array".into()))?;
    let mut runs = Vec::with_capacity(arr.len());
    for entry in arr {
        runs.push(TargetRun::from_json(entry)?);
    }
    Ok(Some(runs))
}

fn validate_slice_json(val: &Value, label: &str) -> Result<Value> {
    let obj = val
        .as_object()
        .ok_or_else(|| Error::Type(format!("{label} must be an object")))?;
    let Some(content) = obj.get("content") else {
        return Err(Error::Type(format!("{label}.content must be an array")));
    };
    if !content.is_array() {
        return Err(Error::Type(format!("{label}.content must be an array")));
    }
    if let Some(open_start) = obj.get("openStart") {
        let _ = id_list::value_to_usize(open_start, "slice.openStart")?;
    }
    if let Some(open_end) = obj.get("openEnd") {
        let _ = id_list::value_to_usize(open_end, "slice.openEnd")?;
    }
    Ok(val.clone())
}

fn validate_mark_json(val: &Value, label: &str) -> Result<Value> {
    let obj = val
        .as_object()
        .ok_or_else(|| Error::Type(format!("{label} must be an object")))?;
    if !obj.get("type").is_some_and(Value::is_string) {
        return Err(Error::Type(format!("{label}.type must be a string")));
    }
    if let Some(attrs) = obj.get("attrs")
        && !attrs.is_object()
    {
        return Err(Error::Type(format!("{label}.attrs must be an object")));
    }
    Ok(val.clone())
}

fn parse_optional_structure(obj: &tarnish::json::Map, label: &str) -> Result<bool> {
    match obj.get("structure") {
        None => Ok(false),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| Error::Type(format!("{label}.structure must be a boolean"))),
    }
}

/// A matched-slice precondition attached to an update batch.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct MatchCheck {
    pub first_id: ElementId,
    pub target_ids: Vec<TargetRun>,
    pub slice: Value,
}

impl MatchCheck {
    pub(crate) fn from_json(val: &Value) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Type("match entry must be an object".into()))?;
        let target_ids = parse_target_runs(obj.get("ids"))?
            .ok_or_else(|| Error::Type("match entry missing ids".into()))?;
        let first = target_ids
            .first()
            .ok_or_else(|| Error::Range("match entry ids must be non-empty".into()))?;
        let first_id = ElementId::new(first.bunch_id.clone(), first.counter);
        let slice_val = obj
            .get("slice")
            .ok_or_else(|| Error::Type("match entry missing slice".into()))?;
        let slice = validate_slice_json(slice_val, "match.slice")?;
        Ok(Self {
            first_id,
            target_ids,
            slice,
        })
    }
}

/// Closed typed representation of a `replace` or `replaceAround` leg range.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum ReplaceRange {
    Empty {
        anchor_id: Option<ElementId>,
    },
    Insert {
        anchor_id: Option<ElementId>,
        new_id: ElementId,
    },
    Delete {
        anchor_id: ElementId,
        head_incl_id: ElementId,
        target_ids: Option<Vec<TargetRun>>,
        expected: Option<Value>,
    },
    Replace {
        anchor_id: ElementId,
        head_incl_id: ElementId,
        new_id: ElementId,
        target_ids: Option<Vec<TargetRun>>,
        expected: Option<Value>,
    },
}

impl ReplaceRange {
    pub(crate) fn from_json(val: &Value) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Type("range must be an object".into()))?;
        let kind = obj
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Type("range missing type".into()))?;
        match kind {
            "empty" => {
                let anchor_id = match obj.get("anchorId") {
                    Some(Value::Null) => None,
                    Some(v) => Some(ElementId::from_json(v)?),
                    None => return Err(Error::Type("empty range missing anchorId".into())),
                };
                Ok(Self::Empty { anchor_id })
            }
            "insert" => {
                let anchor_id = match obj.get("anchorId") {
                    Some(Value::Null) => None,
                    Some(v) => Some(ElementId::from_json(v)?),
                    None => return Err(Error::Type("insert range missing anchorId".into())),
                };
                let new_id = ElementId::from_json(
                    obj.get("newId")
                        .ok_or_else(|| Error::Type("insert range missing newId".into()))?,
                )?;
                Ok(Self::Insert { anchor_id, new_id })
            }
            "delete" => {
                let anchor_id = ElementId::from_json(
                    obj.get("anchorId")
                        .ok_or_else(|| Error::Type("delete range missing anchorId".into()))?,
                )?;
                let head_incl_id = ElementId::from_json(
                    obj.get("headInclId")
                        .ok_or_else(|| Error::Type("delete range missing headInclId".into()))?,
                )?;
                let target_ids = parse_target_runs(obj.get("targetIds"))?;
                let expected = match obj.get("expected") {
                    None => None,
                    Some(v) => Some(validate_slice_json(v, "delete range expected")?),
                };
                Ok(Self::Delete {
                    anchor_id,
                    head_incl_id,
                    target_ids,
                    expected,
                })
            }
            "replace" => {
                let anchor_id = ElementId::from_json(
                    obj.get("anchorId")
                        .ok_or_else(|| Error::Type("replace range missing anchorId".into()))?,
                )?;
                let head_incl_id = ElementId::from_json(
                    obj.get("headInclId")
                        .ok_or_else(|| Error::Type("replace range missing headInclId".into()))?,
                )?;
                let new_id = ElementId::from_json(
                    obj.get("newId")
                        .ok_or_else(|| Error::Type("replace range missing newId".into()))?,
                )?;
                let target_ids = parse_target_runs(obj.get("targetIds"))?;
                let expected = match obj.get("expected") {
                    None => None,
                    Some(v) => Some(validate_slice_json(v, "replace range expected")?),
                };
                Ok(Self::Replace {
                    anchor_id,
                    head_incl_id,
                    new_id,
                    target_ids,
                    expected,
                })
            }
            other => Err(Error::Type(format!("unknown range type: {other}"))),
        }
    }

    #[must_use]
    pub(crate) fn has_targets(&self) -> bool {
        match self {
            Self::Empty { .. } | Self::Insert { .. } => true,
            Self::Delete {
                target_ids,
                expected,
                ..
            }
            | Self::Replace {
                target_ids,
                expected,
                ..
            } => target_ids.as_ref().is_some_and(|runs| !runs.is_empty()) && expected.is_some(),
        }
    }

    #[must_use]
    pub(crate) fn target_count(&self) -> usize {
        match self {
            Self::Empty { .. } | Self::Insert { .. } => 0,
            Self::Delete { target_ids, .. } | Self::Replace { target_ids, .. } => {
                target_ids.as_deref().map_or(0, |runs| {
                    runs.iter()
                        .map(|r| r.count)
                        .fold(0usize, usize::saturating_add)
                })
            }
        }
    }
}

/// Optimistic-concurrency expectation for a `nodeAttr` update:
/// - `Omitted`: `"expected"` was not provided.
/// - `Expect(None)`: `"expected": {}` (expects the attribute to be unset / `undefined`).
/// - `Expect(Some(val))`: `"expected": { "value": val }` (expects the attribute to equal `val`,
///   including `null`).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum ExpectedAttr {
    Omitted,
    Expect(Option<Value>),
}

/// Closed typed representation of a single articulated update operation.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum UpdateKind {
    Replace {
        range: ReplaceRange,
        direction: Direction,
        kind: ReplaceKind,
        slice: Option<Value>,
        structure: bool,
    },
    ReplaceAround {
        left_range: ReplaceRange,
        right_range: ReplaceRange,
        kind: ReplaceKind,
        slice: Option<Value>,
        insert: usize,
        structure: bool,
    },
    ChangeMark {
        from_id: ElementId,
        to_id: Option<ElementId>,
        target_ids: Option<Vec<TargetRun>>,
        mark: Value,
        op: MarkOp,
    },
    ChangeNodeMark {
        element_id: ElementId,
        mark: Value,
        op: MarkOp,
    },
    NodeAttr {
        element_id: ElementId,
        attr: String,
        expected: ExpectedAttr,
        value: Option<Value>,
    },
    DocAttr {
        attr: String,
        value: Option<Value>,
    },
}

/// A parsed articulated update ready for atomic replay.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Update {
    pub matches: Vec<MatchCheck>,
    pub kind: UpdateKind,
}

impl Update {
    /// Parse a single articulated update JSON object into a typed [`Update`].
    pub fn from_json(val: &Value) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Type("update must be an object".into()))?;

        let mut matches = Vec::new();
        if let Some(match_val) = obj.get("matches") {
            let arr = match_val
                .as_array()
                .ok_or_else(|| Error::Type("update.matches must be an array".into()))?;
            matches.reserve(arr.len());
            for entry in arr {
                matches.push(MatchCheck::from_json(entry)?);
            }
        }

        let kind_str = obj
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Type("update missing type".into()))?;

        let kind = match kind_str {
            "replace" => {
                let range_val = obj
                    .get("range")
                    .ok_or_else(|| Error::Type("replace update missing range".into()))?;
                let range = ReplaceRange::from_json(range_val)?;
                if matches!(range, ReplaceRange::Empty { .. }) {
                    return Err(Error::Type("replace.range.type cannot be \"empty\"".into()));
                }
                let (direction, replace_kind) = match obj.get("intent") {
                    None => (Direction::Forwards, ReplaceKind::Normal),
                    Some(v) => match v.as_str() {
                        Some("before") => (Direction::Backwards, ReplaceKind::Normal),
                        Some("retype") => (Direction::Forwards, ReplaceKind::Retype),
                        _ => {
                            return Err(Error::Type(
                                "replace.intent must be \"before\" or \"retype\"".into(),
                            ));
                        }
                    },
                };
                let slice = match obj.get("slice") {
                    None => None,
                    Some(v) => Some(validate_slice_json(v, "replace.slice")?),
                };
                let structure = parse_optional_structure(obj, "replace")?;
                UpdateKind::Replace {
                    range,
                    direction,
                    kind: replace_kind,
                    slice,
                    structure,
                }
            }
            "replaceAround" => {
                let left_val = obj
                    .get("leftRange")
                    .ok_or_else(|| Error::Type("replaceAround missing leftRange".into()))?;
                let right_val = obj
                    .get("rightRange")
                    .ok_or_else(|| Error::Type("replaceAround missing rightRange".into()))?;
                let left_range = ReplaceRange::from_json(left_val)?;
                let right_range = ReplaceRange::from_json(right_val)?;
                let replace_kind = match obj.get("intent") {
                    None => ReplaceKind::Normal,
                    Some(v) if v.as_str() == Some("retype") => ReplaceKind::Retype,
                    Some(_) => {
                        return Err(Error::Type(
                            "replaceAround.intent must be \"retype\"".into(),
                        ));
                    }
                };
                let slice = match obj.get("slice") {
                    None => None,
                    Some(v) => Some(validate_slice_json(v, "replaceAround.slice")?),
                };
                let insert_val = obj
                    .get("insert")
                    .ok_or_else(|| Error::Type("replaceAround missing insert".into()))?;
                let insert = id_list::value_to_usize(insert_val, "replaceAround.insert")?;
                let structure = parse_optional_structure(obj, "replaceAround")?;
                UpdateKind::ReplaceAround {
                    left_range,
                    right_range,
                    kind: replace_kind,
                    slice,
                    insert,
                    structure,
                }
            }
            "changeMark" => {
                let from_id = ElementId::from_json(
                    obj.get("fromId")
                        .ok_or_else(|| Error::Type("changeMark missing fromId".into()))?,
                )?;
                let to_id = match obj.get("toId") {
                    None => return Err(Error::Type("changeMark missing toId".into())),
                    Some(Value::Null) => None,
                    Some(v) => Some(ElementId::from_json(v)?),
                };
                let target_ids = parse_target_runs(obj.get("targetIds"))?;
                let mark_val = obj
                    .get("mark")
                    .ok_or_else(|| Error::Type("changeMark missing mark".into()))?;
                let mark = validate_mark_json(mark_val, "changeMark.mark")?;
                let op = match obj.get("action").and_then(Value::as_str) {
                    Some("add") => MarkOp::Add,
                    Some("remove") => MarkOp::Remove,
                    _ => return Err(Error::Type("changeMark invalid action".into())),
                };
                UpdateKind::ChangeMark {
                    from_id,
                    to_id,
                    target_ids,
                    mark,
                    op,
                }
            }
            "changeNodeMark" => {
                let element_id = ElementId::from_json(
                    obj.get("elementId")
                        .ok_or_else(|| Error::Type("changeNodeMark missing elementId".into()))?,
                )?;
                let mark_val = obj
                    .get("mark")
                    .ok_or_else(|| Error::Type("changeNodeMark missing mark".into()))?;
                let mark = validate_mark_json(mark_val, "changeNodeMark.mark")?;
                let op = match obj.get("action").and_then(Value::as_str) {
                    Some("add") => MarkOp::Add,
                    Some("remove") => MarkOp::Remove,
                    _ => return Err(Error::Type("changeNodeMark invalid action".into())),
                };
                UpdateKind::ChangeNodeMark {
                    element_id,
                    mark,
                    op,
                }
            }
            "nodeAttr" => {
                let element_id = ElementId::from_json(
                    obj.get("elementId")
                        .ok_or_else(|| Error::Type("nodeAttr missing elementId".into()))?,
                )?;
                let attr = obj
                    .get("attr")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Error::Type("nodeAttr missing attr".into()))?
                    .to_owned();
                let expected = match obj.get("expected") {
                    None => ExpectedAttr::Omitted,
                    Some(val) => {
                        let box_obj = val.as_object().ok_or_else(|| {
                            Error::Type("nodeAttr expected must be an object".into())
                        })?;
                        if box_obj.keys().any(|k| k.as_str() != "value") {
                            return Err(Error::Type(
                                "nodeAttr expected only allows \"value\"".into(),
                            ));
                        }
                        ExpectedAttr::Expect(box_obj.get("value").cloned())
                    }
                };
                let value = obj.get("value").cloned();
                UpdateKind::NodeAttr {
                    element_id,
                    attr,
                    expected,
                    value,
                }
            }
            "docAttr" => {
                let attr = obj
                    .get("attr")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Error::Type("docAttr missing attr".into()))?
                    .to_owned();
                let value = obj.get("value").cloned();
                UpdateKind::DocAttr { attr, value }
            }
            other => return Err(Error::Type(format!("Unknown update type: {other}"))),
        };

        Ok(Self { matches, kind })
    }

    /// Whether this update carries optimistic-concurrency target assertions, matching
    /// `articulated-ops`'s `hasUpdateTargets`.
    #[must_use]
    pub fn has_targets(&self) -> bool {
        match &self.kind {
            UpdateKind::NodeAttr { expected, .. } => matches!(expected, ExpectedAttr::Expect(_)),
            UpdateKind::ChangeMark { target_ids, .. } => {
                target_ids.as_ref().is_some_and(|runs| !runs.is_empty())
            }
            UpdateKind::Replace { range, .. } => range.has_targets(),
            UpdateKind::ReplaceAround {
                left_range,
                right_range,
                ..
            } => left_range.has_targets() && right_range.has_targets(),
            UpdateKind::ChangeNodeMark { .. } | UpdateKind::DocAttr { .. } => true,
        }
    }

    /// Estimated target-verification work (sum of match target runs and range/mark target runs),
    /// used for scheduler budgeting.
    #[must_use]
    pub fn target_work(&self) -> usize {
        let match_work: usize = self
            .matches
            .iter()
            .map(|m| {
                m.target_ids
                    .iter()
                    .map(|r| r.count)
                    .fold(0usize, usize::saturating_add)
                    .saturating_add(16)
            })
            .fold(0usize, usize::saturating_add);
        let range_work = match &self.kind {
            UpdateKind::Replace { range, .. } => range.target_count(),
            UpdateKind::ReplaceAround {
                left_range,
                right_range,
                ..
            } => left_range
                .target_count()
                .saturating_add(right_range.target_count()),
            UpdateKind::ChangeMark { target_ids, .. } => target_ids.as_deref().map_or(0, |runs| {
                runs.iter()
                    .map(|r| r.count)
                    .fold(0usize, usize::saturating_add)
            }),
            UpdateKind::ChangeNodeMark { .. }
            | UpdateKind::NodeAttr { .. }
            | UpdateKind::DocAttr { .. } => 0,
        };
        match_work.saturating_add(range_work)
    }
}
