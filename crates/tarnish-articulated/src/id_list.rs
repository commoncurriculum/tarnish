//! Full compact articulated `IdList` implementation: load, query, mutate (delete/insert),
//! and `saveCompact`, matching the `articulated` npm package's exact wire format.

use std::collections::HashMap;

use tarnish::{Error, Result, Value, json};

/// A single character/position identifier (`{ bunchId, counter }`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ElementId {
    pub bunch_id: String,
    pub counter: u64,
}

impl ElementId {
    pub fn new(bunch_id: impl Into<String>, counter: u64) -> Self {
        ElementId {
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
        let counter =
            obj.get("counter")
                .and_then(Value::as_f64)
                .ok_or_else(|| Error::Type("ElementId missing counter".into()))? as u64;
        Ok(ElementId {
            bunch_id: bunch_id.to_owned(),
            counter,
        })
    }

    pub fn to_json(&self) -> Value {
        json::json!({
            "bunchId": self.bunch_id.as_str(),
            "counter": self.counter as i64
        })
    }

    pub fn format(&self) -> String {
        format!("{}:{}", self.bunch_id, self.counter)
    }

    pub fn parse(raw: &str) -> Result<Self> {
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
        Ok(ElementId {
            bunch_id: bunch_id.to_owned(),
            counter,
        })
    }
}

/// Bias when looking up a potentially-deleted `ElementId` via `index_of`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bias {
    /// Return `None` if the element is deleted or unknown.
    None,
    /// Return the index of the nearest present element to the left (or `-1` -> `None`).
    Left,
    /// Return the index of the nearest present element to the right (or `len`).
    Right,
}

/// Cursor binding direction matching `articulated`'s `"left"` / `"right"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bind {
    Left,
    Right,
}

#[derive(Clone, Debug)]
struct Run {
    bunch_id: String,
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

    fn contains(&self, id: &ElementId) -> Option<usize> {
        if self.bunch_id == id.bunch_id
            && id.counter >= self.start_counter
            && id.counter < self.start_counter + self.count as u64
        {
            Some((id.counter - self.start_counter) as usize)
        } else {
            None
        }
    }
}

/// Decoded articulated `IdList` storing both present and deleted runs.
#[derive(Clone, Debug)]
pub struct IdList {
    runs: Vec<Run>,
    len: usize,
}

impl IdList {
    pub fn from_compact_json_str(raw: &str) -> Result<Self> {
        if let Some(parsed) = parse_compact_json_fast(raw.as_bytes()) {
            return parsed;
        }
        let val = json::from_str(raw)
            .map_err(|_| Error::Other("invalid articulatedState JSON".into()))?;
        Self::from_compact_value(&val)
    }

