//! Parallel batch NIF implementations running on [`crate::batch_pool`] (never Rayon's global pool).

use std::panic::{AssertUnwindSafe, catch_unwind};

use rustler::{Encoder, Env, NifResult, Term};
use tarnish::Node;
use tarnish_articulated::{
    ArticulatedPolicy, EditOp, EditResult, IdList, ValidatedApplyResult, ValidatedDoc, XmlOptions,
};

use super::codec::{
    ApplyOpts, HandleReturn, RenderedHtml, TargetSchema, atoms, decode_managed_attrs_override,
    encode_applied_payload, encode_conflict, encode_doc_unlimited, encode_edit_result_unlimited,
    parse_and_check_updates, render_html_for_mode,
};
use crate::budget::{BudgetedEnv, DocEncoding, DocSource, ShareMode};
use crate::html::{BATCH_WAVE_SIZE, JsonInput, MAX_BATCH_BYTES, MAX_BATCH_ITEMS, run_batch_wave};
use crate::prosemirror::Unanswered;
use crate::share::Base;

enum XmlBatchItem {
    Ready(Result<String, String>),
    Raw { raw: String, state: String },
}

struct EditBatchItem {
    doc: Result<Node<'static>, String>,
    state: String,
    edit: Result<JsonInput, String>,
    bunch_prefix: String,
}

struct ApplyBatchItem {
    doc: Result<Node<'static>, String>,
    state: String,
    updates: Result<JsonInput, String>,
}

struct AppliedDoc {
    doc: Node<'static>,
    state: String,
    rendered: RenderedHtml,
}

enum BatchApplyOutcome {
    Applied(Box<AppliedDoc>),
    Conflict(String),
    Error(String),
}

fn check_batch_len(term: Term<'_>) -> NifResult<usize> {
    let len = term.list_length().map_err(|_| rustler::Error::BadArg)?;
    if len > MAX_BATCH_ITEMS {
        return Err(rustler::Error::BadArg);
    }
    Ok(len)
}

