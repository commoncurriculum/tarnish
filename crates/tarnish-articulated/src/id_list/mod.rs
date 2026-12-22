//! Full compact articulated `IdList` implementation: load, query, mutate (delete/insert),
//! and `saveCompact`, matching the `articulated` npm package's exact wire format.

mod compact_json;

use std::fmt::{self, Write as _};
use std::str::FromStr;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use tarnish::{Error, Result, Value, json};

/// Estimated output bytes per run plus fixed JSON wrapper keys for `save_compact_json_string`.
const ESTIMATED_BYTES_PER_RUN: usize = 16;
const FIXED_COMPACT_JSON_OVERHEAD: usize = 80;

/// Strict conversion from a JSON number to a non-negative `u64` integer (rejecting negatives,
/// fractional floats, NaN/Inf, and values outside `u64`).
pub(crate) fn value_to_u64(val: &Value, field: &str) -> Result<u64> {
    let float = val
        .as_f64()
        .ok_or_else(|| Error::Type(format!("{field} must be a number")))?;
    if !float.is_finite() || float < 0.0 || float.fract() != 0.0 || float >= (u64::MAX as f64) {
        return Err(Error::Range(format!(
            "{field} must be a non-negative integer"
        )));
    }
    Ok(float as u64)
}

/// Strict conversion from a JSON number to a non-negative `usize`.
pub(crate) fn value_to_usize(val: &Value, field: &str) -> Result<usize> {
    let n = value_to_u64(val, field)?;
    usize::try_from(n).map_err(|_| Error::Range(format!("{field} exceeds usize range")))
}

/// Strict conversion from a JSON number to a signed `i64` integer.
pub(crate) fn value_to_i64(val: &Value, field: &str) -> Result<i64> {
    let float = val
        .as_f64()
        .ok_or_else(|| Error::Type(format!("{field} must be a number")))?;
    if !float.is_finite()
        || float.fract() != 0.0
        || float < (i64::MIN as f64)
        || float >= (i64::MAX as f64)
    {
        return Err(Error::Range(format!("{field} must be an integer")));
    }
    Ok(float as i64)
}

/// A single character/position identifier (`{ bunchId, counter }`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ElementId {
    pub bunch_id: String,
    pub counter: u64,
}

impl ElementId {
    #[must_use]
    pub fn new(bunch_id: impl Into<String>, counter: u64) -> Self {
        Self {
            bunch_id: bunch_id.into(),
            counter,
        }
    }

    pub fn from_json(val: &Value) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Type("ElementId must be an object".into()))?;
        let bunch_id = obj
            .get("bunchId")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Type("ElementId missing bunchId".into()))?;
        let counter_val = obj
            .get("counter")
            .ok_or_else(|| Error::Type("ElementId missing counter".into()))?;
        let counter = value_to_u64(counter_val, "ElementId.counter")?;
        Ok(Self {
            bunch_id: bunch_id.to_owned(),
            counter,
        })
    }

    #[must_use]
    pub fn to_json(&self) -> Value {
        json::json!({
            "bunchId": self.bunch_id.as_str(),
            "counter": self.counter as f64
        })
    }

    #[must_use]
    pub fn format(&self) -> String {
        self.to_string()
    }

    pub fn parse(raw: &str) -> Result<Self> {
        raw.parse()
    }
}

impl fmt::Display for ElementId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.bunch_id, self.counter)
    }
}

impl FromStr for ElementId {
    type Err = Error;

    fn from_str(raw: &str) -> Result<Self> {
        let Some(colon) = raw.rfind(':') else {
            return Err(Error::Other(format!(
                "\"{raw}\" is not a block id; copy ids exactly as the document shows them"
            )));
        };
        let bunch_id = &raw[..colon];
        let digits = &raw[colon + 1..];
        if bunch_id.is_empty()
            || digits.is_empty()
            || (digits.len() > 1 && digits.starts_with('0'))
            || !digits.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(Error::Other(format!(
                "\"{raw}\" is not a block id; copy ids exactly as the document shows them"
            )));
        }
        let counter: u64 = digits.parse().map_err(|_| {
            Error::Other(format!(
                "\"{raw}\" is not a block id; copy ids exactly as the document shows them"
            ))
        })?;
        Ok(Self {
            bunch_id: bunch_id.to_owned(),
            counter,
        })
    }
}

