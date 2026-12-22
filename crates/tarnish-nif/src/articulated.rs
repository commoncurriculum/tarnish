//! Schema-agnostic articulated XML, edit-to-updates, atomic update replay, and opaque
//! document handle NIFs backed by `tarnish-articulated` and `tarnish-html`.

use std::collections::HashMap;

use rayon::prelude::*;
use rustler::{Binary, Encoder, Env, NifResult, Resource, ResourceArc, Term, TermType};
use tarnish::{Change, Node, Value, json};
use tarnish_articulated::{
    ApplyResult, EditResult, IdList, XmlOptions, apply_updates_atomic, to_xml, updates_from_edit,
};
use tarnish_html::DynamicHtml;

use crate::html::{HtmlResource, JsonInput};
use crate::prosemirror::SchemaResource;
use crate::share::{self, Base};
use crate::term::{Reader, Unread, Writer};
use crate::view;
use crate::xml_direct::{self, DirectOutcome};

/// Light-call read/write weight limits matching `prosemirror.rs`, so normal card stacks stay on
/// the caller's scheduler without bouncing to a dirty CPU scheduler.
const NORMAL_READ: usize = 100_000;
const NORMAL_WRITE: usize = 150_000;

rustler::atoms! {
    ok,
    error,
    conflict,
}

pub struct ArticulatedDocResource {
    pub doc: Node<'static>,
    pub id_list: IdList,
    pub base: Base,
}

#[rustler::resource_impl]
impl Resource for ArticulatedDocResource {}

macro_rules! read_light {
    ($env:expr, $expr:expr) => {
        match $expr {
            Ok(v) => v,
            Err(Unread::Heavy) => return Ok(crate::dirty($env)),
            Err(Unread::NotJson) => return Err(rustler::Error::BadArg),
        }
    };
}

/// Decode a ProseMirror `Node` directly from an Elixir map in place (`view::read` when
/// `track_share` is true for `share::json`, or `view::read_untracked` otherwise), or from a
/// raw JSON binary string.
fn read_doc_mode<'a>(
    schema: &tarnish::Schema,
    term: Term<'a>,
    limit: usize,
    track_share: bool,
) -> Result<Result<Node<'static>, String>, Unread> {
    if term.get_type() == TermType::Binary {
        let bytes = Binary::from_term(term)
            .map_err(|_| Unread::NotJson)?
            .as_slice();
        if bytes.len() > limit {
            return Err(Unread::Heavy);
        }
        let Ok(s) = std::str::from_utf8(bytes) else {
            return Err(Unread::NotJson);
        };
        let res = json::from_str(s)
            .map_err(|_| "invalid JSON".to_owned())
            .and_then(|val| Node::from_json(schema, &val).map_err(|e| e.to_string()));
        return Ok(res);
    }
    let res = if track_share {
        view::read(term, limit, |json| Node::from_json(schema, json))?
    } else {
        view::read_untracked(term, limit, |json| Node::from_json(schema, json))?
    };
    Ok(res.map_err(|e| e.to_string()))
}

fn read_doc<'a>(
    schema: &tarnish::Schema,
    term: Term<'a>,
    limit: usize,
) -> Result<Result<Node<'static>, String>, Unread> {
    read_doc_mode(schema, term, limit, true)
}

fn read_doc_untracked<'a>(
    schema: &tarnish::Schema,
    term: Term<'a>,
    limit: usize,
) -> Result<Result<Node<'static>, String>, Unread> {
    read_doc_mode(schema, term, limit, false)
}

/// Write a `Node` back to an Elixir term, structurally sharing unmodified sub-maps from
/// `before_term` whenever possible, or writing directly from `NodeRef` via `Writer::fields`.
fn write_doc_term<'a>(
    env: Env<'a>,
    next_doc: &Node<'static>,
    before_doc: Option<&Node<'static>>,
    before_term: Option<Term<'a>>,
    base: Base,
    raw_json: bool,
    write_limit: usize,
) -> Result<Term<'a>, share::TooBig> {
    if raw_json {
        return Ok(next_doc.to_json().to_string().encode(env));
    }
    if let (Some(before), Some(before_map)) = (before_doc, before_term)
        && before_map.get_type() != TermType::Binary
    {
        return share::json(
            env,
            &Change::whole(next_doc.clone()),
            Some(before.view()),
            before_map,
            base,
            write_limit,
        );
    }
    let mut writer = Writer::new(env);
    Ok(writer.fields(next_doc.view()))
}

