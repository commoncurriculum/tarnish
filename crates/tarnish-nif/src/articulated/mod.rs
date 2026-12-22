//! Schema-agnostic articulated NIFs (`IdList`, XML serialization, edits, atomic replay, and
//! opaque document handles) sharing [`crate::prosemirror`]'s light/dirty scheduling discipline.

mod batch;
mod codec;

use rustler::{Encoder, Env, NifResult, ResourceArc, Term};
use tarnish_articulated::{ApplyResult, ArticulatedPolicy, IdList, XmlOptions};

use crate::html::JsonInput;
use crate::prosemirror::{Answer, Limits, Unanswered, dirty, normal, within};
use crate::share::Base;
use crate::term::Reader;
use codec::{
    ApplyOpts, ArticulatedDocResource, DocEncoding, DocSource, HtmlMode, RenderedHtml, ShareMode,
    TargetSchema, apply_result_to_term, atoms, check_apply_budget, check_doc_budget,
    check_html_budget, decode_managed_attrs_override, encode_doc_limited, encode_edit_result,
    read_doc, render_html_for_mode, verify_handle_schema,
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
    normal(env, |limits| {
        do_open(env, target_term, doc_term, state, limits)
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_open_dirty<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    doc_term: Term<'a>,
    state: &str,
) -> NifResult<Term<'a>> {
    dirty(|limits| do_open(env, target_term, doc_term, state, limits))
}

fn do_open<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    doc_term: Term<'a>,
    state: &str,
    limits: &Limits,
) -> Answer<'a> {
    let target = TargetSchema::decode(target_term)?;
    within(state.len(), limits.read)?;
    let read = match read_doc(target.schema(), doc_term, limits.read, ShareMode::Track)? {
        Ok(read) => read,
        Err(err) => return Ok((atoms::error(), err).encode(env)),
    };
    let id_list = match IdList::from_compact_json_str(state) {
        Ok(ids) => ids,
        Err(err) => return Ok((atoms::error(), err.to_string()).encode(env)),
    };
    if id_list.len() != read.doc.content().size() {
        return Ok((
            atoms::error(),
            format!(
                "the document has {} character ids for {} positions",
                id_list.len(),
                read.doc.content().size()
            ),
        )
            .encode(env));
    }
    let handle = ResourceArc::new(ArticulatedDocResource {
        doc: read.doc,
        id_list,
    });
    Ok((atoms::ok(), handle).encode(env))
}

#[rustler::nif]
fn articulated_doc_to_html<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    handle: ResourceArc<ArticulatedDocResource>,
    opts_term: Term<'a>,
) -> NifResult<Term<'a>> {
    normal(env, |limits| {
        do_doc_to_html(env, target_term, &handle, opts_term, limits)
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_doc_to_html_dirty<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    handle: ResourceArc<ArticulatedDocResource>,
    opts_term: Term<'a>,
) -> NifResult<Term<'a>> {
    dirty(|limits| do_doc_to_html(env, target_term, &handle, opts_term, limits))
}

fn do_doc_to_html<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    handle: &ArticulatedDocResource,
    opts_term: Term<'a>,
    limits: &Limits,
) -> Answer<'a> {
    let target = TargetSchema::decode(target_term)?;
    if let Err(err) = verify_handle_schema(&target, handle) {
        return Ok((atoms::error(), err).encode(env));
    }
    check_html_budget(&handle.doc, limits)?;
    let opts = ApplyOpts::decode(opts_term, limits)?;
    let mode = match opts.html_mode {
        HtmlMode::None => HtmlMode::Full,
        other => other,
    };
    match render_html_for_mode(
        &target,
        &handle.doc,
        mode,
        opts.skip_first_override.as_ref(),
    ) {
        Ok(RenderedHtml::Full(html)) => Ok((atoms::ok(), html).encode(env)),
        Ok(RenderedHtml::Children(list)) => Ok((atoms::ok(), list).encode(env)),
        Ok(RenderedHtml::None) => Ok((atoms::error(), "invalid HTML mode").encode(env)),
        Err(err) => Ok((atoms::error(), err).encode(env)),
    }
}

#[rustler::nif]
fn articulated_doc_dump<'a>(
    env: Env<'a>,
    handle: ResourceArc<ArticulatedDocResource>,
    raw_json: bool,
) -> NifResult<Term<'a>> {
    normal(env, |limits| do_doc_dump(env, &handle, raw_json, limits))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_doc_dump_dirty<'a>(
    env: Env<'a>,
    handle: ResourceArc<ArticulatedDocResource>,
    raw_json: bool,
) -> NifResult<Term<'a>> {
    dirty(|limits| do_doc_dump(env, &handle, raw_json, limits))
}

