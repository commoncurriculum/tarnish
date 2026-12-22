//! Parallel batch NIF implementations running on [`crate::batch_pool`] (never Rayon's global pool).

use rayon::iter::{IntoParallelIterator, ParallelIterator};
use rustler::{Encoder, Env, NifResult, Term};
use tarnish::Node;
use tarnish_articulated::{
    ApplyResult, ArticulatedPolicy, EditOp, EditResult, IdList, Update, ValidatedDoc, XmlOptions,
};

use super::codec::{
    ApplyOpts, RenderedHtml, TargetSchema, atoms, decode_managed_attrs_override,
    encode_applied_payload, encode_conflict, encode_doc_unlimited, encode_edit_result_unlimited,
    render_html_for_mode,
};
use crate::budget::{BudgetedEnv, DocEncoding, DocSource, ShareMode};
use crate::html::{JsonInput, MAX_BATCH_ITEMS};
use crate::share::Base;

struct XmlBatchItem {
    doc: Result<Node<'static>, String>,
    state: String,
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

#[rustler::nif(schedule = "DirtyCpu")]
pub(super) fn articulated_to_xml_batch<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    items: Vec<(Term<'a>, String)>,
    managed_override_term: Term<'a>,
) -> NifResult<Term<'a>> {
    if items.len() > MAX_BATCH_ITEMS {
        return Err(rustler::Error::BadArg);
    }
    BudgetedEnv::dirty(env, |ctx| {
        let target = TargetSchema::decode(target_term)?;
        let override_opts = decode_managed_attrs_override(ctx, managed_override_term)?;
        let default_opts = XmlOptions::default();
        let xml_opts = override_opts
            .as_ref()
            .or_else(|| target.policy().map(ArticulatedPolicy::xml_opts))
            .unwrap_or(&default_opts);

        let schema = target.schema();
        let mut parsed = Vec::with_capacity(items.len());
        for (doc_term, state) in items {
            let doc = match ctx.read_doc(schema, doc_term, ShareMode::Untracked) {
                Ok(Ok(rd)) => Ok(rd.doc),
                Ok(Err(err)) => Err(err),
                Err(_) => Err("document is not valid JSON".to_owned()),
            };
            parsed.push(XmlBatchItem { doc, state });
        }

        let results: Vec<Result<String, String>> = crate::batch_pool().install(|| {
            parsed
                .into_par_iter()
                .map(|item| {
                    let doc = item.doc?;
                    let id_list = IdList::from_compact_json_str(&item.state)
                        .map_err(|err| err.to_string())?;
                    let vdoc =
                        ValidatedDoc::new(schema, doc, id_list).map_err(|err| err.to_string())?;
                    vdoc.to_xml(xml_opts).map_err(|err| err.to_string())
                })
                .collect()
        });

        let terms: Vec<Term<'a>> = results
            .into_iter()
            .map(|res| match res {
                Ok(xml) => (atoms::ok(), xml).encode(env),
                Err(err) => (atoms::error(), err).encode(env),
            })
            .collect();
        Ok(terms.encode(env))
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
pub(super) fn articulated_updates_from_edit_batch<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    items: Vec<(Term<'a>, String, Term<'a>, String)>,
) -> NifResult<Term<'a>> {
    if items.len() > MAX_BATCH_ITEMS {
        return Err(rustler::Error::BadArg);
    }
    BudgetedEnv::dirty(env, |ctx| {
        let target = TargetSchema::decode(target_term)?;
        let schema = target.schema();
        let edit_opts = target.edit_options();

        let mut parsed = Vec::with_capacity(items.len());
        for (doc_term, state, edit_term, bunch_prefix) in items {
            let doc = match ctx.read_doc(schema, doc_term, ShareMode::Untracked) {
                Ok(Ok(rd)) => Ok(rd.doc),
                Ok(Err(err)) => Err(err),
                Err(_) => Err("document is not valid JSON".to_owned()),
            };
            let edit = ctx
                .read_json_input(edit_term)
                .map_err(|_| "edit is not valid JSON".to_owned());
            parsed.push(EditBatchItem {
                doc,
                state,
                edit,
                bunch_prefix,
            });
        }

        let results: Vec<Result<EditResult, String>> = crate::batch_pool().install(|| {
            parsed
                .into_par_iter()
                .map(|item| {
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
                })
                .collect()
        });

        let terms: Vec<Term<'a>> = results
            .into_iter()
            .map(|res| match res {
                Ok(edit_res) => encode_edit_result_unlimited(env, edit_res),
                Err(err) => (atoms::error(), err).encode(env),
            })
            .collect();
        Ok(terms.encode(env))
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
pub(super) fn articulated_apply_updates_batch<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    items: Vec<(Term<'a>, String, Term<'a>)>,
    opts_term: Term<'a>,
) -> NifResult<Term<'a>> {
    if items.len() > MAX_BATCH_ITEMS {
        return Err(rustler::Error::BadArg);
    }
    BudgetedEnv::dirty(env, |ctx| {
        let target = TargetSchema::decode(target_term)?;
        let opts = ApplyOpts::decode(ctx, opts_term)?;
        let schema = target.schema();
        let apply_opts = target.apply_options(opts.anchor, opts.targets);
        let share_mode = match opts.encoding {
            DocEncoding::Term => ShareMode::Track,
            DocEncoding::RawJson => ShareMode::Untracked,
        };

        let mut parsed = Vec::with_capacity(items.len());
        let mut share_bases: Vec<Option<(Node<'static>, Term<'a>)>> =
            Vec::with_capacity(items.len());
        for (doc_term, state, updates_term) in items {
            let (doc, base) = match ctx.read_doc(schema, doc_term, share_mode) {
                Ok(Ok(rd)) => {
                    let base = (opts.encoding == DocEncoding::Term && rd.source == DocSource::Map)
                        .then(|| (rd.doc.clone(), doc_term));
                    (Ok(rd.doc), base)
                }
                Ok(Err(err)) => (Err(err), None),
                Err(_) => (Err("document is not valid JSON".to_owned()), None),
            };
            let updates = ctx
                .read_json_input(updates_term)
                .map_err(|_| "updates are not valid JSON".to_owned());
            share_bases.push(base);
            parsed.push(ApplyBatchItem {
                doc,
                state,
                updates,
            });
        }

        let outcomes: Vec<BatchApplyOutcome> = crate::batch_pool().install(|| {
            parsed
                .into_par_iter()
                .map(|item| {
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
                    let Some(updates_arr) = updates_val.as_array() else {
                        return BatchApplyOutcome::Error("updates must be an array".to_owned());
                    };
                    let mut updates = Vec::with_capacity(updates_arr.len());
                    for raw in updates_arr {
                        match Update::from_json(raw) {
                            Ok(u) => updates.push(u),
                            Err(err) => return BatchApplyOutcome::Conflict(err.to_string()),
                        }
                    }
                    match vdoc.apply_updates(&updates, &apply_opts) {
                        ApplyResult::Ok {
                            doc: after_doc,
                            id_list: after_ids,
                        } => {
                            let rendered = match render_html_for_mode(
                                &target,
                                &after_doc,
                                opts.html_mode,
                                opts.skip_first_override.as_ref(),
                            ) {
                                Ok(rendered) => rendered,
                                Err(err) => return BatchApplyOutcome::Error(err),
                            };
                            BatchApplyOutcome::Applied(Box::new(AppliedDoc {
                                doc: after_doc,
                                state: after_ids.save_compact_json_string(),
                                rendered,
                            }))
                        }
                        ApplyResult::Conflict { reason } => BatchApplyOutcome::Conflict(reason),
                        _ => BatchApplyOutcome::Error("unexpected apply result".to_owned()),
                    }
                })
                .collect()
        });

        let terms: Vec<Term<'a>> = outcomes
            .into_iter()
            .zip(share_bases)
            .map(|(outcome, base)| match outcome {
                BatchApplyOutcome::Applied(applied) => {
                    let before = base
                        .as_ref()
                        .map(|(before_doc, before_term)| (before_doc, *before_term, Base::Read));
                    let doc_term = encode_doc_unlimited(env, &applied.doc, before, opts.encoding);
                    encode_applied_payload(env, doc_term, applied.state, applied.rendered, None)
                }
                BatchApplyOutcome::Conflict(reason) => encode_conflict(env, reason),
                BatchApplyOutcome::Error(err) => (atoms::error(), err).encode(env),
            })
            .collect();
        Ok(terms.encode(env))
    })
}