fn render_children_html(
    html: &DynamicHtml,
    doc: &Node<'static>,
    skip_first: &HashMap<String, usize>,
) -> tarnish::Result<Vec<Option<String>>> {
    (0..doc.child_count())
        .map(|i| {
            let child = doc.child(i)?;
            if child.node_type().is_leaf() {
                return Ok(None);
            }
            let skip = skip_first
                .get(child.node_type().name())
                .copied()
                .unwrap_or(0);
            let rendered = if skip >= child.child_count() {
                String::new()
            } else {
                html.to_html_fragment_from(child.content(), skip)?
            };
            Ok(Some(rendered))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Opaque handle pipeline (light-first; falls back to DirtyCpu for large docs)
// ---------------------------------------------------------------------------

#[rustler::nif]
fn articulated_open<'a>(
    env: Env<'a>,
    schema: ResourceArc<SchemaResource>,
    doc_term: Term<'a>,
    state: &str,
) -> NifResult<Term<'a>> {
    if state.len() > NORMAL_READ {
        return Ok(crate::dirty(env));
    }
    crate::light(env, || {
        let doc_res = read_light!(env, read_doc(&schema.0, doc_term, NORMAL_READ));
        Ok(finish_open(env, doc_res, state))
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_open_dirty<'a>(
    env: Env<'a>,
    schema: ResourceArc<SchemaResource>,
    doc_term: Term<'a>,
    state: &str,
) -> NifResult<Term<'a>> {
    let Ok(doc_res) = read_doc(&schema.0, doc_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    Ok(finish_open(env, doc_res, state))
}

fn finish_open<'a>(env: Env<'a>, doc_res: Result<Node<'static>, String>, state: &str) -> Term<'a> {
    let result = doc_res.and_then(|doc| {
        let id_list = IdList::from_compact_json_str(state).map_err(|e| e.to_string())?;
        Ok(ArticulatedDocResource {
            doc,
            id_list,
            base: Base::Read,
        })
    });
    match result {
        Ok(res) => (ok(), ResourceArc::new(res)).encode(env),
        Err(msg) => (error(), msg).encode(env),
    }
}

#[rustler::nif]
fn articulated_doc_to_xml<'a>(
    env: Env<'a>,
    handle: ResourceArc<ArticulatedDocResource>,
    managed_attrs: HashMap<String, Vec<String>>,
) -> Term<'a> {
    if handle.doc.content().size() > NORMAL_READ {
        return crate::dirty(env);
    }
    crate::light(env, || {
        let opts = XmlOptions::from_map(managed_attrs);
        match to_xml(&handle.doc, &handle.id_list, &opts) {
            Ok(xml) => (ok(), xml).encode(env),
            Err(err) => (error(), err.to_string()).encode(env),
        }
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_doc_to_xml_dirty<'a>(
    env: Env<'a>,
    handle: ResourceArc<ArticulatedDocResource>,
    managed_attrs: HashMap<String, Vec<String>>,
) -> Term<'a> {
    let opts = XmlOptions::from_map(managed_attrs);
    match to_xml(&handle.doc, &handle.id_list, &opts) {
        Ok(xml) => (ok(), xml).encode(env),
        Err(err) => (error(), err.to_string()).encode(env),
    }
}

#[rustler::nif]
fn articulated_doc_updates_from_edit<'a>(
    env: Env<'a>,
    handle: ResourceArc<ArticulatedDocResource>,
    edit_term: Term<'a>,
    bunch_prefix: &str,
) -> NifResult<Term<'a>> {
    if handle.doc.content().size() > NORMAL_READ {
        return Ok(crate::dirty(env));
    }
    crate::light(env, || {
        let mut reader = Reader::new(NORMAL_READ);
        let edit_input = read_light!(env, JsonInput::read(&mut reader, edit_term, NORMAL_READ));
        Ok(do_doc_edit(env, &handle, edit_input, bunch_prefix))
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_doc_updates_from_edit_dirty<'a>(
    env: Env<'a>,
    handle: ResourceArc<ArticulatedDocResource>,
    edit_term: Term<'a>,
    bunch_prefix: &str,
) -> NifResult<Term<'a>> {
    let mut reader = Reader::new(usize::MAX);
    let Ok(edit_input) = JsonInput::read(&mut reader, edit_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    Ok(do_doc_edit(env, &handle, edit_input, bunch_prefix))
}

fn do_doc_edit<'a>(
    env: Env<'a>,
    handle: &ArticulatedDocResource,
    edit_input: JsonInput,
    bunch_prefix: &str,
) -> Term<'a> {
    let res = edit_input.into_value().map(|edit_val| {
        match updates_from_edit(
            handle.doc.clone(),
            handle.id_list.clone(),
            &edit_val,
            bunch_prefix,
        ) {
            EditResult::Ok { updates, new_ids } => json::json!({
                "updates": updates,
                "newIds": new_ids
            }),
            EditResult::Refused { reason } => json::json!({
                "refused": reason
            }),
        }
    });
    write_edit_result(env, res)
}

#[rustler::nif]
fn articulated_doc_apply_updates<'a>(
    env: Env<'a>,
    handle: ResourceArc<ArticulatedDocResource>,
    updates_term: Term<'a>,
    require_anchor: bool,
) -> NifResult<Term<'a>> {
    if handle.doc.content().size() > NORMAL_READ {
        return Ok(crate::dirty(env));
    }
    crate::light(env, || {
        let mut reader = Reader::new(NORMAL_READ);
        let updates_input =
            read_light!(env, JsonInput::read(&mut reader, updates_term, NORMAL_READ));
        Ok(do_doc_apply(env, &handle, updates_input, require_anchor))
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_doc_apply_updates_dirty<'a>(
    env: Env<'a>,
    handle: ResourceArc<ArticulatedDocResource>,
    updates_term: Term<'a>,
    require_anchor: bool,
) -> NifResult<Term<'a>> {
    let mut reader = Reader::new(usize::MAX);
    let Ok(updates_input) = JsonInput::read(&mut reader, updates_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    Ok(do_doc_apply(env, &handle, updates_input, require_anchor))
}

fn do_doc_apply<'a>(
    env: Env<'a>,
    handle: &ArticulatedDocResource,
    updates_input: JsonInput,
    require_anchor: bool,
) -> Term<'a> {
    let updates_val = match updates_input.into_value() {
        Ok(v) => v,
        Err(e) => return (error(), e).encode(env),
    };
    let Some(updates) = updates_val.as_array() else {
        return (error(), "updates must be an array").encode(env);
    };
    match apply_updates_atomic(
        updates,
        handle.doc.clone(),
        handle.id_list.clone(),
        require_anchor,
    ) {
        ApplyResult::Ok { doc, id_list } => (
            ok(),
            ResourceArc::new(ArticulatedDocResource {
                doc,
                id_list,
                base: Base::Written,
            }),
        )
            .encode(env),
        ApplyResult::Conflict { reason } => (conflict(), reason).encode(env),
    }
}

