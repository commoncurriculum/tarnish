//! Schema-agnostic articulated NIFs (`IdList`, XML serialization, edits, atomic replay, and
//! opaque document handles) enforcing scheduler budgets via [`BudgetedEnv`] and document
//! invariants via [`ValidatedDoc`].

mod batch;
pub(crate) mod codec;

use rustler::{Env, NifResult, ResourceArc, Term};
use tarnish_articulated::{
    ApplyResult, ArticulatedPolicy, EditOp, Update, ValidatedDoc, XmlOptions,
};

use crate::budget::{BudgetedEnv, DocEncoding, DocSource, ShareMode};
use crate::prosemirror::Answer;
use crate::share::Base;
use codec::{
    ApplyOpts, ArticulatedDocResource, HandleReturn, HtmlMode, RenderedHtml, TargetSchema,
    apply_result_to_term, decode_managed_attrs_override, render_html_for_mode,
};

// ---------------------------------------------------------------------------
// Handle open / dump / HTML
// ---------------------------------------------------------------------------

#[rustler::nif]
fn articulated_open<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    doc_term: Term<'a>,
    state: &str,
) -> NifResult<Term<'a>> {
    BudgetedEnv::normal(env, |ctx| do_open(ctx, target_term, doc_term, state))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_open_dirty<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    doc_term: Term<'a>,
    state: &str,
) -> NifResult<Term<'a>> {
    BudgetedEnv::dirty(env, |ctx| do_open(ctx, target_term, doc_term, state))
}

fn do_open<'a>(
    ctx: &mut BudgetedEnv<'a>,
    target_term: Term<'a>,
    doc_term: Term<'a>,
    state: &str,
) -> Answer<'a> {
    let target = TargetSchema::decode(target_term)?;
    let read = match ctx.read_validated_doc(target.schema(), doc_term, state, ShareMode::Track)? {
        Ok(read) => read,
        Err(err) => return Ok(ctx.error(err)),
    };
    let handle = ResourceArc::new(ArticulatedDocResource { doc: read.doc });
    Ok(ctx.ok(handle))
}

#[rustler::nif]
fn articulated_doc_to_html<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    handle: ResourceArc<ArticulatedDocResource>,
    opts_term: Term<'a>,
) -> NifResult<Term<'a>> {
    BudgetedEnv::normal(env, |ctx| {
        do_doc_to_html(ctx, target_term, &handle, opts_term)
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_doc_to_html_dirty<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    handle: ResourceArc<ArticulatedDocResource>,
    opts_term: Term<'a>,
) -> NifResult<Term<'a>> {
    BudgetedEnv::dirty(env, |ctx| {
        do_doc_to_html(ctx, target_term, &handle, opts_term)
    })
}

fn do_doc_to_html<'a>(
    ctx: &mut BudgetedEnv<'a>,
    target_term: Term<'a>,
    handle: &ArticulatedDocResource,
    opts_term: Term<'a>,
) -> Answer<'a> {
    let target = TargetSchema::decode(target_term)?;
    if let Err(err) = handle.doc.verify_schema(target.schema()) {
        return Ok(ctx.error(err.to_string()));
    }
    ctx.charge_html(handle.doc.doc())?;
    let opts = ApplyOpts::decode(ctx, opts_term)?;
    let mode = match opts.html_mode {
        HtmlMode::None => HtmlMode::Full,
        other => other,
    };
    match render_html_for_mode(
        &target,
        handle.doc.doc(),
        mode,
        opts.skip_first_override.as_ref(),
    ) {
        Ok(RenderedHtml::Full(html)) => {
            let term = ctx.write_string(html)?;
            Ok(ctx.ok(term))
        }
        Ok(RenderedHtml::Children(list)) => {
            let bytes: usize = list
                .iter()
                .map(|item| item.as_ref().map_or(8, |s| s.len().saturating_add(8)))
                .fold(0usize, usize::saturating_add);
            ctx.charge_write(bytes)?;
            Ok(ctx.ok(list))
        }
        Ok(RenderedHtml::None) => Ok(ctx.error("invalid HTML mode")),
        Err(err) => Ok(ctx.error(err)),
    }
}