/// Bias when looking up a potentially-deleted `ElementId` via `index_of`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Bias {
    /// Return `None` if the element is deleted or unknown.
    None,
    /// Return the index of the nearest present element to the left (or `-1`).
    Left,
    /// Return the index of the nearest present element to the right (or `len`).
    Right,
}

/// Cursor binding direction matching `articulated`'s `"left"` / `"right"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Bind {
    Left,
    Right,
}

#[derive(Clone, Copy)]
enum InsertSide {
    After,
    Before,
}

#[derive(Clone, Debug)]
struct Run {
    bunch_id: Arc<str>,
    start_counter: u64,
    count: usize,
    is_deleted: bool,
    /// Cumulative present count after this run (enables O(log R) `at(pos)`).
    present_end: usize,
}

impl Run {
    fn present_count(&self) -> usize {
        if self.is_deleted { 0 } else { self.count }
    }

    fn end_counter(&self) -> Option<u64> {
        self.start_counter.checked_add(self.count as u64)
    }
}

/// Minimum run count before building the per-bunch binary-search index.
const BUNCH_INDEX_THRESHOLD: usize = 32;

type BunchIndex = FxHashMap<Arc<str>, Vec<(u64, u64, usize)>>;

/// Decoded articulated `IdList` storing both present and deleted runs.
#[derive(Clone, Debug, Default)]
pub struct IdList {
    runs: Vec<Run>,
    len: usize,
    bunch_index: Option<BunchIndex>,
}

impl IdList {
    pub fn from_compact_json_str(raw: &str) -> Result<Self> {
        if let Some(parsed) = compact_json::parse_compact_json_fast(raw.as_bytes()) {
            return parsed;
        }
        let val = json::from_str(raw)
            .map_err(|err| Error::Other(format!("invalid articulatedState JSON: {err:?}")))?;
        Self::from_compact_value(&val)
    }

