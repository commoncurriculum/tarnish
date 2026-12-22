//! Scheduler-budgeted NIF execution context.
//!
//! [`BudgetedEnv`] keeps the raw Rustler [`Env`] and [`Limits`] private so normal-scheduler NIF
//! handlers can only decode inputs, charge step/HTML work, and encode outputs through
//! budget-enforced methods. Cumulative decrements ensure a single call cannot bypass scheduler
//! limits by making multiple medium-sized reads or writes.

use std::time::Duration;

use rustler::{Encoder, Env, NifResult, Term};
use tarnish::js::deadline;
use tarnish::{Change, Node, Schema, Value};
use tarnish_articulated::{EditOp, EditResult, IdList, Update, ValidatedDoc};

use crate::html::JsonInput;
use crate::prosemirror::{Answer, Limits, Unanswered, dirty, normal, within_size};
use crate::share::{self, Base};
use crate::term::{ReadMode, Reader, Writer};
use crate::view;

/// Multiplier turning stored `IdList` run count (including tombstones) into read-budget weight.
const TOMBSTONE_WEIGHT_PER_RUN: usize = 16;

/// Normal-scheduler byte budget for DOM-less HTML serialization (linear traversal, ~3 µs/KB).
const HTML_SERIALIZE_BUDGET: usize = 65_536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DocEncoding {
    Term,
    RawJson,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DocSource {
    Map,
    RawJson,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShareMode {
    Track,
    Untracked,
}

pub(crate) struct ReadDoc {
    pub(crate) doc: Node<'static>,
    pub(crate) source: DocSource,
}

pub(crate) struct ReadValidatedDoc {
    pub(crate) doc: ValidatedDoc<'static>,
    pub(crate) source: DocSource,
}

/// Estimates document weight in bytes, factoring both ProseMirror positions and the compact
/// chunk byte length (which captures large JSON attributes on zero-text leaf nodes).
pub(crate) fn doc_weight(doc: &Node<'_>) -> usize {
    doc.content().size().max(doc.chunk().bytes().len())
}

/// Budgeted execution context passed to normal and dirty NIF handlers.
pub(crate) struct BudgetedEnv<'a> {
    env: Env<'a>,
    bounded: bool,
    read_mode: ReadMode,
    read_left: usize,
    write_left: usize,
    apply_left: usize,
    html_parse_left: usize,
    html_serialize_left: usize,
}

impl<'a> BudgetedEnv<'a> {
    /// Run a NIF handler on the caller's normal BEAM scheduler with finite work budgets.
    pub(crate) fn normal(
        env: Env<'a>,
        call: impl FnOnce(&mut BudgetedEnv<'a>) -> Answer<'a>,
    ) -> NifResult<Term<'a>> {
        normal(env, |limits| {
            let mut ctx = Self::from_limits(env, limits);
            call(&mut ctx)
        })
    }

    /// Run a NIF handler on a dirty CPU scheduler with unbounded budgets.
    pub(crate) fn dirty(
        env: Env<'a>,
        call: impl FnOnce(&mut BudgetedEnv<'a>) -> Answer<'a>,
    ) -> NifResult<Term<'a>> {
        dirty(|limits| {
            let mut ctx = Self::from_limits(env, limits);
            call(&mut ctx)
        })
    }

    /// Run a batch NIF handler on a dirty CPU scheduler while enforcing an upfront cumulative
    /// read-byte cap (`BadArg` on overflow, never allocating past `max_read_bytes`) without
    /// enabling normal-scheduler bounce heuristics.
    pub(crate) fn dirty_with_read_limit(
        env: Env<'a>,
        max_read_bytes: usize,
        call: impl FnOnce(&mut BudgetedEnv<'a>) -> Answer<'a>,
    ) -> NifResult<Term<'a>> {
        dirty(|limits| {
            let mut ctx = Self::from_limits(env, limits);
            ctx.read_mode = ReadMode::HardCap;
            ctx.read_left = max_read_bytes;
            call(&mut ctx)
        })
    }

    fn from_limits(env: Env<'a>, limits: &Limits) -> Self {
        let bounded = limits.read < usize::MAX;
        Self {
            env,
            bounded,
            read_mode: if bounded {
                ReadMode::Light
            } else {
                ReadMode::Unlimited
            },
            read_left: limits.read,
            write_left: limits.write,
            apply_left: limits.apply,
            html_parse_left: if bounded {
                crate::LIGHT.weight
            } else {
                usize::MAX
            },
            html_serialize_left: if bounded {
                HTML_SERIALIZE_BUDGET
            } else {
                usize::MAX
            },
        }
    }

    fn read_overflow(&self) -> Unanswered {
        if self.bounded {
            Unanswered::Dirty
        } else {
            Unanswered::BadArg
        }
    }

    /// Run `f` under the normal-scheduler wall-clock deadline when bounded, bouncing to dirty
    /// if the deadline expires.
    pub(crate) fn with_deadline<R>(&self, f: impl FnOnce() -> R) -> Result<R, Unanswered> {
        if !self.bounded {
            return Ok(f());
        }
        let limit = crate::LIGHT.time.unwrap_or(Duration::from_micros(500));
        deadline::within(limit, f).ok_or(Unanswered::Dirty)
    }

    pub(crate) fn charge_read(&mut self, work: usize) -> Result<(), Unanswered> {
        if self.read_mode == ReadMode::Unlimited {
            return Ok(());
        }
        let overflow = self.read_overflow();
        self.read_left = self.read_left.checked_sub(work).ok_or(overflow)?;
        Ok(())
    }

    pub(crate) fn charge_write(&mut self, work: usize) -> Result<(), Unanswered> {
        if !self.bounded {
            return Ok(());
        }
        self.write_left = self.write_left.checked_sub(work).ok_or(Unanswered::Dirty)?;
        Ok(())
    }

    pub(crate) fn charge_apply(
        &mut self,
        doc: &ValidatedDoc<'_>,
        updates: &[Update],
    ) -> Result<(), Unanswered> {
        if !self.bounded {
            return Ok(());
        }
        let doc_factor = doc
            .doc()
            .child_count()
            .max(doc_weight(doc.doc()) / 256)
            .max(1);
        let target_work: usize = updates
            .iter()
            .map(Update::target_work)
            .fold(0usize, usize::saturating_add);
        let step_work = updates
            .len()
            .saturating_mul(doc_factor)
            .saturating_add(target_work);
        self.apply_left = self
            .apply_left
            .checked_sub(step_work)
            .ok_or(Unanswered::Dirty)?;
        let id_work = updates
            .len()
            .saturating_mul(doc.id_list().run_count().saturating_add(updates.len()))
            .saturating_mul(TOMBSTONE_WEIGHT_PER_RUN);
        self.charge_read(id_work)
    }

    pub(crate) fn charge_edit(
        &mut self,
        doc: &ValidatedDoc<'_>,
        op: &EditOp,
        bunch_prefix: &str,
    ) -> Result<(), Unanswered> {
        if !self.bounded {
            return Ok(());
        }
        self.charge_read(bunch_prefix.len())?;
        let (target_count, payload_bytes) = op.target_count_and_bytes();
        let doc_factor = doc
            .doc()
            .child_count()
            .max(doc_weight(doc.doc()) / 256)
            .max(1);
        let per_target = doc_factor.saturating_add(doc.id_list().run_count());
        let diff_work = match op {
            // Word-diffing a large replacement can run O(W1 * W2) DP and emit O(W) steps + IdList
            // updates, so charge conservatively to bounce large replaces to a dirty scheduler.
            EditOp::Replace { content, .. } if content.len() > 256 => {
                content.len().saturating_mul(per_target.clamp(4, 16))
            }
            _ => payload_bytes / 4,
        };
        let edit_work = target_count
            .saturating_mul(per_target)
            .saturating_add(diff_work);
        self.apply_left = self
            .apply_left
            .checked_sub(edit_work)
            .ok_or(Unanswered::Dirty)?;
        Ok(())
    }

    pub(crate) fn charge_validated_doc(
        &mut self,
        vdoc: &ValidatedDoc<'_>,
    ) -> Result<(), Unanswered> {
        let work = doc_weight(vdoc.doc()).saturating_add(
            vdoc.id_list()
                .run_count()
                .saturating_mul(TOMBSTONE_WEIGHT_PER_RUN),
        );
        self.charge_read(work)
    }

    pub(crate) fn charge_html_serialize(&mut self, doc: &Node<'_>) -> Result<(), Unanswered> {
        if !self.bounded {
            return Ok(());
        }
        self.html_serialize_left = self
            .html_serialize_left
            .checked_sub(doc_weight(doc))
            .ok_or(Unanswered::Dirty)?;
        Ok(())
    }

    pub(crate) fn charge_html_serialize_growth(
        &mut self,
        before_weight: usize,
        after: &Node<'_>,
    ) -> Result<(), Unanswered> {
        if !self.bounded {
            return Ok(());
        }
        let growth = doc_weight(after).saturating_sub(before_weight);
        self.html_serialize_left = self
            .html_serialize_left
            .checked_sub(growth)
            .ok_or(Unanswered::Dirty)?;
        Ok(())
    }

    pub(crate) fn charge_html_input(&mut self, html: &str) -> Result<(), Unanswered> {
        if !self.bounded {
            return Ok(());
        }
        self.html_parse_left = self
            .html_parse_left
            .checked_sub(html.len())
            .ok_or(Unanswered::Dirty)?;
        Ok(())
    }

    /// Decode a UTF-8 binary term and charge its byte length to the read budget.
    pub(crate) fn read_str(&mut self, term: Term<'a>) -> Result<&'a str, Unanswered> {
        let text = term.decode::<&str>().map_err(|_| Unanswered::BadArg)?;
        self.charge_read(text.len())?;
        Ok(text)
    }

    /// Decode a JSON term (map/list/primitive) within the remaining read budget.
    pub(crate) fn read_json_value(&mut self, term: Term<'a>) -> Result<Value, Unanswered> {
        let mut reader = Reader::with_mode(self.read_left, self.read_mode);
        let value = reader.read(term).map_err(|err| match err {
            crate::term::Unread::Heavy => self.read_overflow(),
            crate::term::Unread::NotJson => Unanswered::BadArg,
        })?;
        if self.read_mode != ReadMode::Unlimited {
            self.read_left = reader.left();
        }
        Ok(value)
    }

    /// Decode either a JSON binary string or an Elixir term within the remaining read budget.
    pub(crate) fn read_json_input(&mut self, term: Term<'a>) -> Result<JsonInput, Unanswered> {
        if let Ok(raw) = term.decode::<&str>() {
            self.charge_read(raw.len())?;
            return Ok(JsonInput::Raw(raw.to_owned()));
        }
        self.read_json_value(term).map(JsonInput::Value)
    }

    /// Like [`read_json_input`], isolating `NotJson` errors as `Ok(Err(_))` while still deducting
    /// read weight and aborting with `Err(Dirty | BadArg)` if the read budget overflows.
    pub(crate) fn read_json_input_checked(
        &mut self,
        term: Term<'a>,
        invalid_msg: &str,
    ) -> Result<Result<JsonInput, String>, Unanswered> {
        if let Ok(raw) = term.decode::<&str>() {
            self.charge_read(raw.len())?;
            return Ok(Ok(JsonInput::Raw(raw.to_owned())));
        }
        let mut reader = Reader::with_mode(self.read_left, self.read_mode);
        let res = reader.read(term);
        if self.read_mode != ReadMode::Unlimited {
            self.read_left = reader.left();
        }
        match res {
            Ok(val) => Ok(Ok(JsonInput::Value(val))),
            Err(crate::term::Unread::Heavy) => Err(self.read_overflow()),
            Err(crate::term::Unread::NotJson) => Ok(Err(invalid_msg.to_owned())),
        }
    }

    /// Decode a ProseMirror document term (JSON string or Elixir map) within the remaining read
    /// budget, isolating `NotJson` as `Ok(Err(_))` consistently across single-item and batch NIFs
    /// while deducting read weight even on `NotJson`.
    pub(crate) fn read_doc(
        &mut self,
        schema: &Schema,
        term: Term<'a>,
        share_mode: ShareMode,
    ) -> Result<Result<ReadDoc, String>, Unanswered> {
        if let Ok(raw) = term.decode::<&str>() {
            self.charge_read(raw.len())?;
            let parsed = Node::from_json_text(schema, raw)
                .map_err(|err| err.to_string())
                .map(|doc| ReadDoc {
                    doc,
                    source: DocSource::RawJson,
                });
            return Ok(parsed);
        }
        let mut left = self.read_left;
        let read_outcome = match share_mode {
            ShareMode::Track => view::read_with_mode(term, &mut left, self.read_mode, |json| {
                Node::from_json(schema, json)
            }),
            ShareMode::Untracked => {
                view::read_untracked_with_mode(term, &mut left, self.read_mode, |json| {
                    Node::from_json(schema, json)
                })
            }
        };
        if self.read_mode != ReadMode::Unlimited {
            self.read_left = left;
        }
        match read_outcome {
            Ok(Ok(doc)) => Ok(Ok(ReadDoc {
                doc,
                source: DocSource::Map,
            })),
            Ok(Err(err)) => Ok(Err(err.to_string())),
            Err(crate::term::Unread::Heavy) => Err(self.read_overflow()),
            Err(crate::term::Unread::NotJson) => Ok(Err("document is not valid JSON".to_owned())),
        }
    }

    /// Decode and validate a `(doc_term, state_term)` pair into a [`ValidatedDoc`], charging
    /// state bytes once, document read weight, and `IdList` tombstone weight.
    pub(crate) fn read_validated_doc(
        &mut self,
        schema: &Schema,
        doc_term: Term<'a>,
        state_term: Term<'a>,
        share_mode: ShareMode,
    ) -> Result<Result<ReadValidatedDoc, String>, Unanswered> {
        let state = self.read_str(state_term)?;
        let read = match self.read_doc(schema, doc_term, share_mode)? {
            Ok(read) => read,
            Err(err) => return Ok(Err(err)),
        };
        let id_list = match IdList::from_compact_json_str(state) {
            Ok(ids) => ids,
            Err(err) => return Ok(Err(err.to_string())),
        };
        self.charge_read(id_list.run_count().saturating_mul(TOMBSTONE_WEIGHT_PER_RUN))?;
        let vdoc = match ValidatedDoc::new(schema, read.doc, id_list) {
            Ok(vdoc) => vdoc,
            Err(err) => return Ok(Err(err.to_string())),
        };
        Ok(Ok(ReadValidatedDoc {
            doc: vdoc,
            source: read.source,
        }))
    }

    /// Stream an Elixir ProseMirror map directly into articulated XML without allocating an
    /// intermediate `tarnish::Node` chunk. For raw JSON binary inputs, parses and serializes via
    /// [`ValidatedDoc::to_xml`].
    pub(crate) fn read_to_xml(
        &mut self,
        schema: &Schema,
        doc_term: Term<'a>,
        state_term: Term<'a>,
        xml_opts: &tarnish_articulated::XmlOptions,
    ) -> Result<Result<String, String>, Unanswered> {
        let state = self.read_str(state_term)?;
        let id_list = match IdList::from_compact_json_str(state) {
            Ok(ids) => ids,
            Err(err) => return Ok(Err(err.to_string())),
        };
        self.charge_read(id_list.run_count().saturating_mul(TOMBSTONE_WEIGHT_PER_RUN))?;
        if let Ok(raw) = doc_term.decode::<&str>() {
            self.charge_read(raw.len())?;
            let doc = match Node::from_json_text(schema, raw) {
                Ok(doc) => doc,
                Err(err) => return Ok(Err(err.to_string())),
            };
            let vdoc = match ValidatedDoc::new(schema, doc, id_list) {
                Ok(vdoc) => vdoc,
                Err(err) => return Ok(Err(err.to_string())),
            };
            return Ok(vdoc.to_xml(xml_opts).map_err(|err| err.to_string()));
        }
        let mut left = self.read_left;
        let outcome = view::read_untracked_with_mode(doc_term, &mut left, self.read_mode, |json| {
            tarnish_articulated::to_xml_from_json(schema, json, &id_list, xml_opts)
        });
        if self.read_mode != ReadMode::Unlimited {
            self.read_left = left;
        }
        match outcome {
            Ok(Ok(xml)) => Ok(Ok(xml)),
            Ok(Err(err)) => Ok(Err(err.to_string())),
            Err(crate::term::Unread::Heavy) => Err(self.read_overflow()),
            Err(crate::term::Unread::NotJson) => Ok(Err("document is not valid JSON".to_owned())),
        }
    }

    /// Encode a ProseMirror node as an Elixir term map within the write budget.
    pub(crate) fn write_node_fields(&mut self, node: &Node<'static>) -> Answer<'a> {
        self.charge_write(doc_weight(node))?;
        let mut writer = Writer::new(self.env);
        Ok(writer.fields(node.view()))
    }

    /// Encode a ProseMirror document as either a shared Elixir term map or a raw JSON binary
    /// string within the remaining write budget.
    pub(crate) fn write_doc(
        &mut self,
        doc: &Node<'static>,
        before: Option<(&Node<'static>, Term<'a>, Base)>,
        encoding: DocEncoding,
    ) -> Answer<'a> {
        match encoding {
            DocEncoding::RawJson => {
                self.charge_write(doc_weight(doc))?;
                Ok(doc.to_json_string().encode(self.env))
            }
            DocEncoding::Term => {
                if let Some((before_doc, before_term, base)) = before {
                    let change = Change::whole(doc.clone());
                    match share::json_with_left(
                        self.env,
                        &change,
                        Some(before_doc.view()),
                        before_term,
                        base,
                        self.write_left,
                    ) {
                        Ok((term, left)) => {
                            if self.bounded {
                                self.write_left = left;
                            }
                            Ok(term)
                        }
                        Err(share::TooBig) => Err(Unanswered::Dirty),
                    }
                } else {
                    self.charge_write(doc_weight(doc))?;
                    let mut writer = Writer::new(self.env);
                    Ok(writer.fields(doc.view()))
                }
            }
        }
    }

    /// Encode an [`EditResult`] within the remaining write budget.
    pub(crate) fn write_edit_result(&mut self, result: EditResult) -> Answer<'a> {
        match result {
            EditResult::Ok { updates, new_ids } => {
                let updates_val = Value::Array(updates);
                if self.bounded {
                    let mut left = self.write_left;
                    within_size(&updates_val, &mut left)?;
                    let ids_bytes: usize = new_ids
                        .iter()
                        .map(|id| id.len().saturating_add(8))
                        .fold(0usize, usize::saturating_add);
                    left = left.checked_sub(ids_bytes).ok_or(Unanswered::Dirty)?;
                    self.write_left = left;
                }
                let mut writer = Writer::new(self.env);
                let updates_term = writer.write(&updates_val);
                let base = writer.begin_map();
                writer.entry("updates", updates_term);
                writer.entry("newIds", new_ids.encode(self.env));
                let map = writer.map(base);
                Ok((crate::articulated::codec::atoms::ok(), map).encode(self.env))
            }
            EditResult::Refused { reason } => {
                self.charge_write(reason.len())?;
                let mut writer = Writer::new(self.env);
                let base = writer.begin_map();
                writer.entry("refused", reason.encode(self.env));
                let map = writer.map(base);
                Ok((crate::articulated::codec::atoms::ok(), map).encode(self.env))
            }
            _ => Ok(self.error("unexpected edit result")),
        }
    }

    pub(crate) fn write_string(&mut self, text: String) -> Answer<'a> {
        self.charge_write(text.len())?;
        Ok(text.encode(self.env))
    }

    pub(crate) fn ok<T: Encoder>(&self, value: T) -> Term<'a> {
        (crate::articulated::codec::atoms::ok(), value).encode(self.env)
    }

    pub(crate) fn error(&self, message: impl Encoder) -> Term<'a> {
        (crate::articulated::codec::atoms::error(), message).encode(self.env)
    }

    pub(crate) fn conflict_tuple(&self, reason: String) -> Term<'a> {
        (crate::articulated::codec::atoms::conflict(), reason).encode(self.env)
    }

    pub(crate) fn conflict_map(&self, reason: String) -> Term<'a> {
        let mut writer = Writer::new(self.env);
        let base = writer.begin_map();
        writer.entry("conflict", reason.encode(self.env));
        let map = writer.map(base);
        self.ok(map)
    }

    pub(crate) fn encode<T: Encoder>(&self, value: T) -> Term<'a> {
        value.encode(self.env)
    }

    pub(crate) fn env(&self) -> Env<'a> {
        self.env
    }
}