#[rustler::nif]
fn articulated_doc_dump<'a>(
    env: Env<'a>,
    handle: ResourceArc<ArticulatedDocResource>,
    raw_json: bool,
) -> NifResult<Term<'a>> {
    BudgetedEnv::normal(env, |ctx| do_doc_dump(ctx, &handle, raw_json))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_doc_dump_dirty<'a>(
    env: Env<'a>,
    handle: ResourceArc<ArticulatedDocResource>,
    raw_json: bool,
) -> NifResult<Term<'a>> {
    BudgetedEnv::dirty(env, |ctx| do_doc_dump(ctx, &handle, raw_json))
}

fn do_doc_dump<'a>(
    ctx: &mut BudgetedEnv<'a>,
    handle: &ArticulatedDocResource,
    raw_json: bool,
) -> Answer<'a> {
    ctx.charge_validated_doc(&handle.doc)?;
    let encoding = if raw_json {
        DocEncoding::RawJson
    } else {
        DocEncoding::Term
    };
    let doc_term = ctx.write_doc(handle.doc.doc(), None, encoding)?;
    let state = handle.doc.id_list().save_compact_json_string();
    let state_term = ctx.write_string(state)?;
    Ok(ctx.encode((doc_term, state_term)))
}

// ---------------------------------------------------------------------------
// XML serialization (accepts either handle or `(doc, state)`)
// ---------------------------------------------------------------------------

#[rustler::nif]
fn articulated_to_xml<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    doc_or_handle: Term<'a>,
    state_term: Term<'a>,
    managed_override_term: Term<'a>,
) -> NifResult<Term<'a>> {
    BudgetedEnv::normal(env, |ctx| {
        do_to_xml(
            ctx,
            target_term,
            doc_or_handle,
            state_term,
            managed_override_term,
        )
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_to_xml_dirty<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    doc_or_handle: Term<'a>,
    state_term: Term<'a>,
    managed_override_term: Term<'a>,
) -> NifResult<Term<'a>> {
    BudgetedEnv::dirty(env, |ctx| {
        do_to_xml(
            ctx,
            target_term,
            doc_or_handle,
            state_term,
            managed_override_term,
        )
    })
}

fn do_to_xml<'a>(
    ctx: &mut BudgetedEnv<'a>,
    target_term: Term<'a>,
    doc_or_handle: Term<'a>,
    state_term: Term<'a>,
    managed_override_term: Term<'a>,
) -> Answer<'a> {
    let target = TargetSchema::decode(target_term)?;
    let override_opts = decode_managed_attrs_override(ctx, managed_override_term)?;
    let default_opts = XmlOptions::default();
    let xml_opts = override_opts
        .as_ref()
        .or_else(|| target.policy().map(ArticulatedPolicy::xml_opts))
        .unwrap_or(&default_opts);

    if let Ok(handle) = doc_or_handle.decode::<ResourceArc<ArticulatedDocResource>>() {
        if let Err(err) = handle.doc.verify_schema(target.schema()) {
            return Ok(ctx.error(err.to_string()));
        }
        ctx.charge_validated_doc(&handle.doc)?;
        return match handle.doc.to_xml(xml_opts) {
            Ok(xml) => {
                let term = ctx.write_string(xml)?;
                Ok(ctx.ok(term))
            }
            Err(err) => Ok(ctx.error(err.to_string())),
        };
    }

    let state = ctx.read_str(state_term)?;
    let read = match ctx.read_validated_doc(
        target.schema(),
        doc_or_handle,
        state,
        ShareMode::Untracked,
    )? {
        Ok(read) => read,
        Err(err) => return Ok(ctx.error(err)),
    };
    match read.doc.to_xml(xml_opts) {
        Ok(xml) => {
            let term = ctx.write_string(xml)?;
            Ok(ctx.ok(term))
        }
        Err(err) => Ok(ctx.error(err.to_string())),
    }
}

// ---------------------------------------------------------------------------
// Edit -> Updates (accepts either handle or `(doc, state)`)
// ---------------------------------------------------------------------------

