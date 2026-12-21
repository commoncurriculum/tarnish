//! Compact articulated `IdList` decoder with O(log R) position lookup.

use std::collections::HashMap;

use tarnish::{Error, Result, Value, json};

#[derive(Clone, Debug)]
struct Run {
    /// Exclusive end position in the present-elements sequence.
    end_pos: usize,
    bunch_id: String,
    start_counter: u64,
    count: usize,
}

/// Decoded present-only runs of an articulated `IdList`.
#[derive(Clone, Debug)]
pub struct IdList {
    runs: Vec<Run>,
    len: usize,
}

impl IdList {
    /// Decode a JSON-encoded `CompactSavedIdList` string (`articulatedState`).
    pub fn from_compact_json_str(raw: &str) -> Result<Self> {
        let val = json::from_str(raw)
            .map_err(|_| Error::Other("invalid articulatedState JSON".into()))?;
        Self::from_compact_value(&val)
    }

    /// Decode a `CompactSavedIdList` JSON value.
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
        let mut pos: usize = 0;

        for i in 0..bunch_ids.len() {
            let bunch_id = bunch_ids[i]
                .as_str()
                .ok_or_else(|| Error::Type("bunchId must be a string".into()))?;
            let signed = signed_counts[i]
                .as_f64()
                .ok_or_else(|| Error::Type("signedCount must be a number".into()))?
                as i64;
            let count = signed.unsigned_abs() as usize;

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

            if signed > 0 && count > 0 {
                pos += count;
                runs.push(Run {
                    end_pos: pos,
                    bunch_id: bunch_id.to_owned(),
                    start_counter,
                    count,
                });
            }
        }

        Ok(IdList { runs, len: pos })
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
            return Err(Error::Range(
                format!("IdList position {pos} out of bounds (len {})", self.len).into(),
            ));
        }
        let idx = self.runs.partition_point(|r| r.end_pos <= pos);
        let run = &self.runs[idx];
        let run_start = run.end_pos - run.count;
        let offset = (pos - run_start) as u64;
        Ok((run.bunch_id.as_str(), run.start_counter + offset))
    }
}