#[rustler::nif]
#[allow(clippy::too_many_arguments)]
fn articulated_doc_apply_updates_with_children_html<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    handle: ResourceArc<ArticulatedDocResource>,
    updates_term: Term<'a>,
    before_term: Term<'a>,
    skip_first: HashMap<String, usize>,
    require_anchor: bool,
    raw_json: bool,
) -> NifResult<Term<'a>> {
    if handle.doc.content().size() > NORMAL_READ {
        return Ok(crate::dirty(env));
    }
    crate::light(env, || {
        let mut reader = Reader::new(NORMAL_READ);
        let updates_input =
            read_light!(env, JsonInput::read(&mut reader, updates_term, NORMAL_READ));
        let outcome =
            run_apply_from_handle(&handle, &html.0, &skip_first, updates_input, require_anchor);
        match finish_applied_term(
            env,
            outcome,
            Some(before_term),
            handle.base,
            raw_json,
            true,
            NORMAL_WRITE,
        ) {
            Ok(term) => Ok(term),
            Err(share::TooBig) => Ok(crate::dirty(env)),
        }
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
#[allow(clippy::too_many_arguments)]
fn articulated_doc_apply_updates_with_children_html_dirty<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    handle: ResourceArc<ArticulatedDocResource>,
    updates_term: Term<'a>,
    before_term: Term<'a>,
    skip_first: HashMap<String, usize>,
    require_anchor: bool,
    raw_json: bool,
) -> NifResult<Term<'a>> {
    let mut reader = Reader::new(usize::MAX);
    let Ok(updates_input) = JsonInput::read(&mut reader, updates_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    let outcome =
        run_apply_from_handle(&handle, &html.0, &skip_first, updates_input, require_anchor);
    Ok(finish_applied_term(
        env,
        outcome,
        Some(before_term),
        handle.base,
        raw_json,
        true,
        usize::MAX,
    )
    .expect("unlimited write limit"))
}

#[rustler::nif]
fn articulated_doc_to_html<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    handle: ResourceArc<ArticulatedDocResource>,
) -> Term<'a> {
    if handle.doc.content().size() > NORMAL_READ {
        return crate::dirty(env);
    }
    crate::light(env, || match html.0.to_html(&handle.doc) {
        Ok(rendered) => (ok(), rendered).encode(env),
        Err(err) => (error(), err.to_string()).encode(env),
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_doc_to_html_dirty<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    handle: ResourceArc<ArticulatedDocResource>,
) -> Term<'a> {
    match html.0.to_html(&handle.doc) {
        Ok(rendered) => (ok(), rendered).encode(env),
        Err(err) => (error(), err.to_string()).encode(env),
    }
}

#[rustler::nif]
fn articulated_doc_children_to_html<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    handle: ResourceArc<ArticulatedDocResource>,
    skip_first: HashMap<String, usize>,
) -> Term<'a> {
    if handle.doc.content().size() > NORMAL_READ {
        return crate::dirty(env);
    }
    crate::light(env, || {
        match render_children_html(&html.0, &handle.doc, &skip_first) {
            Ok(rendered) => (ok(), rendered).encode(env),
            Err(err) => (error(), err.to_string()).encode(env),
        }
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_doc_children_to_html_dirty<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    handle: ResourceArc<ArticulatedDocResource>,
    skip_first: HashMap<String, usize>,
) -> Term<'a> {
    match render_children_html(&html.0, &handle.doc, &skip_first) {
        Ok(rendered) => (ok(), rendered).encode(env),
        Err(err) => (error(), err.to_string()).encode(env),
    }
}

#[rustler::nif]
fn articulated_doc_dump<'a>(
    env: Env<'a>,
    handle: ResourceArc<ArticulatedDocResource>,
    raw_json: bool,
) -> Term<'a> {
    if handle.doc.content().size() > NORMAL_WRITE {
        return crate::dirty(env);
    }
    crate::light(env, || do_doc_dump(env, &handle, raw_json))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_doc_dump_dirty<'a>(
    env: Env<'a>,
    handle: ResourceArc<ArticulatedDocResource>,
    raw_json: bool,
) -> Term<'a> {
    do_doc_dump(env, &handle, raw_json)
}

fn do_doc_dump<'a>(env: Env<'a>, handle: &ArticulatedDocResource, raw_json: bool) -> Term<'a> {
    let state = handle.id_list.save_compact_json_string();
    let doc_term = if raw_json {
        handle.doc.to_json().to_string().encode(env)
    } else {
        let mut writer = Writer::new(env);
        writer.fields(handle.doc.view())
    };
    (doc_term, state).encode(env)
}

// ---------------------------------------------------------------------------
// Stateless NIFs (accept either Elixir maps or raw JSON binary strings)
// ---------------------------------------------------------------------------