#[rustler::nif]
fn articulated_updates_from_edit<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    doc_or_handle: Term<'a>,
    state_term: Term<'a>,
    edit_term: Term<'a>,
    bunch_prefix: &str,
) -> NifResult<Term<'a>> {
    BudgetedEnv::normal(env, |ctx| {
        do_updates_from_edit(
            ctx,
            target_term,
            doc_or_handle,
            state_term,
            edit_term,
            bunch_prefix,
        )
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_updates_from_edit_dirty<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    doc_or_handle: Term<'a>,
    state_term: Term<'a>,
    edit_term: Term<'a>,
    bunch_prefix: &str,
) -> NifResult<Term<'a>> {
    BudgetedEnv::dirty(env, |ctx| {
        do_updates_from_edit(
            ctx,
            target_term,
            doc_or_handle,
            state_term,
            edit_term,
            bunch_prefix,
        )
    })
}

fn do_updates_from_edit<'a>(
    ctx: &mut BudgetedEnv<'a>,
    target_term: Term<'a>,
    doc_or_handle: Term<'a>,
    state_term: Term<'a>,
    edit_term: Term<'a>,
    bunch_prefix: &str,
) -> Answer<'a> {
    let target = TargetSchema::decode(target_term)?;
    let edit_opts = target.edit_options();
    let edit_input = ctx.read_json_input(edit_term)?;

    if let Ok(handle) = doc_or_handle.decode::<ResourceArc<ArticulatedDocResource>>() {
        if let Err(err) = handle.doc.verify_schema(target.schema()) {
            return Ok(ctx.error(err.to_string()));
        }
        ctx.charge_validated_doc(&handle.doc)?;
        let edit_val = match edit_input.into_value() {
            Ok(val) => val,
            Err(err) => return Ok(ctx.error(err)),
        };
        let op = match EditOp::from_json(&edit_val) {
            Ok(op) => op,
            Err(err) => {
                return ctx.write_edit_result(tarnish_articulated::EditResult::Refused {
                    reason: err.to_string(),
                });
            }
        };
        let result = handle.doc.updates_from_edit(&op, bunch_prefix, &edit_opts);
        return ctx.write_edit_result(result);
    }

    let state = ctx.read_str(state_term)?;
    let read = match ctx.read_validated_doc(
        target.schema(),
        doc_or_handle,
        state,
        ShareMode::Untracked,
    )? {
        Ok(read) => read,
        Err(err) => return Ok(ctx.error(err)),
    };
    let edit_val = match edit_input.into_value() {
        Ok(val) => val,
        Err(err) => return Ok(ctx.error(err)),
    };
    let op = match EditOp::from_json(&edit_val) {
        Ok(op) => op,
        Err(err) => {
            return ctx.write_edit_result(tarnish_articulated::EditResult::Refused {
                reason: err.to_string(),
            });
        }
    };
    let result = read.doc.updates_from_edit(&op, bunch_prefix, &edit_opts);
    ctx.write_edit_result(result)
}

// ---------------------------------------------------------------------------
// Apply Updates (unified stateless + handle + optional HTML/childrenHtml/handle return)
// ---------------------------------------------------------------------------

#[rustler::nif]
fn articulated_apply_updates<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    doc_or_handle: Term<'a>,
    state_term: Term<'a>,
    updates_term: Term<'a>,
    opts_term: Term<'a>,
) -> NifResult<Term<'a>> {
    BudgetedEnv::normal(env, |ctx| {
        do_apply_updates(
            ctx,
            target_term,
            doc_or_handle,
            state_term,
            updates_term,
            opts_term,
        )
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_apply_updates_dirty<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    doc_or_handle: Term<'a>,
    state_term: Term<'a>,
    updates_term: Term<'a>,
    opts_term: Term<'a>,
) -> NifResult<Term<'a>> {
    BudgetedEnv::dirty(env, |ctx| {
        do_apply_updates(
            ctx,
            target_term,
            doc_or_handle,
            state_term,
            updates_term,
            opts_term,
        )
    })
}

