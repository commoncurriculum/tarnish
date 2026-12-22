//! Parallel batch NIF implementations running on [`crate::batch_pool`] (never Rayon's global pool).

use rayon::iter::{IntoParallelIterator, ParallelIterator};
use rustler::{Encoder, Env, NifResult, Term};
use tarnish::Node;
use tarnish_articulated::{ApplyResult, EditResult, IdList, XmlOptions};

use super::codec::{
    ApplyOpts, RenderedHtml, ShareMode, TargetSchema, atoms, decode_managed_attrs_override,
    encode_applied_payload, encode_conflict, encode_doc_unlimited, encode_edit_result, read_doc,
    render_html_for_mode,
};
use crate::html::JsonInput;
use crate::prosemirror::DIRTY;
use crate::term::Reader;

struct XmlBatchItem {
    doc: Result<Node<'static>, String>,
    state: String,
}

struct EditBatchItem {
    doc: Result<Node<'static>, String>,
    state: String,
    edit: JsonInput,
    bunch_prefix: String,
}

struct ApplyBatchItem {
    doc: Result<Node<'static>, String>,
    state: String,
    updates: JsonInput,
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
    let target = TargetSchema::decode(target_term).map_err(|_| rustler::Error::BadArg)?;
    let override_opts = decode_managed_attrs_override(managed_override_term, &DIRTY)
        .map_err(|_| rustler::Error::BadArg)?;
    let default_opts = XmlOptions::default();
    let xml_opts = override_opts
        .as_ref()
        .or_else(|| target.policy().map(|p| &p.xml_opts))
        .unwrap_or(&default_opts);

    let schema = target.schema();
    let mut parsed = Vec::with_capacity(items.len());
    for (doc_term, state) in items {
        let doc = read_doc(schema, doc_term, usize::MAX, ShareMode::Untracked)
            .map_err(|_| rustler::Error::BadArg)?
            .map(|rd| rd.doc);
        parsed.push(XmlBatchItem { doc, state });
    }

    let results: Vec<Result<String, String>> = crate::batch_pool().install(|| {
        parsed
            .into_par_iter()
            .map(|item| {
                let doc = item.doc?;
                let id_list =
                    IdList::from_compact_json_str(&item.state).map_err(|err| err.to_string())?;
                tarnish_articulated::to_xml(&doc, &id_list, xml_opts).map_err(|err| err.to_string())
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
}

#[rustler::nif(schedule = "DirtyCpu")]
pub(super) fn articulated_updates_from_edit_batch<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    items: Vec<(Term<'a>, String, Term<'a>, String)>,
) -> NifResult<Term<'a>> {
    let target = TargetSchema::decode(target_term).map_err(|_| rustler::Error::BadArg)?;
    let schema = target.schema();
    let edit_opts = target.edit_options();

    let mut reader = Reader::new(usize::MAX);
    let mut parsed = Vec::with_capacity(items.len());
    for (doc_term, state, edit_term, bunch_prefix) in items {
        let doc = read_doc(schema, doc_term, usize::MAX, ShareMode::Untracked)
            .map_err(|_| rustler::Error::BadArg)?
            .map(|rd| rd.doc);
        let edit = JsonInput::read(&mut reader, edit_term, usize::MAX)
            .map_err(|_| rustler::Error::BadArg)?;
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
                let id_list =
                    IdList::from_compact_json_str(&item.state).map_err(|err| err.to_string())?;
                let edit_val = item.edit.into_value()?;
                Ok(tarnish_articulated::updates_from_edit(
                    &doc,
                    &id_list,
                    &edit_val,
                    &item.bunch_prefix,
                    &edit_opts,
                ))
            })
            .collect()
    });

    let terms: Vec<Term<'a>> = results
        .into_iter()
        .map(|res| match res {
            Ok(edit_res) => encode_edit_result(env, edit_res),
            Err(err) => (atoms::error(), err).encode(env),
        })
        .collect();
    Ok(terms.encode(env))
}

#[rustler::nif(schedule = "DirtyCpu")]
pub(super) fn articulated_apply_updates_batch<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    items: Vec<(Term<'a>, String, Term<'a>)>,
    opts_term: Term<'a>,
) -> NifResult<Term<'a>> {
    let target = TargetSchema::decode(target_term).map_err(|_| rustler::Error::BadArg)?;
    let opts = ApplyOpts::decode(opts_term, &DIRTY).map_err(|_| rustler::Error::BadArg)?;
    let schema = target.schema();
    let apply_opts = target.apply_options(opts.anchor, opts.targets);

    let mut reader = Reader::new(usize::MAX);
    let mut parsed = Vec::with_capacity(items.len());
    for (doc_term, state, updates_term) in items {
        let doc = read_doc(schema, doc_term, usize::MAX, ShareMode::Untracked)
            .map_err(|_| rustler::Error::BadArg)?
            .map(|rd| rd.doc);
        let updates = JsonInput::read(&mut reader, updates_term, usize::MAX)
            .map_err(|_| rustler::Error::BadArg)?;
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
                let updates_val = match item.updates.into_value() {
                    Ok(val) => val,
                    Err(err) => return BatchApplyOutcome::Error(err),
                };
                let Some(updates) = updates_val.as_array() else {
                    return BatchApplyOutcome::Error("updates must be an array".to_owned());
                };
                match tarnish_articulated::apply_updates_atomic(
                    updates,
                    &doc,
                    &id_list,
                    &apply_opts,
                ) {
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
        .map(|outcome| match outcome {
            BatchApplyOutcome::Applied(applied) => {
                let (doc_term, _base) = encode_doc_unlimited(env, &applied.doc, opts.encoding);
                encode_applied_payload(env, doc_term, applied.state, applied.rendered, None)
            }
            BatchApplyOutcome::Conflict(reason) => encode_conflict(env, reason),
            BatchApplyOutcome::Error(err) => (atoms::error(), err).encode(env),
        })
        .collect();
    Ok(terms.encode(env))
}