#[rustler::nif]
fn articulated_to_xml<'a>(
    env: Env<'a>,
    schema: ResourceArc<SchemaResource>,
    doc_term: Term<'a>,
    state: &str,
    managed_attrs: HashMap<String, Vec<String>>,
) -> NifResult<Term<'a>> {
    if state.len() > NORMAL_READ {
        return Ok(crate::dirty(env));
    }
    crate::light(env, || {
        let opts = XmlOptions::from_map(managed_attrs);
        if doc_term.get_type() == TermType::Map
            && let Ok(id_list) = IdList::from_compact_json_str(state)
        {
            match xml_direct::try_to_xml(env, &schema.0, doc_term, &id_list, &opts, NORMAL_READ) {
                DirectOutcome::Ok(xml) => return Ok((ok(), xml).encode(env)),
                DirectOutcome::Heavy => return Ok(crate::dirty(env)),
                DirectOutcome::Fallback => {}
            }
        }
        let doc_res = read_light!(env, read_doc_untracked(&schema.0, doc_term, NORMAL_READ));
        Ok(finish_to_xml(env, doc_res, state, &opts))
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_to_xml_dirty<'a>(
    env: Env<'a>,
    schema: ResourceArc<SchemaResource>,
    doc_term: Term<'a>,
    state: &str,
    managed_attrs: HashMap<String, Vec<String>>,
) -> NifResult<Term<'a>> {
    let opts = XmlOptions::from_map(managed_attrs);
    if doc_term.get_type() == TermType::Map
        && let Ok(id_list) = IdList::from_compact_json_str(state)
        && let DirectOutcome::Ok(xml) =
            xml_direct::try_to_xml(env, &schema.0, doc_term, &id_list, &opts, usize::MAX)
    {
        return Ok((ok(), xml).encode(env));
    }
    let Ok(doc_res) = read_doc_untracked(&schema.0, doc_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    Ok(finish_to_xml(env, doc_res, state, &opts))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_to_xml_batch<'a>(
    env: Env<'a>,
    schema: ResourceArc<SchemaResource>,
    items: Vec<(Term<'a>, String)>,
    managed_attrs: HashMap<String, Vec<String>>,
) -> NifResult<Term<'a>> {
    let opts = XmlOptions::from_map(managed_attrs);
    let s = &schema.0;

    // For small/medium batches or direct-serializable maps, run direct map->XML without building Chunks.
    let mut terms: Vec<Option<Term<'a>>> = vec![None; items.len()];
    let mut fallback: Vec<(usize, Result<Node<'static>, String>, String)> = Vec::new();

    for (idx, (doc_term, state)) in items.into_iter().enumerate() {
        if doc_term.get_type() == TermType::Map
            && let Ok(id_list) = IdList::from_compact_json_str(&state)
            && let DirectOutcome::Ok(xml) =
                xml_direct::try_to_xml(env, s, doc_term, &id_list, &opts, usize::MAX)
        {
            terms[idx] = Some((ok(), xml).encode(env));
            continue;
        }
        let Ok(doc_res) = read_doc_untracked(s, doc_term, usize::MAX) else {
            return Err(rustler::Error::BadArg);
        };
        fallback.push((idx, doc_res, state));
    }

    if !fallback.is_empty() {
        let results: Vec<(usize, Result<String, String>)> = fallback
            .into_par_iter()
            .map(|(idx, doc_res, state)| {
                let res = doc_res.and_then(|doc| {
                    let id_list =
                        IdList::from_compact_json_str(&state).map_err(|e| e.to_string())?;
                    to_xml(&doc, &id_list, &opts).map_err(|e| e.to_string())
                });
                (idx, res)
            })
            .collect();
        for (idx, res) in results {
            terms[idx] = Some(match res {
                Ok(xml) => (ok(), xml).encode(env),
                Err(e) => (error(), e).encode(env),
            });
        }
    }

    let out: Vec<Term<'a>> = terms.into_iter().map(|t| t.expect("filled")).collect();
    Ok(out.encode(env))
}

#[rustler::nif]
fn articulated_updates_from_edit<'a>(
    env: Env<'a>,
    schema: ResourceArc<SchemaResource>,
    doc_term: Term<'a>,
    state: &str,
    edit_term: Term<'a>,
    bunch_prefix: &str,
) -> NifResult<Term<'a>> {
    if state.len() > NORMAL_READ {
        return Ok(crate::dirty(env));
    }
    crate::light(env, || {
        let doc_res = read_light!(env, read_doc_untracked(&schema.0, doc_term, NORMAL_READ));
        let mut reader = Reader::new(NORMAL_READ);
        let edit_input = read_light!(env, JsonInput::read(&mut reader, edit_term, NORMAL_READ));
        Ok(write_edit_result(
            env,
            run_edit_node(doc_res, state, edit_input, bunch_prefix),
        ))
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_updates_from_edit_dirty<'a>(
    env: Env<'a>,
    schema: ResourceArc<SchemaResource>,
    doc_term: Term<'a>,
    state: &str,
    edit_term: Term<'a>,
    bunch_prefix: &str,
) -> NifResult<Term<'a>> {
    let Ok(doc_res) = read_doc_untracked(&schema.0, doc_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    let mut reader = Reader::new(usize::MAX);
    let Ok(edit_input) = JsonInput::read(&mut reader, edit_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    Ok(write_edit_result(
        env,
        run_edit_node(doc_res, state, edit_input, bunch_prefix),
    ))
}

#[rustler::nif]
fn articulated_updates_from_edit_open<'a>(
    env: Env<'a>,
    schema: ResourceArc<SchemaResource>,
    doc_term: Term<'a>,
    state: &str,
    edit_term: Term<'a>,
    bunch_prefix: &str,
) -> NifResult<Term<'a>> {
    if state.len() > NORMAL_READ {
        return Ok(crate::dirty(env));
    }
    crate::light(env, || {
        // Track share flags so the returned handle preserves share::json pointer reuse on apply.
        let doc_res = read_light!(env, read_doc(&schema.0, doc_term, NORMAL_READ));
        let mut reader = Reader::new(NORMAL_READ);
        let edit_input = read_light!(env, JsonInput::read(&mut reader, edit_term, NORMAL_READ));
        Ok(run_edit_and_open(
            env,
            doc_res,
            state,
            edit_input,
            bunch_prefix,
        ))
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_updates_from_edit_open_dirty<'a>(
    env: Env<'a>,
    schema: ResourceArc<SchemaResource>,
    doc_term: Term<'a>,
    state: &str,
    edit_term: Term<'a>,
    bunch_prefix: &str,
) -> NifResult<Term<'a>> {
    let Ok(doc_res) = read_doc(&schema.0, doc_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    let mut reader = Reader::new(usize::MAX);
    let Ok(edit_input) = JsonInput::read(&mut reader, edit_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    Ok(run_edit_and_open(
        env,
        doc_res,
        state,
        edit_input,
        bunch_prefix,
    ))
}

fn run_edit_and_open<'a>(
    env: Env<'a>,
    doc_res: Result<Node<'static>, String>,
    state: &str,
    edit_input: JsonInput,
    bunch_prefix: &str,
) -> Term<'a> {
    let doc = match doc_res {
        Ok(d) => d,
        Err(e) => return (error(), e).encode(env),
    };
    let edit_val = match edit_input.into_value() {
        Ok(v) => v,
        Err(e) => return (error(), e).encode(env),
    };
    let id_list = match IdList::from_compact_json_str(state) {
        Ok(il) => il,
        Err(e) => return (error(), e.to_string()).encode(env),
    };
    let val = match updates_from_edit(doc.clone(), id_list.clone(), &edit_val, bunch_prefix) {
        EditResult::Ok { updates, new_ids } => json::json!({
            "updates": updates,
            "newIds": new_ids
        }),
        EditResult::Refused { reason } => json::json!({
            "refused": reason
        }),
    };
    let mut writer = Writer::new(env);
    let term = writer.write(&val);
    let handle = ResourceArc::new(ArticulatedDocResource {
        doc,
        id_list,
        base: Base::Read,
    });
    (ok(), term, handle).encode(env)
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_updates_from_edit_batch<'a>(
    env: Env<'a>,
    schema: ResourceArc<SchemaResource>,
    items: Vec<(Term<'a>, String, Term<'a>, String)>,
) -> NifResult<Term<'a>> {
    let s = &schema.0;
    let mut reader = Reader::new(usize::MAX);
    let mut decoded = Vec::with_capacity(items.len());
    for (doc_term, state, edit_term, prefix) in items {
        let Ok(doc_res) = read_doc_untracked(s, doc_term, usize::MAX) else {
            return Err(rustler::Error::BadArg);
        };
        let Ok(edit_input) = JsonInput::read(&mut reader, edit_term, usize::MAX) else {
            return Err(rustler::Error::BadArg);
        };
        decoded.push((doc_res, state, edit_input, prefix));
    }

    let results: Vec<Result<Value, String>> = decoded
        .into_par_iter()
        .map(|(doc_res, state, edit_input, prefix)| {
            run_edit_node(doc_res, &state, edit_input, &prefix)
        })
        .collect();

    let terms: Vec<Term<'a>> = results
        .into_iter()
        .map(|res| write_edit_result(env, res))
        .collect();
    Ok(terms.encode(env))
}

#[allow(clippy::large_enum_variant)]
enum AppliedOutcome {
    Applied {
        before: Node<'static>,
        after: Node<'static>,
        after_ids: IdList,
        state: String,
        html: Option<String>,
        children_html: Option<Vec<Option<String>>>,
    },
    Conflict(String),
}

fn finish_applied_term<'a>(
    env: Env<'a>,
    outcome: Result<AppliedOutcome, String>,
    before_term: Option<Term<'a>>,
    base: Base,
    raw_json: bool,
    return_handle: bool,
    write_limit: usize,
) -> Result<Term<'a>, share::TooBig> {
    match outcome {
        Err(msg) => Ok((error(), msg).encode(env)),
        Ok(AppliedOutcome::Conflict(reason)) => {
            let mut writer = Writer::new(env);
            let base_m = writer.begin_map();
            let r = writer.text(&reason);
            writer.entry("conflict", r);
            let map = writer.map(base_m);
            Ok((ok(), map).encode(env))
        }
        Ok(AppliedOutcome::Applied {
            before,
            after,
            after_ids,
            state,
            html,
            children_html,
        }) => {
            let doc_term = write_doc_term(
                env,
                &after,
                Some(&before),
                before_term,
                base,
                raw_json,
                write_limit,
            )?;
            let mut writer = Writer::new(env);
            let pm_base = writer.begin_map();
            writer.entry("json", doc_term);
            let state_term = writer.text(&state);
            writer.entry("articulatedState", state_term);
            let pm_map = writer.map(pm_base);

            let out_base = writer.begin_map();
            writer.entry("proseMirror", pm_map);
            if let Some(h) = html {
                let h_term = writer.text(&h);
                writer.entry("html", h_term);
            }
            if let Some(children) = children_html {
                let c_term = children.encode(env);
                writer.entry("childrenHtml", c_term);
            }
            let out_map = writer.map(out_base);
            if return_handle {
                let next_handle = ResourceArc::new(ArticulatedDocResource {
                    doc: after,
                    id_list: after_ids,
                    base: Base::Written,
                });
                Ok((ok(), out_map, next_handle).encode(env))
            } else {
                Ok((ok(), out_map).encode(env))
            }
        }
    }
}