    pub fn from_compact_value(val: &Value) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Type("Not a CompactSavedIdList".into()))?;
        let bunch_ids_val = obj
            .get("bunchIds")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::Type("Not a CompactSavedIdList".into()))?;
        let signed_counts_val = obj
            .get("signedCounts")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::Type("CompactSavedIdList missing signedCounts".into()))?;
        let deltas_val = obj
            .get("startCounterDeltas")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::Type("CompactSavedIdList missing startCounterDeltas".into()))?;
        let values_val = obj
            .get("startCounterValues")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::Type("CompactSavedIdList missing startCounterValues".into()))?;

        if bunch_ids_val.len() != signed_counts_val.len() {
            return Err(Error::Range(
                "bunchIds and signedCounts length mismatch".into(),
            ));
        }

        let mut bunch_ids = Vec::with_capacity(bunch_ids_val.len());
        for item in bunch_ids_val {
            bunch_ids.push(
                item.as_str()
                    .ok_or_else(|| Error::Type("bunchId must be a string".into()))?,
            );
        }

        let mut signed_counts = Vec::with_capacity(signed_counts_val.len());
        for item in signed_counts_val {
            signed_counts.push(value_to_i64(item, "signedCount")?);
        }

        let mut deltas = Vec::with_capacity(deltas_val.len());
        for item in deltas_val {
            deltas.push(value_to_usize(item, "startCounterDelta")?);
        }

        let mut values = Vec::with_capacity(values_val.len());
        for item in values_val {
            values.push(value_to_u64(item, "startCounterValue")?);
        }

        Self::build_runs(&bunch_ids, &signed_counts, &deltas, &values)
    }

    pub(super) fn build_runs(
        bunch_ids: &[&str],
        signed_counts: &[i64],
        deltas: &[usize],
        values: &[u64],
    ) -> Result<Self> {
        if bunch_ids.len() != signed_counts.len() {
            return Err(Error::Range(
                "bunchIds and signedCounts length mismatch".into(),
            ));
        }
        if deltas.len() != values.len() {
            return Err(Error::Range(
                "startCounterDeltas and startCounterValues length mismatch".into(),
            ));
        }
        if let Some(&first_delta) = deltas.first()
            && first_delta >= bunch_ids.len()
        {
            return Err(Error::Range("startCounterDelta out of bounds".into()));
        }

        // Fast path for single-run IdLists without HashMap allocation.
        if let ([bunch_id], [signed]) = (bunch_ids, signed_counts) {
            if *signed == i64::MIN {
                return Err(Error::Range("signedCount out of range".into()));
            }
            if deltas.len() > 1 {
                return Err(Error::Range("startCounterDelta out of bounds".into()));
            }
            let count = usize::try_from(signed.unsigned_abs())
                .map_err(|_| Error::Range("run count exceeds usize range".into()))?;
            let is_deleted = *signed < 0;
            let start_counter = if deltas.first() == Some(&0) {
                values[0]
            } else {
                0
            };
            start_counter
                .checked_add(count as u64)
                .ok_or_else(|| Error::Range("IdList counter overflow".into()))?;
            if count == 0 {
                return Ok(Self::default());
            }
            let present = if is_deleted { 0 } else { count };
            return Ok(Self {
                runs: vec![Run {
                    bunch_id: Arc::from(*bunch_id),
                    start_counter,
                    count,
                    is_deleted,
                    present_end: present,
                }],
                len: present,
                bunch_index: None,
            });
        }

        let mut runs = Vec::with_capacity(bunch_ids.len());
        // Cap initial map size to avoid over-allocating when a few bunch IDs repeat across runs.
        const MAX_INITIAL_BUNCH_MAP: usize = 16;
        let mut inferred: FxHashMap<&str, u64> = FxHashMap::with_capacity_and_hasher(
            bunch_ids.len().min(MAX_INITIAL_BUNCH_MAP),
            Default::default(),
        );
        let mut exception_index: usize = 0;
        let mut next_exception: Option<usize> = deltas.first().copied();
        let mut present_pos: usize = 0;

        let mut interned: FxHashMap<&str, Arc<str>> = FxHashMap::default();
        let mut seen_intervals: BunchIndex = FxHashMap::default();

        for (index, (&bunch_id, &signed)) in bunch_ids.iter().zip(signed_counts.iter()).enumerate()
        {
            if signed == i64::MIN {
                return Err(Error::Range("signedCount out of range".into()));
            }
            let count = usize::try_from(signed.unsigned_abs())
                .map_err(|_| Error::Range("run count exceeds usize range".into()))?;
            let is_deleted = signed < 0;

            let start_counter = if next_exception == Some(index) {
                let explicit = *values
                    .get(exception_index)
                    .ok_or_else(|| Error::Range("missing startCounterValue".into()))?;
                exception_index += 1;
                next_exception = if exception_index == deltas.len() {
                    None
                } else {
                    let delta = deltas[exception_index];
                    let next = index
                        .checked_add(delta)
                        .ok_or_else(|| Error::Range("startCounterDelta overflow".into()))?;
                    if delta == 0 || next >= bunch_ids.len() {
                        return Err(Error::Range("startCounterDelta out of bounds".into()));
                    }
                    Some(next)
                };
                explicit
            } else {
                *inferred.get(bunch_id).unwrap_or(&0)
            };

            let end_counter = start_counter
                .checked_add(count as u64)
                .ok_or_else(|| Error::Range("IdList counter overflow".into()))?;
            inferred.insert(bunch_id, end_counter);

            if count > 0 {
                if !is_deleted {
                    present_pos = present_pos
                        .checked_add(count)
                        .ok_or_else(|| Error::Range("IdList length overflow".into()))?;
                }
                let bunch_arc = interned
                    .entry(bunch_id)
                    .or_insert_with(|| Arc::from(bunch_id))
                    .clone();
                let run_idx = runs.len();
                seen_intervals
                    .entry(Arc::clone(&bunch_arc))
                    .or_default()
                    .push((start_counter, end_counter, run_idx));
                runs.push(Run {
                    bunch_id: bunch_arc,
                    start_counter,
                    count,
                    is_deleted,
                    present_end: present_pos,
                });
            }
        }

        if exception_index != deltas.len() {
            return Err(Error::Range("startCounterDelta out of bounds".into()));
        }

        // Reject duplicate or overlapping ElementId intervals across present and tombstoned runs,
        // keeping the sorted map directly as `bunch_index` when above the index threshold.
        for (bunch_id, intervals) in &mut seen_intervals {
            if intervals.len() > 1 {
                intervals.sort_unstable_by_key(|&(start, _, _)| start);
                for pair in intervals.windows(2) {
                    if pair[0].1 > pair[1].0 {
                        return Err(Error::Range(format!(
                            "overlapping ElementId range in bunch \"{bunch_id}\""
                        )));
                    }
                }
            }
        }

        let bunch_index = (runs.len() > BUNCH_INDEX_THRESHOLD).then_some(seen_intervals);
        Ok(Self {
            runs,
            len: present_pos,
            bunch_index,
        })
    }

    /// Encode this `IdList` into its compact JSON representation (`CompactSavedIdList`).
    #[must_use]
    pub fn save_compact_json_string(&self) -> String {
        const MAX_INITIAL_BUNCH_MAP: usize = 16;
        let capacity = self
            .runs
            .len()
            .saturating_mul(ESTIMATED_BYTES_PER_RUN)
            .saturating_add(FIXED_COMPACT_JSON_OVERHEAD);
        let mut out = String::with_capacity(capacity);
        let mut deltas: Vec<usize> = Vec::new();
        let mut values: Vec<u64> = Vec::new();
        let mut inferred: FxHashMap<&str, u64> = FxHashMap::with_capacity_and_hasher(
            self.runs.len().min(MAX_INITIAL_BUNCH_MAP),
            Default::default(),
        );
        let mut prev_exception: usize = 0;

        out.push_str("{\"bunchIds\":[");
        for (index, run) in self.runs.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            if run
                .bunch_id
                .bytes()
                .any(|byte| byte == b'"' || byte == b'\\' || byte < 0x20)
            {
                out.push_str(&json::to_string(&Value::String(
                    run.bunch_id.as_ref().into(),
                )));
            } else {
                out.push('"');
                out.push_str(&run.bunch_id);
                out.push('"');
            }

            let expected = *inferred.get(run.bunch_id.as_ref()).unwrap_or(&0);
            if run.start_counter != expected {
                let delta = if deltas.is_empty() {
                    index
                } else {
                    index - prev_exception
                };
                deltas.push(delta);
                values.push(run.start_counter);
                prev_exception = index;
            }
            inferred.insert(
                run.bunch_id.as_ref(),
                run.start_counter.saturating_add(run.count as u64),
            );
        }

        out.push_str("],\"signedCounts\":[");
        for (index, run) in self.runs.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            let signed_count = i64::try_from(run.count).unwrap_or(i64::MAX);
            let signed_count = if run.is_deleted {
                -signed_count
            } else {
                signed_count
            };
            let _ = write!(out, "{signed_count}");
        }

        out.push_str("],\"startCounterDeltas\":[");
        for (index, delta) in deltas.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            let _ = write!(out, "{delta}");
        }

        out.push_str("],\"startCounterValues\":[");
        for (index, value) in values.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            let _ = write!(out, "{value}");
        }
        out.push_str("]}");
        out
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Total number of stored runs (both present and deleted tombstones), used for scheduler
    /// budgeting since mutations rebuild and coalesce runs.
    #[must_use]
    pub fn run_count(&self) -> usize {
        self.runs.len()
    }

    /// Returns `(bunch_id, counter)` for present position `pos`.
    pub fn at(&self, pos: usize) -> Result<(&str, u64)> {
        if pos >= self.len {
            return Err(Error::Range(format!(
                "IdList position {pos} out of bounds (len {})",
                self.len
            )));
        }
        let idx = self.runs.partition_point(|run| run.present_end <= pos);
        let run = self
            .runs
            .get(idx)
            .ok_or_else(|| Error::Range("IdList index out of bounds".into()))?;
        let run_start = run.present_end - run.count;
        let offset = (pos - run_start) as u64;
        Ok((run.bunch_id.as_ref(), run.start_counter + offset))
    }

    pub fn at_id(&self, pos: usize) -> Result<ElementId> {
        let (bunch_id, counter) = self.at(pos)?;
        Ok(ElementId::new(bunch_id, counter))
    }

    fn find_run_index(&self, id: &ElementId) -> Option<(usize, usize)> {
        self.find_run_index_parts(&id.bunch_id, id.counter)
    }

    fn find_run_index_parts(&self, bunch_id: &str, counter: u64) -> Option<(usize, usize)> {
        if let Some(index) = &self.bunch_index {
            let intervals = index.get(bunch_id)?;
            let pos = intervals.partition_point(|&(start, _, _)| start <= counter);
            let &(start, end, run_idx) = intervals.get(pos.checked_sub(1)?)?;
            if counter < end {
                let offset = usize::try_from(counter - start).ok()?;
                return Some((run_idx, offset));
            }
            return None;
        }
        for (run_idx, run) in self.runs.iter().enumerate() {
            if run.bunch_id.as_ref() == bunch_id
                && counter >= run.start_counter
                && let Some(end) = run.end_counter()
                && counter < end
            {
                let offset = usize::try_from(counter - run.start_counter).ok()?;
                return Some((run_idx, offset));
            }
        }
        None
    }

    fn has_overlap(&self, bunch_id: &str, start_counter: u64, end_counter: u64) -> bool {
        if let Some(index) = &self.bunch_index {
            let Some(intervals) = index.get(bunch_id) else {
                return false;
            };
            let pos = intervals.partition_point(|&(_, end, _)| end <= start_counter);
            return intervals
                .get(pos)
                .is_some_and(|&(start, _, _)| start < end_counter);
        }
        self.runs.iter().any(|run| {
            run.bunch_id.as_ref() == bunch_id
                && run.start_counter < end_counter
                && run.end_counter().is_some_and(|end| start_counter < end)
        })
    }

    /// Whether `id` is currently present (not deleted) in the list.
    #[must_use]
    pub fn has(&self, id: &ElementId) -> bool {
        self.find_run_index(id)
            .is_some_and(|(run_idx, _)| !self.runs[run_idx].is_deleted)
    }

    /// Index of `id` in the present elements list, matching `articulated`'s `indexOf(id, bias)`.
    #[must_use]
    pub fn index_of(&self, id: &ElementId, bias: Bias) -> Option<isize> {
        self.index_of_parts(&id.bunch_id, id.counter, bias)
    }

    /// Zero-allocation counterpart of [`Self::index_of`] taking borrowed `(bunch_id, counter)`.
    #[must_use]
    pub fn index_of_parts(&self, bunch_id: &str, counter: u64, bias: Bias) -> Option<isize> {
        let (run_idx, offset) = self.find_run_index_parts(bunch_id, counter)?;
        let run = &self.runs[run_idx];
        let run_present_start = run.present_end - run.present_count();
        if !run.is_deleted {
            return Some((run_present_start + offset) as isize);
        }
        match bias {
            Bias::None => None,
            Bias::Left => Some(run_present_start as isize - 1),
            Bias::Right => Some(run_present_start as isize),
        }
    }

    /// Cursor index matching `articulated`'s `cursorIndex(cursor, bind)`.
    pub fn cursor_index(&self, id: Option<&ElementId>, bind: Bind) -> Result<usize> {
        match (id, bind) {
            (None, Bind::Left) => Ok(0),
            (None, Bind::Right) => Ok(self.len),
            (Some(element), Bind::Left) => {
                let idx = self.index_of(element, Bias::Left).ok_or_else(|| {
                    Error::Range(format!("cursor id {element} not known in IdList"))
                })?;
                Ok((idx + 1) as usize)
            }
            (Some(element), Bind::Right) => {
                let idx = self.index_of(element, Bias::Right).ok_or_else(|| {
                    Error::Range(format!("cursor id {element} not known in IdList"))
                })?;
                Ok(idx as usize)
            }
        }
    }

    /// Cursor at present index `index`, matching `articulated`'s `cursorAt(index, bind)`.
    pub fn cursor_at(&self, index: usize, bind: Bind) -> Result<Option<ElementId>> {
        match bind {
            Bind::Left => {
                if index == 0 {
                    Ok(None)
                } else {
                    Ok(Some(self.at_id(index - 1)?))
                }
            }
            Bind::Right => {
                if index == self.len {
                    Ok(None)
                } else {
                    Ok(Some(self.at_id(index)?))
                }
            }
        }
    }

    /// Mark present positions `[from, to)` as deleted.
    pub fn delete_range(&mut self, from: usize, to: usize) -> Result<()> {
        if from > to || to > self.len {
            return Err(Error::Range(format!(
                "delete_range({from}, {to}) out of bounds (len {})",
                self.len
            )));
        }
        if from == to {
            return Ok(());
        }

        let mut merged: Vec<Run> = Vec::with_capacity(self.runs.len() + 2);
        let mut present_pos = 0usize;
        for run in self.runs.drain(..) {
            if run.is_deleted {
                push_coalesced(&mut merged, run, &mut present_pos);
                continue;
            }
            let run_start = run.present_end - run.count;
            let run_end = run.present_end;
            if run_end <= from || run_start >= to {
                push_coalesced(&mut merged, run, &mut present_pos);
                continue;
            }
            if run_start < from {
                let keep = from - run_start;
                push_coalesced(
                    &mut merged,
                    Run {
                        bunch_id: Arc::clone(&run.bunch_id),
                        start_counter: run.start_counter,
                        count: keep,
                        is_deleted: false,
                        present_end: 0,
                    },
                    &mut present_pos,
                );
            }
            let del_start = run_start.max(from);
            let del_end = run_end.min(to);
            push_coalesced(
                &mut merged,
                Run {
                    bunch_id: Arc::clone(&run.bunch_id),
                    start_counter: run.start_counter + (del_start - run_start) as u64,
                    count: del_end - del_start,
                    is_deleted: true,
                    present_end: 0,
                },
                &mut present_pos,
            );
            if run_end > to {
                let keep = run_end - to;
                push_coalesced(
                    &mut merged,
                    Run {
                        bunch_id: run.bunch_id,
                        start_counter: run.start_counter + (to - run_start) as u64,
                        count: keep,
                        is_deleted: false,
                        present_end: 0,
                    },
                    &mut present_pos,
                );
            }
        }
        self.runs = merged;
        self.len = present_pos;
        self.bunch_index = build_bunch_index(&self.runs);
        Ok(())
    }

    /// Insert `count` present ids starting at `new_id` immediately after `relative_id`
    /// (or at the start of the list if `relative_id` is `None`).
    ///
    /// Returns an error if any id in `[new_id.counter, new_id.counter + count)` already exists
    /// (present or tombstoned) in this `IdList`.
    pub fn insert_after(
        &mut self,
        relative_id: Option<&ElementId>,
        new_id: ElementId,
        count: usize,
    ) -> Result<()> {
        self.insert_relative(InsertSide::After, relative_id, new_id, count)
    }

    /// Insert `count` present ids starting at `new_id` immediately before `relative_id`
    /// (or at the end of the list if `relative_id` is `None`).
    ///
    /// Returns an error if any id in `[new_id.counter, new_id.counter + count)` already exists
    /// (present or tombstoned) in this `IdList`.
    pub fn insert_before(
        &mut self,
        relative_id: Option<&ElementId>,
        new_id: ElementId,
        count: usize,
    ) -> Result<()> {
        self.insert_relative(InsertSide::Before, relative_id, new_id, count)
    }

    fn insert_relative(
        &mut self,
        side: InsertSide,
        relative_id: Option<&ElementId>,
        new_id: ElementId,
        count: usize,
    ) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        let end_counter = new_id
            .counter
            .checked_add(count as u64)
            .ok_or_else(|| Error::Range("insert counter overflow".into()))?;
        self.len
            .checked_add(count)
            .ok_or_else(|| Error::Range("IdList length overflow".into()))?;

        // Reject duplicate ElementIds (present or tombstoned) so forged updates cannot corrupt
        // the IdList or alias an existing node to bypass changed-only AttrSchemas checks.
        if self.has_overlap(&new_id.bunch_id, new_id.counter, end_counter) {
            return Err(Error::Range(format!(
                "duplicate ElementId {new_id} already exists in IdList"
            )));
        }

        let new_run = Run {
            bunch_id: Arc::from(new_id.bunch_id),
            start_counter: new_id.counter,
            count,
            is_deleted: false,
            present_end: 0,
        };
        let Some(relative) = relative_id else {
            match side {
                InsertSide::After => self.runs.insert(0, new_run),
                InsertSide::Before => self.runs.push(new_run),
            }
            self.rebuild_index();
            return Ok(());
        };
        if let Some((index, offset)) = self.find_run_index(relative) {
            match side {
                InsertSide::After => {
                    let run = &self.runs[index];
                    if offset + 1 == run.count {
                        self.runs.insert(index + 1, new_run);
                    } else {
                        let right_count = run.count - (offset + 1);
                        let right = Run {
                            bunch_id: Arc::clone(&run.bunch_id),
                            start_counter: run.start_counter + (offset + 1) as u64,
                            count: right_count,
                            is_deleted: run.is_deleted,
                            present_end: 0,
                        };
                        self.runs[index].count = offset + 1;
                        self.runs.insert(index + 1, right);
                        self.runs.insert(index + 1, new_run);
                    }
                }
                InsertSide::Before => {
                    if offset == 0 {
                        self.runs.insert(index, new_run);
                    } else {
                        let run = &self.runs[index];
                        let right_count = run.count - offset;
                        let right = Run {
                            bunch_id: Arc::clone(&run.bunch_id),
                            start_counter: run.start_counter + offset as u64,
                            count: right_count,
                            is_deleted: run.is_deleted,
                            present_end: 0,
                        };
                        self.runs[index].count = offset;
                        self.runs.insert(index + 1, right);
                        self.runs.insert(index + 1, new_run);
                    }
                }
            }
            self.rebuild_index();
            return Ok(());
        }
        let op = match side {
            InsertSide::After => "insert_after",
            InsertSide::Before => "insert_before",
        };
        Err(Error::Range(format!(
            "{op} anchor {relative} not found in IdList"
        )))
    }

    fn rebuild_index(&mut self) {
        let mut merged: Vec<Run> = Vec::with_capacity(self.runs.len());
        let mut present_pos = 0usize;
        for run in self.runs.drain(..) {
            push_coalesced(&mut merged, run, &mut present_pos);
        }
        self.runs = merged;
        self.len = present_pos;
        self.bunch_index = build_bunch_index(&self.runs);
    }
}