    pub fn from_compact_value(val: &Value) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Type("Not a CompactSavedIdList".into()))?;
        let bunch_ids = obj
            .get("bunchIds")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::Type("Not a CompactSavedIdList".into()))?;
        let signed_counts = obj
            .get("signedCounts")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::Type("CompactSavedIdList missing signedCounts".into()))?;
        let deltas = obj
            .get("startCounterDeltas")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::Type("CompactSavedIdList missing startCounterDeltas".into()))?;
        let values = obj
            .get("startCounterValues")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::Type("CompactSavedIdList missing startCounterValues".into()))?;

        if bunch_ids.len() != signed_counts.len() {
            return Err(Error::Range(
                "bunchIds and signedCounts length mismatch".into(),
            ));
        }

        let mut runs = Vec::with_capacity(bunch_ids.len());
        let mut inferred: HashMap<&str, u64> = HashMap::new();
        let mut exc_i: usize = 0;
        let mut next_exc: Option<usize> =
            deltas.first().and_then(Value::as_f64).map(|n| n as usize);
        let mut present_pos: usize = 0;

        for i in 0..bunch_ids.len() {
            let bunch_id = bunch_ids[i]
                .as_str()
                .ok_or_else(|| Error::Type("bunchId must be a string".into()))?;
            let signed = signed_counts[i]
                .as_f64()
                .ok_or_else(|| Error::Type("signedCount must be a number".into()))?
                as i64;
            let count = signed.unsigned_abs() as usize;
            let is_deleted = signed < 0;

            let start_counter = if next_exc == Some(i) {
                let sc = values
                    .get(exc_i)
                    .and_then(Value::as_f64)
                    .ok_or_else(|| Error::Range("missing startCounterValue".into()))?
                    as u64;
                exc_i += 1;
                if exc_i == deltas.len() {
                    next_exc = None;
                } else {
                    let delta = deltas[exc_i].as_f64().unwrap_or(0.0) as usize;
                    next_exc = Some(i + delta);
                }
                sc
            } else {
                *inferred.get(bunch_id).unwrap_or(&0)
            };

            inferred.insert(bunch_id, start_counter + count as u64);

            if count > 0 {
                if !is_deleted {
                    present_pos += count;
                }
                runs.push(Run {
                    bunch_id: bunch_id.to_owned(),
                    start_counter,
                    count,
                    is_deleted,
                    present_end: present_pos,
                });
            }
        }

        Ok(IdList {
            runs,
            len: present_pos,
        })
    }

    /// Encode back to `CompactSavedIdList` JSON value (exact inverse of `from_compact_value`).
    pub fn save_compact(&self) -> Value {
        let mut bunch_ids: Vec<Value> = Vec::with_capacity(self.runs.len());
        let mut signed_counts: Vec<Value> = Vec::with_capacity(self.runs.len());
        let mut deltas: Vec<Value> = Vec::new();
        let mut values: Vec<Value> = Vec::new();
        let mut inferred: HashMap<&str, u64> = HashMap::new();
        let mut prev_exc: usize = 0;

        for (i, run) in self.runs.iter().enumerate() {
            bunch_ids.push(Value::String(run.bunch_id.as_str().into()));
            let sc = if run.is_deleted {
                -(run.count as i64)
            } else {
                run.count as i64
            };
            signed_counts.push(Value::Number(sc.into()));

            let expected = *inferred.get(run.bunch_id.as_str()).unwrap_or(&0);
            if run.start_counter != expected {
                let delta = if deltas.is_empty() { i } else { i - prev_exc };
                deltas.push(Value::Number((delta as i64).into()));
                values.push(Value::Number((run.start_counter as i64).into()));
                prev_exc = i;
            }
            inferred.insert(run.bunch_id.as_str(), run.start_counter + run.count as u64);
        }

        json::json!({
            "bunchIds": bunch_ids,
            "signedCounts": signed_counts,
            "startCounterDeltas": deltas,
            "startCounterValues": values
        })
    }

    pub fn save_compact_json_string(&self) -> String {
        use std::fmt::Write as _;

        let mut out = String::with_capacity(self.runs.len() * 16 + 80);
        let mut deltas: Vec<usize> = Vec::new();
        let mut values: Vec<u64> = Vec::new();
        let mut inferred: HashMap<&str, u64> = HashMap::new();
        let mut prev_exc: usize = 0;

        out.push_str("{\"bunchIds\":[");
        for (i, run) in self.runs.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            if run
                .bunch_id
                .bytes()
                .any(|b| b == b'"' || b == b'\\' || b < 0x20)
            {
                out.push_str(&json::to_string(&Value::String(
                    run.bunch_id.as_str().into(),
                )));
            } else {
                out.push('"');
                out.push_str(&run.bunch_id);
                out.push('"');
            }

            let expected = *inferred.get(run.bunch_id.as_str()).unwrap_or(&0);
            if run.start_counter != expected {
                let delta = if deltas.is_empty() { i } else { i - prev_exc };
                deltas.push(delta);
                values.push(run.start_counter);
                prev_exc = i;
            }
            inferred.insert(run.bunch_id.as_str(), run.start_counter + run.count as u64);
        }

        out.push_str("],\"signedCounts\":[");
        for (i, run) in self.runs.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let sc = if run.is_deleted {
                -(run.count as i64)
            } else {
                run.count as i64
            };
            let _ = write!(out, "{sc}");
        }

        out.push_str("],\"startCounterDeltas\":[");
        for (i, d) in deltas.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "{d}");
        }

        out.push_str("],\"startCounterValues\":[");
        for (i, v) in values.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "{v}");
        }
        out.push_str("]}");
        out
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns `(bunch_id, counter)` for present position `pos`.
    pub fn at(&self, pos: usize) -> Result<(&str, u64)> {
        if pos >= self.len {
            return Err(Error::Range(format!(
                "IdList position {pos} out of bounds (len {})",
                self.len
            )));
        }
        let idx = self.runs.partition_point(|r| r.present_end <= pos);
        let run = &self.runs[idx];
        let run_start = run.present_end - run.count;
        let offset = (pos - run_start) as u64;
        Ok((run.bunch_id.as_str(), run.start_counter + offset))
    }

    pub fn at_id(&self, pos: usize) -> Result<ElementId> {
        let (b, c) = self.at(pos)?;
        Ok(ElementId::new(b, c))
    }

    /// Whether `id` is currently present (not deleted) in the list.
    pub fn has(&self, id: &ElementId) -> bool {
        self.runs
            .iter()
            .any(|r| !r.is_deleted && r.contains(id).is_some())
    }

    /// Index of `id` in the present elements list, matching `articulated`'s `indexOf(id, bias)`.
    pub fn index_of(&self, id: &ElementId, bias: Bias) -> Option<isize> {
        for run in &self.runs {
            if let Some(off) = run.contains(id) {
                let run_present_start = run.present_end - run.present_count();
                if !run.is_deleted {
                    return Some((run_present_start + off) as isize);
                }
                return match bias {
                    Bias::None => None,
                    Bias::Left => Some(run_present_start as isize - 1),
                    Bias::Right => Some(run_present_start as isize),
                };
            }
        }
        None
    }

    /// Cursor index matching `articulated`'s `cursorIndex(cursor, bind)`.
    pub fn cursor_index(&self, id: Option<&ElementId>, bind: Bind) -> Result<usize> {
        match (id, bind) {
            (None, Bind::Left) => Ok(0),
            (None, Bind::Right) => Ok(self.len),
            (Some(el), Bind::Left) => {
                // Immediately after `el`: indexOf(el, "left") + 1
                let idx = self.index_of(el, Bias::Left).ok_or_else(|| {
                    Error::Range(format!("cursor id {} not known in IdList", el.format()))
                })?;
                Ok((idx + 1) as usize)
            }
            (Some(el), Bind::Right) => {
                // Immediately before `el`: indexOf(el, "right")
                let idx = self.index_of(el, Bias::Right).ok_or_else(|| {
                    Error::Range(format!("cursor id {} not known in IdList", el.format()))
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

        let mut next_runs = Vec::with_capacity(self.runs.len() + 2);
        for run in self.runs.drain(..) {
            if run.is_deleted {
                next_runs.push(run);
                continue;
            }
            let r_start = run.present_end - run.count;
            let r_end = run.present_end;
            if r_end <= from || r_start >= to {
                next_runs.push(run);
                continue;
            }
            // Prefix kept before `from`
            if r_start < from {
                let keep = from - r_start;
                next_runs.push(Run {
                    bunch_id: run.bunch_id.clone(),
                    start_counter: run.start_counter,
                    count: keep,
                    is_deleted: false,
                    present_end: 0,
                });
            }
            // Middle deleted `[del_start, del_end)`
            let del_start = r_start.max(from);
            let del_end = r_end.min(to);
            next_runs.push(Run {
                bunch_id: run.bunch_id.clone(),
                start_counter: run.start_counter + (del_start - r_start) as u64,
                count: del_end - del_start,
                is_deleted: true,
                present_end: 0,
            });
            // Suffix kept after `to`
            if r_end > to {
                let keep = r_end - to;
                next_runs.push(Run {
                    bunch_id: run.bunch_id,
                    start_counter: run.start_counter + (to - r_start) as u64,
                    count: keep,
                    is_deleted: false,
                    present_end: 0,
                });
            }
        }
        self.runs = next_runs;
        self.rebuild_index();
        Ok(())
    }

    /// Insert `count` present ids starting at `new_id` immediately after `relative_id`
    /// (or at the start of the list if `relative_id` is `None`).
    pub fn insert_after(
        &mut self,
        relative_id: Option<&ElementId>,
        new_id: ElementId,
        count: usize,
    ) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        let new_run = Run {
            bunch_id: new_id.bunch_id,
            start_counter: new_id.counter,
            count,
            is_deleted: false,
            present_end: 0,
        };
        let Some(rel) = relative_id else {
            self.runs.insert(0, new_run);
            self.rebuild_index();
            return Ok(());
        };
        for i in 0..self.runs.len() {
            if let Some(off) = self.runs[i].contains(rel) {
                let run = &self.runs[i];
                if off + 1 == run.count {
                    self.runs.insert(i + 1, new_run);
                } else {
                    let right_count = run.count - (off + 1);
                    let right = Run {
                        bunch_id: run.bunch_id.clone(),
                        start_counter: run.start_counter + (off + 1) as u64,
                        count: right_count,
                        is_deleted: run.is_deleted,
                        present_end: 0,
                    };
                    self.runs[i].count = off + 1;
                    self.runs.insert(i + 1, right);
                    self.runs.insert(i + 1, new_run);
                }
                self.rebuild_index();
                return Ok(());
            }
        }
        Err(Error::Range(format!(
            "insert_after anchor {} not found in IdList",
            rel.format()
        )))
    }

    /// Insert `count` present ids starting at `new_id` immediately before `relative_id`
    /// (or at the end of the list if `relative_id` is `None`).
    pub fn insert_before(
        &mut self,
        relative_id: Option<&ElementId>,
        new_id: ElementId,
        count: usize,
    ) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        let new_run = Run {
            bunch_id: new_id.bunch_id,
            start_counter: new_id.counter,
            count,
            is_deleted: false,
            present_end: 0,
        };
        let Some(rel) = relative_id else {
            self.runs.push(new_run);
            self.rebuild_index();
            return Ok(());
        };
        for i in 0..self.runs.len() {
            if let Some(off) = self.runs[i].contains(rel) {
                if off == 0 {
                    self.runs.insert(i, new_run);
                } else {
                    let run = &self.runs[i];
                    let right_count = run.count - off;
                    let right = Run {
                        bunch_id: run.bunch_id.clone(),
                        start_counter: run.start_counter + off as u64,
                        count: right_count,
                        is_deleted: run.is_deleted,
                        present_end: 0,
                    };
                    self.runs[i].count = off;
                    self.runs.insert(i + 1, right);
                    self.runs.insert(i + 1, new_run);
                }
                self.rebuild_index();
                return Ok(());
            }
        }
        Err(Error::Range(format!(
            "insert_before anchor {} not found in IdList",
            rel.format()
        )))
    }

    fn rebuild_index(&mut self) {
        // Coalesce adjacent contiguous runs with same bunch_id and is_deleted.
        let mut merged: Vec<Run> = Vec::with_capacity(self.runs.len());
        let mut present_pos = 0usize;
        for mut run in self.runs.drain(..) {
            if run.count == 0 {
                continue;
            }
            if let Some(last) = merged.last_mut()
                && last.bunch_id == run.bunch_id
                && last.is_deleted == run.is_deleted
                && last.start_counter + last.count as u64 == run.start_counter
            {
                last.count += run.count;
                if !run.is_deleted {
                    present_pos += run.count;
                    last.present_end = present_pos;
                }
                continue;
            }
            if !run.is_deleted {
                present_pos += run.count;
            }
            run.present_end = present_pos;
            merged.push(run);
        }
        self.runs = merged;
        self.len = present_pos;
    }
}

/// Generates fresh `ElementId`s with a unique bunch prefix per session.
pub struct ElementIdGenerator {
    prefix: String,
    bunch_counter: u64,
}

impl ElementIdGenerator {
    pub fn new(prefix: impl Into<String>) -> Self {
        ElementIdGenerator {
            prefix: prefix.into(),
            bunch_counter: 0,
        }
    }

    pub fn next_id(&mut self) -> ElementId {
        let bunch_id = format!("{}.{}", self.prefix, self.bunch_counter);
        self.bunch_counter += 1;
        ElementId::new(bunch_id, 0)
    }

    pub fn emitted_count(&self) -> u64 {
        self.bunch_counter
    }

    pub fn owns_bunch(&self, bunch_id: &str) -> bool {
        if self.bunch_counter == 0 {
            return false;
        }
        bunch_id
            .strip_prefix(self.prefix.as_str())
            .and_then(|rest| rest.strip_prefix('.'))
            .and_then(|num| num.parse::<u64>().ok())
            .is_some_and(|n| n < self.bunch_counter)
    }
}

fn parse_compact_json_fast(bytes: &[u8]) -> Option<Result<IdList>> {
    let mut i = skip_ws(bytes, 0);
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i = skip_ws(bytes, i + 1);

    let mut bunch_ids: Option<Vec<&str>> = None;
    let mut signed_counts: Option<Vec<i64>> = None;
    let mut deltas: Option<Vec<usize>> = None;
    let mut values: Option<Vec<u64>> = None;

    while i < bytes.len() && bytes[i] != b'}' {
        let (key, next) = parse_plain_str(bytes, i)?;
        i = skip_ws(bytes, next);
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        i = skip_ws(bytes, i + 1);
        match key {
            "bunchIds" => {
                let (v, next) = parse_str_array(bytes, i)?;
                bunch_ids = Some(v);
                i = next;
            }
            "signedCounts" => {
                let (v, next) = parse_i64_array(bytes, i)?;
                signed_counts = Some(v);
                i = next;
            }
            "startCounterDeltas" => {
                let (v, next) = parse_usize_array(bytes, i)?;
                deltas = Some(v);
                i = next;
            }
            "startCounterValues" => {
                let (v, next) = parse_u64_array(bytes, i)?;
                values = Some(v);
                i = next;
            }
            _ => return None,
        }
        i = skip_ws(bytes, i);
        if bytes.get(i) == Some(&b',') {
            i = skip_ws(bytes, i + 1);
        }
    }
    if bytes.get(i) != Some(&b'}') {
        return None;
    }

    let bunch_ids = bunch_ids?;
    let signed_counts = signed_counts?;
    let deltas = deltas?;
    let values = values?;
    if bunch_ids.len() != signed_counts.len() {
        return Some(Err(Error::Range(
            "bunchIds and signedCounts length mismatch".into(),
        )));
    }

    // Fast path for single-run IdLists (no HashMap allocation).
    if bunch_ids.len() == 1 {
        let signed = signed_counts[0];
        let count = signed.unsigned_abs() as usize;
        let is_deleted = signed < 0;
        let start_counter = if deltas.first() == Some(&0) {
            match values.first() {
                Some(&sc) => sc,
                None => return Some(Err(Error::Range("missing startCounterValue".into()))),
            }
        } else {
            0
        };
        if count == 0 {
            return Some(Ok(IdList {
                runs: Vec::new(),
                len: 0,
            }));
        }
        let present = if is_deleted { 0 } else { count };
        return Some(Ok(IdList {
            runs: vec![Run {
                bunch_id: bunch_ids[0].to_owned(),
                start_counter,
                count,
                is_deleted,
                present_end: present,
            }],
            len: present,
        }));
    }

    let mut runs = Vec::with_capacity(bunch_ids.len());
    let mut inferred: HashMap<&str, u64> = HashMap::with_capacity(bunch_ids.len().min(16));
    let mut exc_i: usize = 0;
    let mut next_exc: Option<usize> = deltas.first().copied();
    let mut present_pos: usize = 0;

    for idx in 0..bunch_ids.len() {
        let bunch_id = bunch_ids[idx];
        let signed = signed_counts[idx];
        let count = signed.unsigned_abs() as usize;
        let is_deleted = signed < 0;
        let start_counter = if next_exc == Some(idx) {
            let Some(&sc) = values.get(exc_i) else {
                return Some(Err(Error::Range("missing startCounterValue".into())));
            };
            exc_i += 1;
            next_exc = if exc_i == deltas.len() {
                None
            } else {
                Some(idx + deltas[exc_i])
            };
            sc
        } else {
            *inferred.get(bunch_id).unwrap_or(&0)
        };
        inferred.insert(bunch_id, start_counter + count as u64);
        if count > 0 {
            if !is_deleted {
                present_pos += count;
            }
            runs.push(Run {
                bunch_id: bunch_id.to_owned(),
                start_counter,
                count,
                is_deleted,
                present_end: present_pos,
            });
        }
    }

    Some(Ok(IdList {
        runs,
        len: present_pos,
    }))
}

#[inline]
fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r') {
        i += 1;
    }
    i
}