fn run_apply_from_handle(
    handle: &ArticulatedDocResource,
    engine: &DynamicHtml,
    skip_first: &HashMap<String, usize>,
    updates_input: JsonInput,
    require_anchor: bool,
) -> Result<AppliedOutcome, String> {
    let updates_val = updates_input.into_value()?;
    let updates = updates_val
        .as_array()
        .ok_or_else(|| "updates must be an array".to_owned())?;
    match apply_updates_atomic(
        updates,
        handle.doc.clone(),
        handle.id_list.clone(),
        require_anchor,
    ) {
        ApplyResult::Ok {
            doc: after,
            id_list: after_ids,
        } => {
            let next_state = after_ids.save_compact_json_string();
            let c = render_children_html(engine, &after, skip_first).map_err(|e| e.to_string())?;
            Ok(AppliedOutcome::Applied {
                before: handle.doc.clone(),
                after,
                after_ids,
                state: next_state,
                html: None,
                children_html: Some(c),
            })
        }
        ApplyResult::Conflict { reason } => Ok(AppliedOutcome::Conflict(reason)),
    }
}

fn run_apply_node(
    doc_res: Result<Node<'static>, String>,
    html: Option<&DynamicHtml>,
    skip_first: Option<&HashMap<String, usize>>,
    state: &str,
    updates_input: JsonInput,
    require_anchor: bool,
) -> Result<AppliedOutcome, String> {
    let before = doc_res?;
    let updates_val = updates_input.into_value()?;
    let id_list = IdList::from_compact_json_str(state).map_err(|e| e.to_string())?;
    let updates = updates_val
        .as_array()
        .ok_or_else(|| "updates must be an array".to_owned())?;

    match apply_updates_atomic(updates, before.clone(), id_list, require_anchor) {
        ApplyResult::Ok {
            doc: after,
            id_list: after_ids,
        } => {
            let next_state = after_ids.save_compact_json_string();
            let (full_html, children_html) = match (html, skip_first) {
                (Some(engine), Some(skip)) => {
                    let c =
                        render_children_html(engine, &after, skip).map_err(|e| e.to_string())?;
                    (None, Some(c))
                }
                (Some(engine), None) => {
                    let h = engine.to_html(&after).map_err(|e| e.to_string())?;
                    (Some(h), None)
                }
                _ => (None, None),
            };
            Ok(AppliedOutcome::Applied {
                before,
                after,
                after_ids,
                state: next_state,
                html: full_html,
                children_html,
            })
        }
        ApplyResult::Conflict { reason } => Ok(AppliedOutcome::Conflict(reason)),
    }
}