fn build_bunch_index(runs: &[Run]) -> Option<BunchIndex> {
    if runs.len() <= BUNCH_INDEX_THRESHOLD {
        return None;
    }
    let mut map: BunchIndex = FxHashMap::default();
    for (run_idx, run) in runs.iter().enumerate() {
        if let Some(end) = run.end_counter() {
            map.entry(Arc::clone(&run.bunch_id)).or_default().push((
                run.start_counter,
                end,
                run_idx,
            ));
        }
    }
    for intervals in map.values_mut() {
        intervals.sort_unstable_by_key(|&(start, _, _)| start);
    }
    Some(map)
}

fn push_coalesced(merged: &mut Vec<Run>, mut run: Run, present_pos: &mut usize) {
    if run.count == 0 {
        return;
    }
    if let Some(last) = merged.last_mut()
        && last.bunch_id == run.bunch_id
        && last.is_deleted == run.is_deleted
        && last.end_counter() == Some(run.start_counter)
        && let Some(new_count) = last.count.checked_add(run.count)
    {
        last.count = new_count;
        if !run.is_deleted {
            *present_pos += run.count;
            last.present_end = *present_pos;
        }
        return;
    }
    if !run.is_deleted {
        *present_pos += run.count;
    }
    run.present_end = *present_pos;
    merged.push(run);
}