#[inline]
fn parse_plain_str(bytes: &[u8], i: usize) -> Option<(&str, usize)> {
    if bytes.get(i) != Some(&b'"') {
        return None;
    }
    let start = i + 1;
    let mut j = start;
    while j < bytes.len() {
        match bytes[j] {
            b'"' => {
                let s = std::str::from_utf8(&bytes[start..j]).ok()?;
                return Some((s, j + 1));
            }
            b'\\' => return None,
            _ => j += 1,
        }
    }
    None
}

fn parse_str_array(bytes: &[u8], i: usize) -> Option<(Vec<&str>, usize)> {
    if bytes.get(i) != Some(&b'[') {
        return None;
    }
    let mut j = skip_ws(bytes, i + 1);
    let mut out = Vec::new();
    while j < bytes.len() && bytes[j] != b']' {
        let (s, next) = parse_plain_str(bytes, j)?;
        out.push(s);
        j = skip_ws(bytes, next);
        if bytes.get(j) == Some(&b',') {
            j = skip_ws(bytes, j + 1);
        }
    }
    if bytes.get(j) != Some(&b']') {
        return None;
    }
    Some((out, j + 1))
}

fn parse_i64_array(bytes: &[u8], i: usize) -> Option<(Vec<i64>, usize)> {
    if bytes.get(i) != Some(&b'[') {
        return None;
    }
    let mut j = skip_ws(bytes, i + 1);
    let mut out = Vec::new();
    while j < bytes.len() && bytes[j] != b']' {
        let neg = if bytes[j] == b'-' {
            j += 1;
            true
        } else {
            false
        };
        let start = j;
        let mut acc: i64 = 0;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            acc = acc.checked_mul(10)?.checked_add((bytes[j] - b'0') as i64)?;
            j += 1;
        }
        if j == start {
            return None;
        }
        out.push(if neg { -acc } else { acc });
        j = skip_ws(bytes, j);
        if bytes.get(j) == Some(&b',') {
            j = skip_ws(bytes, j + 1);
        }
    }
    if bytes.get(j) != Some(&b']') {
        return None;
    }
    Some((out, j + 1))
}