#[rustler::nif]
fn articulated_apply_updates<'a>(
    env: Env<'a>,
    schema: ResourceArc<SchemaResource>,
    doc_term: Term<'a>,
    state: &str,
    updates_term: Term<'a>,
    require_anchor: bool,
    raw_json: bool,
) -> NifResult<Term<'a>> {
    if state.len() > NORMAL_READ {
        return Ok(crate::dirty(env));
    }
    crate::light(env, || {
        let doc_res = read_light!(env, read_doc(&schema.0, doc_term, NORMAL_READ));
        let mut reader = Reader::new(NORMAL_READ);
        let updates_input =
            read_light!(env, JsonInput::read(&mut reader, updates_term, NORMAL_READ));
        let outcome = run_apply_node(doc_res, None, None, state, updates_input, require_anchor);
        match finish_applied_term(
            env,
            outcome,
            Some(doc_term),
            Base::Read,
            raw_json,
            false,
            NORMAL_WRITE,
        ) {
            Ok(term) => Ok(term),
            Err(share::TooBig) => Ok(crate::dirty(env)),
        }
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_apply_updates_dirty<'a>(
    env: Env<'a>,
    schema: ResourceArc<SchemaResource>,
    doc_term: Term<'a>,
    state: &str,
    updates_term: Term<'a>,
    require_anchor: bool,
    raw_json: bool,
) -> NifResult<Term<'a>> {
    let Ok(doc_res) = read_doc(&schema.0, doc_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    let mut reader = Reader::new(usize::MAX);
    let Ok(updates_input) = JsonInput::read(&mut reader, updates_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    let outcome = run_apply_node(doc_res, None, None, state, updates_input, require_anchor);
    Ok(finish_applied_term(
        env,
        outcome,
        Some(doc_term),
        Base::Read,
        raw_json,
        false,
        usize::MAX,
    )
    .expect("unlimited write limit"))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_apply_updates_batch<'a>(
    env: Env<'a>,
    schema: ResourceArc<SchemaResource>,
    items: Vec<(Term<'a>, String, Term<'a>)>,
    require_anchor: bool,
    raw_json: bool,
) -> NifResult<Term<'a>> {
    let s = &schema.0;
    let mut reader = Reader::new(usize::MAX);
    let mut before_terms = Vec::with_capacity(items.len());
    let mut decoded = Vec::with_capacity(items.len());
    for (doc_term, state, updates_term) in items {
        let Ok(doc_res) = read_doc(s, doc_term, usize::MAX) else {
            return Err(rustler::Error::BadArg);
        };
        let Ok(updates_input) = JsonInput::read(&mut reader, updates_term, usize::MAX) else {
            return Err(rustler::Error::BadArg);
        };
        before_terms.push(doc_term);
        decoded.push((doc_res, state, updates_input));
    }

    let results: Vec<Result<AppliedOutcome, String>> = decoded
        .into_par_iter()
        .map(|(doc_res, state, updates_input)| {
            run_apply_node(doc_res, None, None, &state, updates_input, require_anchor)
        })
        .collect();

    let terms: Vec<Term<'a>> = results
        .into_iter()
        .zip(before_terms)
        .map(|(res, before_term)| {
            finish_applied_term(
                env,
                res,
                Some(before_term),
                Base::Read,
                raw_json,
                false,
                usize::MAX,
            )
            .expect("unlimited write limit")
        })
        .collect();
    Ok(terms.encode(env))
}

#[rustler::nif]
fn articulated_apply_updates_with_html<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    doc_term: Term<'a>,
    state: &str,
    updates_term: Term<'a>,
    require_anchor: bool,
    raw_json: bool,
) -> NifResult<Term<'a>> {
    if state.len() > NORMAL_READ {
        return Ok(crate::dirty(env));
    }
    crate::light(env, || {
        let doc_res = read_light!(env, read_doc(html.0.schema(), doc_term, NORMAL_READ));
        let mut reader = Reader::new(NORMAL_READ);
        let updates_input =
            read_light!(env, JsonInput::read(&mut reader, updates_term, NORMAL_READ));
        let outcome = run_apply_node(
            doc_res,
            Some(&html.0),
            None,
            state,
            updates_input,
            require_anchor,
        );
        match finish_applied_term(
            env,
            outcome,
            Some(doc_term),
            Base::Read,
            raw_json,
            false,
            NORMAL_WRITE,
        ) {
            Ok(term) => Ok(term),
            Err(share::TooBig) => Ok(crate::dirty(env)),
        }
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_apply_updates_with_html_dirty<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    doc_term: Term<'a>,
    state: &str,
    updates_term: Term<'a>,
    require_anchor: bool,
    raw_json: bool,
) -> NifResult<Term<'a>> {
    let Ok(doc_res) = read_doc(html.0.schema(), doc_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    let mut reader = Reader::new(usize::MAX);
    let Ok(updates_input) = JsonInput::read(&mut reader, updates_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    let outcome = run_apply_node(
        doc_res,
        Some(&html.0),
        None,
        state,
        updates_input,
        require_anchor,
    );
    Ok(finish_applied_term(
        env,
        outcome,
        Some(doc_term),
        Base::Read,
        raw_json,
        false,
        usize::MAX,
    )
    .expect("unlimited write limit"))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_apply_updates_with_html_batch<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    items: Vec<(Term<'a>, String, Term<'a>)>,
    require_anchor: bool,
    raw_json: bool,
) -> NifResult<Term<'a>> {
    let engine = &html.0;
    let s = engine.schema();
    let mut reader = Reader::new(usize::MAX);
    let mut before_terms = Vec::with_capacity(items.len());
    let mut decoded = Vec::with_capacity(items.len());
    for (doc_term, state, updates_term) in items {
        let Ok(doc_res) = read_doc(s, doc_term, usize::MAX) else {
            return Err(rustler::Error::BadArg);
        };
        let Ok(updates_input) = JsonInput::read(&mut reader, updates_term, usize::MAX) else {
            return Err(rustler::Error::BadArg);
        };
        before_terms.push(doc_term);
        decoded.push((doc_res, state, updates_input));
    }

    let results: Vec<Result<AppliedOutcome, String>> = decoded
        .into_par_iter()
        .map(|(doc_res, state, updates_input)| {
            run_apply_node(
                doc_res,
                Some(engine),
                None,
                &state,
                updates_input,
                require_anchor,
            )
        })
        .collect();

    let terms: Vec<Term<'a>> = results
        .into_iter()
        .zip(before_terms)
        .map(|(res, before_term)| {
            finish_applied_term(
                env,
                res,
                Some(before_term),
                Base::Read,
                raw_json,
                false,
                usize::MAX,
            )
            .expect("unlimited write limit")
        })
        .collect();
    Ok(terms.encode(env))
}

#[rustler::nif]
#[allow(clippy::too_many_arguments)]
fn articulated_apply_updates_with_children_html<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    doc_term: Term<'a>,
    state: &str,
    updates_term: Term<'a>,
    skip_first: HashMap<String, usize>,
    require_anchor: bool,
    raw_json: bool,
) -> NifResult<Term<'a>> {
    if state.len() > NORMAL_READ {
        return Ok(crate::dirty(env));
    }
    crate::light(env, || {
        let doc_res = read_light!(env, read_doc(html.0.schema(), doc_term, NORMAL_READ));
        let mut reader = Reader::new(NORMAL_READ);
        let updates_input =
            read_light!(env, JsonInput::read(&mut reader, updates_term, NORMAL_READ));
        let outcome = run_apply_node(
            doc_res,
            Some(&html.0),
            Some(&skip_first),
            state,
            updates_input,
            require_anchor,
        );
        match finish_applied_term(
            env,
            outcome,
            Some(doc_term),
            Base::Read,
            raw_json,
            false,
            NORMAL_WRITE,
        ) {
            Ok(term) => Ok(term),
            Err(share::TooBig) => Ok(crate::dirty(env)),
        }
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
#[allow(clippy::too_many_arguments)]
fn articulated_apply_updates_with_children_html_dirty<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    doc_term: Term<'a>,
    state: &str,
    updates_term: Term<'a>,
    skip_first: HashMap<String, usize>,
    require_anchor: bool,
    raw_json: bool,
) -> NifResult<Term<'a>> {
    let Ok(doc_res) = read_doc(html.0.schema(), doc_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    let mut reader = Reader::new(usize::MAX);
    let Ok(updates_input) = JsonInput::read(&mut reader, updates_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    let outcome = run_apply_node(
        doc_res,
        Some(&html.0),
        Some(&skip_first),
        state,
        updates_input,
        require_anchor,
    );
    Ok(finish_applied_term(
        env,
        outcome,
        Some(doc_term),
        Base::Read,
        raw_json,
        false,
        usize::MAX,
    )
    .expect("unlimited write limit"))
}

#[rustler::nif]
#[allow(clippy::too_many_arguments)]
fn articulated_apply_updates_with_children_html_open<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    doc_term: Term<'a>,
    state: &str,
    updates_term: Term<'a>,
    skip_first: HashMap<String, usize>,
    require_anchor: bool,
    raw_json: bool,
) -> NifResult<Term<'a>> {
    if state.len() > NORMAL_READ {
        return Ok(crate::dirty(env));
    }
    crate::light(env, || {
        let doc_res = read_light!(env, read_doc(html.0.schema(), doc_term, NORMAL_READ));
        let mut reader = Reader::new(NORMAL_READ);
        let updates_input =
            read_light!(env, JsonInput::read(&mut reader, updates_term, NORMAL_READ));
        let outcome = run_apply_node(
            doc_res,
            Some(&html.0),
            Some(&skip_first),
            state,
            updates_input,
            require_anchor,
        );
        match finish_applied_term(
            env,
            outcome,
            Some(doc_term),
            Base::Read,
            raw_json,
            true,
            NORMAL_WRITE,
        ) {
            Ok(term) => Ok(term),
            Err(share::TooBig) => Ok(crate::dirty(env)),
        }
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
#[allow(clippy::too_many_arguments)]
fn articulated_apply_updates_with_children_html_open_dirty<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    doc_term: Term<'a>,
    state: &str,
    updates_term: Term<'a>,
    skip_first: HashMap<String, usize>,
    require_anchor: bool,
    raw_json: bool,
) -> NifResult<Term<'a>> {
    let Ok(doc_res) = read_doc(html.0.schema(), doc_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    let mut reader = Reader::new(usize::MAX);
    let Ok(updates_input) = JsonInput::read(&mut reader, updates_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    let outcome = run_apply_node(
        doc_res,
        Some(&html.0),
        Some(&skip_first),
        state,
        updates_input,
        require_anchor,
    );
    Ok(finish_applied_term(
        env,
        outcome,
        Some(doc_term),
        Base::Read,
        raw_json,
        true,
        usize::MAX,
    )
    .expect("unlimited write limit"))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_apply_updates_with_children_html_batch<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    items: Vec<(Term<'a>, String, Term<'a>)>,
    skip_first: HashMap<String, usize>,
    require_anchor: bool,
    raw_json: bool,
) -> NifResult<Term<'a>> {
    let engine = &html.0;
    let s = engine.schema();
    let mut reader = Reader::new(usize::MAX);
    let mut before_terms = Vec::with_capacity(items.len());
    let mut decoded = Vec::with_capacity(items.len());
    for (doc_term, state, updates_term) in items {
        let Ok(doc_res) = read_doc(s, doc_term, usize::MAX) else {
            return Err(rustler::Error::BadArg);
        };
        let Ok(updates_input) = JsonInput::read(&mut reader, updates_term, usize::MAX) else {
            return Err(rustler::Error::BadArg);
        };
        before_terms.push(doc_term);
        decoded.push((doc_res, state, updates_input));
    }

    let results: Vec<Result<AppliedOutcome, String>> = decoded
        .into_par_iter()
        .map(|(doc_res, state, updates_input)| {
            run_apply_node(
                doc_res,
                Some(engine),
                Some(&skip_first),
                &state,
                updates_input,
                require_anchor,
            )
        })
        .collect();

    let terms: Vec<Term<'a>> = results
        .into_iter()
        .zip(before_terms)
        .map(|(res, before_term)| {
            finish_applied_term(
                env,
                res,
                Some(before_term),
                Base::Read,
                raw_json,
                false,
                usize::MAX,
            )
            .expect("unlimited write limit")
        })
        .collect();
    Ok(terms.encode(env))
}

fn write_edit_result<'a>(env: Env<'a>, res: Result<Value, String>) -> Term<'a> {
    match res {
        Ok(val) => {
            let mut writer = Writer::new(env);
            let term = writer.write(&val);
            (ok(), term).encode(env)
        }
        Err(msg) => (error(), msg).encode(env),
    }
}

fn finish_to_xml<'a>(
    env: Env<'a>,
    doc_res: Result<Node<'static>, String>,
    state: &str,
    opts: &XmlOptions,
) -> Term<'a> {
    let res = doc_res.and_then(|doc| {
        IdList::from_compact_json_str(state)
            .and_then(|ids| to_xml(&doc, &ids, opts))
            .map_err(|e| e.to_string())
    });
    match res {
        Ok(xml) => (ok(), xml).encode(env),
        Err(err) => (error(), err).encode(env),
    }
}

fn run_edit_node(
    doc_res: Result<Node<'static>, String>,
    state: &str,
    edit_input: JsonInput,
    bunch_prefix: &str,
) -> Result<Value, String> {
    let doc = doc_res?;
    let edit_val = edit_input.into_value()?;
    let id_list = IdList::from_compact_json_str(state).map_err(|e| e.to_string())?;
    match updates_from_edit(doc, id_list, &edit_val, bunch_prefix) {
        EditResult::Ok { updates, new_ids } => Ok(json::json!({
            "updates": updates,
            "newIds": new_ids
        })),
        EditResult::Refused { reason } => Ok(json::json!({
            "refused": reason
        })),
    }
}