/// Generates fresh `ElementId`s with a unique bunch prefix per session.
#[derive(Clone, Debug)]
pub struct ElementIdGenerator {
    prefix: String,
    bunch_counter: u64,
}

impl ElementIdGenerator {
    #[must_use]
    pub fn new(prefix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
            bunch_counter: 0,
        }
    }

    pub fn next_id(&mut self) -> ElementId {
        let bunch_id = format!("{}.{}", self.prefix, self.bunch_counter);
        self.bunch_counter += 1;
        ElementId::new(bunch_id, 0)
    }

    #[must_use]
    pub fn emitted_count(&self) -> u64 {
        self.bunch_counter
    }

    #[must_use]
    pub fn owns_bunch(&self, bunch_id: &str) -> bool {
        if self.bunch_counter == 0 {
            return false;
        }
        bunch_id
            .strip_prefix(self.prefix.as_str())
            .and_then(|rest| rest.strip_prefix('.'))
            .filter(|num| {
                !num.is_empty()
                    && num.bytes().all(|b| b.is_ascii_digit())
                    && (num.len() == 1 || !num.starts_with('0'))
            })
            .and_then(|num| num.parse::<u64>().ok())
            .is_some_and(|n| n < self.bunch_counter)
    }
}

#[cfg(test)]
mod tests {
    use super::{Bias, Bind, ElementId, IdList};