#[rustler::nif(schedule = "DirtyCpu")]
pub(super) fn articulated_to_xml_batch<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    items_term: Term<'a>,
    managed_override_term: Term<'a>,
) -> NifResult<Term<'a>> {
    let len = check_batch_len(items_term)?;
    BudgetedEnv::dirty_with_read_limit(env, MAX_BATCH_BYTES, |ctx| {
        let target = TargetSchema::decode(target_term)?;
        let override_opts = decode_managed_attrs_override(ctx, managed_override_term)?;
        let default_opts = XmlOptions::default();
        let xml_opts = override_opts
            .as_ref()
            .or_else(|| target.policy().map(ArticulatedPolicy::xml_opts))
            .unwrap_or(&default_opts);

        let schema = target.schema();
        let mut cursor = items_term;
        let mut terms: Vec<Term<'a>> = Vec::with_capacity(len);
        let mut remaining = len;

        while remaining > 0 {
            let wave_len = remaining.min(BATCH_WAVE_SIZE);
            let mut wave = Vec::with_capacity(wave_len);
            let mut has_raw = false;
            for _ in 0..wave_len {
                let (head, tail) = cursor.list_get_cell().map_err(|_| Unanswered::BadArg)?;
                cursor = tail;
                let (doc_term, state_term): (Term<'a>, Term<'a>) =
                    head.decode().map_err(|_| Unanswered::BadArg)?;
                if let Ok(raw) = doc_term.decode::<&str>() {
                    let state = ctx.read_str(state_term)?.to_owned();
                    ctx.charge_read(raw.len())?;
                    has_raw = true;
                    wave.push(XmlBatchItem::Raw {
                        raw: raw.to_owned(),
                        state,
                    });
                } else {
                    let res = ctx.read_to_xml(schema, doc_term, state_term, xml_opts)?;
                    wave.push(XmlBatchItem::Ready(res));
                }
            }
            remaining -= wave_len;

            let results: Vec<Result<String, String>> = if has_raw {
                run_batch_wave(wave, |item| match item {
                    XmlBatchItem::Ready(res) => res,
                    XmlBatchItem::Raw { raw, state } => catch_unwind(AssertUnwindSafe(|| {
                        let doc =
                            Node::from_json_text(schema, &raw).map_err(|err| err.to_string())?;
                        let id_list =
                            IdList::from_compact_json_str(&state).map_err(|err| err.to_string())?;
                        let vdoc = ValidatedDoc::new(schema, doc, id_list)
                            .map_err(|err| err.to_string())?;
                        vdoc.to_xml(xml_opts).map_err(|err| err.to_string())
                    }))
                    .unwrap_or_else(|_| Err("internal panic during XML serialization".to_owned())),
                })
            } else {
                wave.into_iter()
                    .map(|item| match item {
                        XmlBatchItem::Ready(res) => res,
                        XmlBatchItem::Raw { .. } => unreachable!("has_raw is false"),
                    })
                    .collect()
            };

            for res in results {
                let encoded = match res {
                    Ok(xml) => (atoms::ok(), xml).encode(env),
                    Err(err) => (atoms::error(), err).encode(env),
                };
                terms.push(encoded);
            }
        }

        Ok(terms.encode(env))
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
pub(super) fn articulated_updates_from_edit_batch<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    items_term: Term<'a>,
) -> NifResult<Term<'a>> {
    let len = check_batch_len(items_term)?;
    BudgetedEnv::dirty_with_read_limit(env, MAX_BATCH_BYTES, |ctx| {
        let target = TargetSchema::decode(target_term)?;
        let schema = target.schema();
        let edit_opts = target.edit_options();

        let mut cursor = items_term;
        let mut terms: Vec<Term<'a>> = Vec::with_capacity(len);
        let mut remaining = len;

        while remaining > 0 {
            let wave_len = remaining.min(BATCH_WAVE_SIZE);
            let mut wave = Vec::with_capacity(wave_len);
            for _ in 0..wave_len {
                let (head, tail) = cursor.list_get_cell().map_err(|_| Unanswered::BadArg)?;
                cursor = tail;
                let (doc_term, state_term, edit_term, prefix_term): (
                    Term<'a>,
                    Term<'a>,
                    Term<'a>,
                    Term<'a>,
                ) = head.decode().map_err(|_| Unanswered::BadArg)?;
                let state = ctx.read_str(state_term)?.to_owned();
                let bunch_prefix = ctx.read_str(prefix_term)?.to_owned();
                let doc = ctx
                    .read_doc(schema, doc_term, ShareMode::Untracked)?
                    .map(|rd| rd.doc);
                let edit = ctx.read_json_input_checked(edit_term, "edit is not valid JSON")?;
                wave.push(EditBatchItem {
                    doc,
                    state,
                    edit,
                    bunch_prefix,
                });
            }
            remaining -= wave_len;

            let results: Vec<Result<EditResult, String>> = run_batch_wave(wave, |item| {
                catch_unwind(AssertUnwindSafe(|| {
                    let doc = item.doc?;
                    let id_list = IdList::from_compact_json_str(&item.state)
                        .map_err(|err| err.to_string())?;
                    let vdoc =
                        ValidatedDoc::new(schema, doc, id_list).map_err(|err| err.to_string())?;
                    let edit_val = item.edit?.into_value()?;
                    let op = match EditOp::from_json(&edit_val) {
                        Ok(op) => op,
                        Err(err) => {
                            return Ok(EditResult::Refused {
                                reason: err.to_string(),
                            });
                        }
                    };
                    Ok(vdoc.updates_from_edit(&op, &item.bunch_prefix, &edit_opts))
                }))
                .unwrap_or_else(|_| Err("internal panic during edit generation".to_owned()))
            });

            for res in results {
                let encoded = match res {
                    Ok(edit_res) => encode_edit_result_unlimited(env, edit_res),
                    Err(err) => (atoms::error(), err).encode(env),
                };
                terms.push(encoded);
            }
        }

        Ok(terms.encode(env))
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
pub(super) fn articulated_apply_updates_batch<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    items_term: Term<'a>,
    opts_term: Term<'a>,
) -> NifResult<Term<'a>> {
    let len = check_batch_len(items_term)?;
    BudgetedEnv::dirty_with_read_limit(env, MAX_BATCH_BYTES, |ctx| {
        let target = TargetSchema::decode(target_term)?;
        let opts = ApplyOpts::decode(ctx, opts_term)?;
        if opts.return_handle == HandleReturn::Include {
            return Err(Unanswered::BadArg);
        }
        let schema = target.schema();
        let apply_opts = target.apply_options(opts.anchor, opts.targets);
        let share_mode = match opts.encoding {
            DocEncoding::Term => ShareMode::Track,
            DocEncoding::RawJson => ShareMode::Untracked,
        };

        let mut cursor = items_term;
        let mut terms: Vec<Term<'a>> = Vec::with_capacity(len);
        let mut remaining = len;

        while remaining > 0 {
            let wave_len = remaining.min(BATCH_WAVE_SIZE);
            let mut wave = Vec::with_capacity(wave_len);
            let mut share_bases: Vec<Option<(Node<'static>, Term<'a>)>> =
                Vec::with_capacity(wave_len);
            for _ in 0..wave_len {
                let (head, tail) = cursor.list_get_cell().map_err(|_| Unanswered::BadArg)?;
                cursor = tail;
                let (doc_term, state_term, updates_term): (Term<'a>, Term<'a>, Term<'a>) =
                    head.decode().map_err(|_| Unanswered::BadArg)?;
                let state = ctx.read_str(state_term)?.to_owned();
                let (doc, base) = match ctx.read_doc(schema, doc_term, share_mode)? {
                    Ok(rd) => {
                        let base = (opts.encoding == DocEncoding::Term
                            && rd.source == DocSource::Map)
                            .then(|| (rd.doc.clone(), doc_term));
                        (Ok(rd.doc), base)
                    }
                    Err(err) => (Err(err), None),
                };
                let updates =
                    ctx.read_json_input_checked(updates_term, "updates are not valid JSON")?;
                share_bases.push(base);
                wave.push(ApplyBatchItem {
                    doc,
                    state,
                    updates,
                });
            }
            remaining -= wave_len;

            let outcomes: Vec<BatchApplyOutcome> = run_batch_wave(wave, |item| {
                catch_unwind(AssertUnwindSafe(|| {
                    let doc = match item.doc {
                        Ok(doc) => doc,
                        Err(err) => return BatchApplyOutcome::Error(err),
                    };
                    let id_list = match IdList::from_compact_json_str(&item.state) {
                        Ok(ids) => ids,
                        Err(err) => return BatchApplyOutcome::Error(err.to_string()),
                    };
                    let vdoc = match ValidatedDoc::new(schema, doc, id_list) {
                        Ok(vdoc) => vdoc,
                        Err(err) => return BatchApplyOutcome::Error(err.to_string()),
                    };
                    let updates_val = match item.updates.and_then(JsonInput::into_value) {
                        Ok(val) => val,
                        Err(err) => return BatchApplyOutcome::Error(err),
                    };
                    let updates = match parse_and_check_updates(&updates_val, opts.targets) {
                        Ok(list) => list,
                        Err(err) => return BatchApplyOutcome::Error(err),
                    };
                    match vdoc.apply_updates_validated(&updates, &apply_opts) {
                        ValidatedApplyResult::Ok(validated) => {
                            let rendered = match render_html_for_mode(
                                &target,
                                validated.doc(),
                                opts.html_mode,
                                opts.skip_first_override.as_ref(),
                            ) {
                                Ok(rendered) => rendered,
                                Err(err) => return BatchApplyOutcome::Error(err),
                            };
                            let (after_doc, after_ids) = validated.into_parts();
                            BatchApplyOutcome::Applied(Box::new(AppliedDoc {
                                doc: after_doc,
                                state: after_ids.save_compact_json_string(),
                                rendered,
                            }))
                        }
                        ValidatedApplyResult::Conflict { reason } => {
                            BatchApplyOutcome::Conflict(reason)
                        }
                        _ => BatchApplyOutcome::Error("unexpected apply result".to_owned()),
                    }
                }))
                .unwrap_or_else(|_| {
                    BatchApplyOutcome::Error("internal panic during update replay".to_owned())
                })
            });

            for (outcome, base) in outcomes.into_iter().zip(share_bases) {
                let encoded = match outcome {
                    BatchApplyOutcome::Applied(applied) => {
                        let before = base.as_ref().map(|(before_doc, before_term)| {
                            (before_doc, *before_term, Base::Read)
                        });
                        let doc_term =
                            encode_doc_unlimited(env, &applied.doc, before, opts.encoding);
                        encode_applied_payload(env, doc_term, applied.state, applied.rendered, None)
                    }
                    BatchApplyOutcome::Conflict(reason) => encode_conflict(env, reason),
                    BatchApplyOutcome::Error(err) => (atoms::error(), err).encode(env),
                };
                terms.push(encoded);
            }
        }

        Ok(terms.encode(env))
    })
}