fn parse_u64_array(bytes: &[u8], i: usize) -> Option<(Vec<u64>, usize)> {
    if bytes.get(i) != Some(&b'[') {
        return None;
    }
    let mut j = skip_ws(bytes, i + 1);
    let mut out = Vec::new();
    while j < bytes.len() && bytes[j] != b']' {
        let start = j;
        let mut acc: u64 = 0;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            acc = acc.checked_mul(10)?.checked_add((bytes[j] - b'0') as u64)?;
            j += 1;
        }
        if j == start {
            return None;
        }
        out.push(acc);
        j = skip_ws(bytes, j);
        if bytes.get(j) == Some(&b',') {
            j = skip_ws(bytes, j + 1);
        }
    }
    if bytes.get(j) != Some(&b']') {
        return None;
    }
    Some((out, j + 1))
}

fn parse_usize_array(bytes: &[u8], i: usize) -> Option<(Vec<usize>, usize)> {
    let (v, next) = parse_u64_array(bytes, i)?;
    let out = v
        .into_iter()
        .map(|n| usize::try_from(n).ok())
        .collect::<Option<Vec<_>>>()?;
    Some((out, next))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_delete_insert_and_save_compact() {
        let initial = r#"{"bunchIds":["base.0"],"signedCounts":[58],"startCounterDeltas":[],"startCounterValues":[]}"#;
        let mut ids = IdList::from_compact_json_str(initial).unwrap();
        assert_eq!(ids.len(), 58);
        assert_eq!(ids.at(0).unwrap(), ("base.0", 0));
        assert_eq!(ids.at(57).unwrap(), ("base.0", 57));

        let head = ids.at_id(35).unwrap();
        ids.delete_range(27, 36).unwrap();
        assert_eq!(ids.len(), 49);
        ids.insert_after(Some(&head), ElementId::new("edit.0", 0), 10)
            .unwrap();
        assert_eq!(ids.len(), 59);

        let saved = ids.save_compact_json_string();
        let reloaded = IdList::from_compact_json_str(&saved).unwrap();
        assert_eq!(reloaded.len(), 59);
        assert_eq!(reloaded.at(26).unwrap(), ("base.0", 26));
        assert_eq!(reloaded.at(27).unwrap(), ("edit.0", 0));
        assert_eq!(reloaded.at(36).unwrap(), ("edit.0", 9));
        assert_eq!(reloaded.at(37).unwrap(), ("base.0", 36));
    }
}