    #[test]
    fn round_trips_delete_insert_and_save_compact() {
        let initial = r#"{"bunchIds":["base.0"],"signedCounts":[58],"startCounterDeltas":[],"startCounterValues":[]}"#;
        let mut ids = IdList::from_compact_json_str(initial).expect("parses valid initial state");
        assert_eq!(ids.len(), 58);
        assert_eq!(ids.at(0).expect("pos 0"), ("base.0", 0));
        assert_eq!(ids.at(57).expect("pos 57"), ("base.0", 57));

        let head = ids.at_id(35).expect("pos 35");
        ids.delete_range(27, 36).expect("deletes range");
        assert_eq!(ids.len(), 49);
        ids.insert_after(Some(&head), ElementId::new("edit.0", 0), 10)
            .expect("inserts after deleted head");
        assert_eq!(ids.len(), 59);

        let saved = ids.save_compact_json_string();
        let reloaded = IdList::from_compact_json_str(&saved).expect("reloads saved state");
        assert_eq!(reloaded.len(), 59);
        assert_eq!(reloaded.at(26).expect("pos 26"), ("base.0", 26));
        assert_eq!(reloaded.at(27).expect("pos 27"), ("edit.0", 0));
        assert_eq!(reloaded.at(36).expect("pos 36"), ("edit.0", 9));
        assert_eq!(reloaded.at(37).expect("pos 37"), ("base.0", 36));
    }