fn do_doc_dump<'a>(
    env: Env<'a>,
    handle: &ArticulatedDocResource,
    raw_json: bool,
    limits: &Limits,
) -> Answer<'a> {
    check_doc_budget(&handle.doc, &handle.id_list, limits)?;
    let encoding = if raw_json {
        DocEncoding::RawJson
    } else {
        DocEncoding::Term
    };
    let doc_term = encode_doc_limited(env, &handle.doc, None, encoding, limits.write)?;
    let state = handle.id_list.save_compact_json_string();
    within(state.len(), limits.write)?;
    Ok((doc_term, state).encode(env))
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
    normal(env, |limits| {
        do_to_xml(
            env,
            target_term,
            doc_or_handle,
            state_term,
            managed_override_term,
            limits,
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
    dirty(|limits| {
        do_to_xml(
            env,
            target_term,
            doc_or_handle,
            state_term,
            managed_override_term,
            limits,
        )
    })
}

fn do_to_xml<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    doc_or_handle: Term<'a>,
    state_term: Term<'a>,
    managed_override_term: Term<'a>,
    limits: &Limits,
) -> Answer<'a> {
    let target = TargetSchema::decode(target_term)?;
    let override_opts = decode_managed_attrs_override(managed_override_term, limits)?;
    let default_opts = XmlOptions::default();
    let xml_opts = override_opts
        .as_ref()
        .or_else(|| target.policy().map(ArticulatedPolicy::xml_opts))
        .unwrap_or(&default_opts);

    if let Ok(handle) = doc_or_handle.decode::<ResourceArc<ArticulatedDocResource>>() {
        if let Err(err) = verify_handle_schema(&target, &handle) {
            return Ok((atoms::error(), err).encode(env));
        }
        check_doc_budget(&handle.doc, &handle.id_list, limits)?;
        return Ok(
            match tarnish_articulated::to_xml(&handle.doc, &handle.id_list, xml_opts) {
                Ok(xml) => (atoms::ok(), xml).encode(env),
                Err(err) => (atoms::error(), err.to_string()).encode(env),
            },
        );
    }

    let state = state_term
        .decode::<&str>()
        .map_err(|_| Unanswered::BadArg)?;
    within(state.len(), limits.read)?;
    let read = match read_doc(
        target.schema(),
        doc_or_handle,
        limits.read,
        ShareMode::Untracked,
    )? {
        Ok(read) => read,
        Err(err) => return Ok((atoms::error(), err).encode(env)),
    };
    let id_list = match IdList::from_compact_json_str(state) {
        Ok(ids) => ids,
        Err(err) => return Ok((atoms::error(), err.to_string()).encode(env)),
    };
    check_doc_budget(&read.doc, &id_list, limits)?;
    Ok(
        match tarnish_articulated::to_xml(&read.doc, &id_list, xml_opts) {
            Ok(xml) => (atoms::ok(), xml).encode(env),
            Err(err) => (atoms::error(), err.to_string()).encode(env),
        },
    )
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
    normal(env, |limits| {
        do_updates_from_edit(
            env,
            target_term,
            doc_or_handle,
            state_term,
            edit_term,
            bunch_prefix,
            limits,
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
    dirty(|limits| {
        do_updates_from_edit(
            env,
            target_term,
            doc_or_handle,
            state_term,
            edit_term,
            bunch_prefix,
            limits,
        )
    })
}

fn do_updates_from_edit<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    doc_or_handle: Term<'a>,
    state_term: Term<'a>,
    edit_term: Term<'a>,
    bunch_prefix: &str,
    limits: &Limits,
) -> Answer<'a> {
    let target = TargetSchema::decode(target_term)?;
    let edit_opts = target.edit_options();
    let mut reader = Reader::new(limits.read);
    let edit_input = JsonInput::read(&mut reader, edit_term, limits.read)?;

    if let Ok(handle) = doc_or_handle.decode::<ResourceArc<ArticulatedDocResource>>() {
        if let Err(err) = verify_handle_schema(&target, &handle) {
            return Ok((atoms::error(), err).encode(env));
        }
        check_doc_budget(&handle.doc, &handle.id_list, limits)?;
        let edit_val = match edit_input.into_value() {
            Ok(val) => val,
            Err(err) => return Ok((atoms::error(), err).encode(env)),
        };
        let result = tarnish_articulated::updates_from_edit(
            &handle.doc,
            &handle.id_list,
            &edit_val,
            bunch_prefix,
            &edit_opts,
        );
        return encode_edit_result(env, result, limits.write);
    }

    let state = state_term
        .decode::<&str>()
        .map_err(|_| Unanswered::BadArg)?;
    within(state.len(), limits.read)?;
    let read = match read_doc(
        target.schema(),
        doc_or_handle,
        limits.read,
        ShareMode::Untracked,
    )? {
        Ok(read) => read,
        Err(err) => return Ok((atoms::error(), err).encode(env)),
    };
    let id_list = match IdList::from_compact_json_str(state) {
        Ok(ids) => ids,
        Err(err) => return Ok((atoms::error(), err.to_string()).encode(env)),
    };
    check_doc_budget(&read.doc, &id_list, limits)?;
    let edit_val = match edit_input.into_value() {
        Ok(val) => val,
        Err(err) => return Ok((atoms::error(), err).encode(env)),
    };
    let result = tarnish_articulated::updates_from_edit(
        &read.doc,
        &id_list,
        &edit_val,
        bunch_prefix,
        &edit_opts,
    );
    encode_edit_result(env, result, limits.write)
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
    normal(env, |limits| {
        do_apply_updates(
            env,
            target_term,
            doc_or_handle,
            state_term,
            updates_term,
            opts_term,
            limits,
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
    dirty(|limits| {
        do_apply_updates(
            env,
            target_term,
            doc_or_handle,
            state_term,
            updates_term,
            opts_term,
            limits,
        )
    })
}

fn do_apply_updates<'a>(
    env: Env<'a>,
    target_term: Term<'a>,
    doc_or_handle: Term<'a>,
    state_term: Term<'a>,
    updates_term: Term<'a>,
    opts_term: Term<'a>,
    limits: &Limits,
) -> Answer<'a> {
    let target = TargetSchema::decode(target_term)?;
    let opts = ApplyOpts::decode(opts_term, limits)?;
    let apply_opts = target.apply_options(opts.anchor, opts.targets);

    let mut reader = Reader::new(limits.read);
    let updates_input = JsonInput::read(&mut reader, updates_term, limits.read)?;

    if let Ok(handle) = doc_or_handle.decode::<ResourceArc<ArticulatedDocResource>>() {
        if let Err(err) = verify_handle_schema(&target, &handle) {
            return Ok((atoms::error(), err).encode(env));
        }
        check_doc_budget(&handle.doc, &handle.id_list, limits)?;
        if opts.html_mode != HtmlMode::None {
            check_html_budget(&handle.doc, limits)?;
        }
        let updates_val = match updates_input.into_value() {
            Ok(val) => val,
            Err(err) => return Ok((atoms::error(), err).encode(env)),
        };
        let Some(updates) = updates_val.as_array() else {
            return Ok((atoms::error(), "updates must be an array").encode(env));
        };
        check_apply_budget(&handle.doc, &handle.id_list, updates.len(), limits)?;
        let result = tarnish_articulated::apply_updates_atomic(
            updates,
            &handle.doc,
            &handle.id_list,
            &apply_opts,
        );
        // Handle-only update mode (when html == :none and return_handle == true) returns
        // `{:ok, new_handle}` or `{:conflict, reason}` cleanly for handle-to-handle pipelines.
        if opts.html_mode == HtmlMode::None && opts.return_handle == codec::HandleReturn::Include {
            return Ok(match result {
                ApplyResult::Ok { doc, id_list } => (
                    atoms::ok(),
                    ResourceArc::new(ArticulatedDocResource { doc, id_list }),
                )
                    .encode(env),
                ApplyResult::Conflict { reason } => (atoms::conflict(), reason).encode(env),
                _ => (atoms::error(), "unexpected apply result").encode(env),
            });
        }
        return apply_result_to_term(env, &target, None, result, &opts, limits);
    }

    let state = state_term
        .decode::<&str>()
        .map_err(|_| Unanswered::BadArg)?;
    within(state.len(), limits.read)?;
    let share_mode = match opts.encoding {
        DocEncoding::Term => ShareMode::Track,
        DocEncoding::RawJson => ShareMode::Untracked,
    };
    let read = match read_doc(target.schema(), doc_or_handle, limits.read, share_mode)? {
        Ok(read) => read,
        Err(err) => return Ok((atoms::error(), err).encode(env)),
    };
    let id_list = match IdList::from_compact_json_str(state) {
        Ok(ids) => ids,
        Err(err) => return Ok((atoms::error(), err.to_string()).encode(env)),
    };
    check_doc_budget(&read.doc, &id_list, limits)?;
    if opts.html_mode != HtmlMode::None {
        check_html_budget(&read.doc, limits)?;
    }

    let updates_val = match updates_input.into_value() {
        Ok(val) => val,
        Err(err) => return Ok((atoms::error(), err).encode(env)),
    };
    let Some(updates) = updates_val.as_array() else {
        return Ok((atoms::error(), "updates must be an array").encode(env));
    };
    check_apply_budget(&read.doc, &id_list, updates.len(), limits)?;
    let result =
        tarnish_articulated::apply_updates_atomic(updates, &read.doc, &id_list, &apply_opts);
    let before = (read.source == DocSource::Map).then_some((&read.doc, doc_or_handle, Base::Read));
    apply_result_to_term(env, &target, before, result, &opts, limits)
}