fn parse_updates(val: &tarnish::Value) -> Result<Vec<Update>, Result<String, String>> {
    let Some(arr) = val.as_array() else {
        return Err(Err("updates must be an array".to_owned()));
    };
    let mut out = Vec::with_capacity(arr.len());
    for raw in arr {
        match Update::from_json(raw) {
            Ok(update) => out.push(update),
            Err(err) => return Err(Ok(err.to_string())),
        }
    }
    Ok(out)
}

fn do_apply_updates<'a>(
    ctx: &mut BudgetedEnv<'a>,
    target_term: Term<'a>,
    doc_or_handle: Term<'a>,
    state_term: Term<'a>,
    updates_term: Term<'a>,
    opts_term: Term<'a>,
) -> Answer<'a> {
    let target = TargetSchema::decode(target_term)?;
    let opts = ApplyOpts::decode(ctx, opts_term)?;
    let apply_opts = target.apply_options(opts.anchor, opts.targets);
    let updates_input = ctx.read_json_input(updates_term)?;

    if let Ok(handle) = doc_or_handle.decode::<ResourceArc<ArticulatedDocResource>>() {
        if let Err(err) = handle.doc.verify_schema(target.schema()) {
            return Ok(ctx.error(err.to_string()));
        }
        ctx.charge_validated_doc(&handle.doc)?;
        if opts.html_mode != HtmlMode::None {
            ctx.charge_html(handle.doc.doc())?;
        }
        let updates_val = match updates_input.into_value() {
            Ok(val) => val,
            Err(err) => return Ok(ctx.error(err)),
        };
        let updates = match parse_updates(&updates_val) {
            Ok(list) => list,
            Err(Ok(conflict_reason)) => {
                return if opts.html_mode == HtmlMode::None
                    && opts.return_handle == HandleReturn::Include
                {
                    Ok(ctx.conflict_tuple(conflict_reason))
                } else {
                    Ok(ctx.conflict_map(conflict_reason))
                };
            }
            Err(Err(err_msg)) => return Ok(ctx.error(err_msg)),
        };
        ctx.charge_apply(&handle.doc, updates.len())?;
        let result = handle.doc.apply_updates(&updates, &apply_opts);
        if opts.html_mode == HtmlMode::None && opts.return_handle == HandleReturn::Include {
            return Ok(match result {
                ApplyResult::Ok { doc, id_list } => {
                    match ValidatedDoc::new(target.schema(), doc, id_list) {
                        Ok(validated) => {
                            ctx.ok(ResourceArc::new(ArticulatedDocResource { doc: validated }))
                        }
                        Err(err) => ctx.error(err.to_string()),
                    }
                }
                ApplyResult::Conflict { reason } => ctx.conflict_tuple(reason),
                _ => ctx.error("unexpected apply result"),
            });
        }
        return apply_result_to_term(ctx, &target, None, result, &opts);
    }

    let state = ctx.read_str(state_term)?;
    let share_mode = match opts.encoding {
        DocEncoding::Term => ShareMode::Track,
        DocEncoding::RawJson => ShareMode::Untracked,
    };
    let read = match ctx.read_validated_doc(target.schema(), doc_or_handle, state, share_mode)? {
        Ok(read) => read,
        Err(err) => return Ok(ctx.error(err)),
    };
    if opts.html_mode != HtmlMode::None {
        ctx.charge_html(read.doc.doc())?;
    }
    let updates_val = match updates_input.into_value() {
        Ok(val) => val,
        Err(err) => return Ok(ctx.error(err)),
    };
    let updates = match parse_updates(&updates_val) {
        Ok(list) => list,
        Err(Ok(conflict_reason)) => return Ok(ctx.conflict_map(conflict_reason)),
        Err(Err(err_msg)) => return Ok(ctx.error(err_msg)),
    };
    ctx.charge_apply(&read.doc, updates.len())?;
    let result = read.doc.apply_updates(&updates, &apply_opts);
    let before =
        (read.source == DocSource::Map).then_some((read.doc.doc(), doc_or_handle, Base::Read));
    apply_result_to_term(ctx, &target, before, result, &opts)
}