    #[test]
    fn rejects_malformed_json_and_overflows() {
        for bad in [
            r#"{"bunchIds":["a"],"signedCounts":[1],"startCounterDeltas":[],"startCounterValues":[]} trailing"#,
            r#"{"bunchIds":["a",],"signedCounts":[1],"startCounterDeltas":[],"startCounterValues":[]}"#,
            r#"{"bunchIds":["a" "b"],"signedCounts":[1,1],"startCounterDeltas":[],"startCounterValues":[]}"#,
            r#"{"bunchIds":["a"],"signedCounts":[01],"startCounterDeltas":[],"startCounterValues":[]}"#,
            "{\"bunchIds\":[\"a\x01\"],\"signedCounts\":[1],\"startCounterDeltas\":[],\"startCounterValues\":[]}",
            r#"{"bunchIds":["a"],"signedCounts":[10],"startCounterDeltas":[0],"startCounterValues":[18446744073709551615]}"#,
            r#"{"bunchIds":["a","b"],"signedCounts":[1,1],"startCounterDeltas":[0,18446744073709551615],"startCounterValues":[0,0]}"#,
        ] {
            assert!(
                IdList::from_compact_json_str(bad).is_err(),
                "expected error for malformed input: {bad}"
            );
        }
    }

    #[test]
    fn handles_tombstone_biases_and_insert_before() {
        let initial = r#"{"bunchIds":["b"],"signedCounts":[5],"startCounterDeltas":[],"startCounterValues":[]}"#;
        let mut ids = IdList::from_compact_json_str(initial).expect("parses");
        ids.delete_range(1, 4).expect("deletes middle");
        let deleted = ElementId::new("b", 2);
        assert_eq!(ids.index_of(&deleted, Bias::None), None);
        assert_eq!(ids.index_of(&deleted, Bias::Left), Some(0));
        assert_eq!(ids.index_of(&deleted, Bias::Right), Some(1));
        assert_eq!(
            ids.cursor_index(Some(&deleted), Bind::Left).expect("left"),
            1
        );
        assert_eq!(
            ids.cursor_index(Some(&deleted), Bind::Right)
                .expect("right"),
            1
        );

        ids.insert_before(Some(&ElementId::new("b", 4)), ElementId::new("ins", 0), 2)
            .expect("insert_before");
        assert_eq!(ids.len(), 4);
        assert_eq!(ids.at(1).expect("pos 1"), ("ins", 0));
        assert_eq!(ids.at(2).expect("pos 2"), ("ins", 1));
        assert_eq!(ids.at(3).expect("pos 3"), ("b", 4));
    }

    #[test]
    fn parses_and_displays_element_id() {
        let id: ElementId = "bunch.0:42".parse().expect("valid");
        assert_eq!(id.to_string(), "bunch.0:42");
        assert!("no-colon".parse::<ElementId>().is_err());
        assert!(":1".parse::<ElementId>().is_err());
        assert!("a:01".parse::<ElementId>().is_err());
        assert!("a:-1".parse::<ElementId>().is_err());
    }
}
