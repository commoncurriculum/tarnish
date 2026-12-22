//! Schema-agnostic articulated XML, edit-to-updates, atomic update replay, and opaque
//! document handle NIFs backed by `tarnish-articulated` and `tarnish-html`.

use rayon::prelude::*;
use rustler::{Encoder, Env, NifResult, Resource, ResourceArc, Term};
use tarnish::{Node, Value, json};
use tarnish_articulated::{
    ApplyResult, EditResult, IdList, XmlOptions, apply_updates_atomic, to_xml, updates_from_edit,
};
use tarnish_html::DynamicHtml;

use crate::html::{HtmlResource, JsonInput};
use crate::prosemirror::SchemaResource;
use crate::term::{Reader, Unread, Writer};

rustler::atoms! {
    ok,
    error,
    conflict,
}

pub struct ArticulatedDocResource {
    pub doc: Node<'static>,
    pub id_list: IdList,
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
    if state.len() > crate::LIGHT.weight {
        return Ok(crate::dirty(env));
    }
    crate::light(env, || {
        let mut reader = Reader::new(crate::LIGHT.weight);
        let input = read_light!(
            env,
            JsonInput::read(&mut reader, doc_term, crate::LIGHT.weight)
        );
        Ok(do_open(env, &schema.0, input, state))
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_open_dirty<'a>(
    env: Env<'a>,
    schema: ResourceArc<SchemaResource>,
    doc_term: Term<'a>,
    state: &str,
) -> NifResult<Term<'a>> {
    let mut reader = Reader::new(usize::MAX);
    let Ok(input) = JsonInput::read(&mut reader, doc_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    Ok(do_open(env, &schema.0, input, state))
}

fn do_open<'a>(env: Env<'a>, schema: &tarnish::Schema, input: JsonInput, state: &str) -> Term<'a> {
    let result = input.into_value().and_then(|val| {
        let doc = Node::from_json(schema, &val).map_err(|e| e.to_string())?;
        let id_list = IdList::from_compact_json_str(state).map_err(|e| e.to_string())?;
        Ok(ArticulatedDocResource { doc, id_list })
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
    managed_attrs: Term<'a>,
) -> NifResult<Term<'a>> {
    if handle.doc.content().size() > crate::LIGHT.weight {
        return Ok(crate::dirty(env));
    }
    crate::light(env, || {
        let mut reader = Reader::new(crate::LIGHT.weight);
        let opts_val = read_light!(env, reader.read(managed_attrs));
        Ok(do_doc_to_xml(env, &handle, &opts_val))
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_doc_to_xml_dirty<'a>(
    env: Env<'a>,
    handle: ResourceArc<ArticulatedDocResource>,
    managed_attrs: Term<'a>,
) -> NifResult<Term<'a>> {
    let mut reader = Reader::new(usize::MAX);
    let Ok(opts_val) = reader.read(managed_attrs) else {
        return Err(rustler::Error::BadArg);
    };
    Ok(do_doc_to_xml(env, &handle, &opts_val))
}

fn do_doc_to_xml<'a>(env: Env<'a>, handle: &ArticulatedDocResource, opts_val: &Value) -> Term<'a> {
    let opts = XmlOptions::from_json(Some(opts_val));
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
    if handle.doc.content().size() > crate::LIGHT.weight {
        return Ok(crate::dirty(env));
    }
    crate::light(env, || {
        let mut reader = Reader::new(crate::LIGHT.weight);
        let edit_input = read_light!(
            env,
            JsonInput::read(&mut reader, edit_term, crate::LIGHT.weight)
        );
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
    if handle.doc.content().size() > crate::LIGHT.weight {
        return Ok(crate::dirty(env));
    }
    crate::light(env, || {
        let mut reader = Reader::new(crate::LIGHT.weight);
        let updates_input = read_light!(
            env,
            JsonInput::read(&mut reader, updates_term, crate::LIGHT.weight)
        );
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
            ResourceArc::new(ArticulatedDocResource { doc, id_list }),
        )
            .encode(env),
        ApplyResult::Conflict { reason } => (conflict(), reason).encode(env),
    }
}

#[rustler::nif]
fn articulated_doc_to_html<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    handle: ResourceArc<ArticulatedDocResource>,
) -> Term<'a> {
    if handle.doc.content().size() > crate::LIGHT.weight {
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
    skip_first: std::collections::HashMap<String, usize>,
) -> Term<'a> {
    if handle.doc.content().size() > crate::LIGHT.weight {
        return crate::dirty(env);
    }
    crate::light(env, || {
        do_doc_children_to_html(env, &html.0, &handle, &skip_first)
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_doc_children_to_html_dirty<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    handle: ResourceArc<ArticulatedDocResource>,
    skip_first: std::collections::HashMap<String, usize>,
) -> Term<'a> {
    do_doc_children_to_html(env, &html.0, &handle, &skip_first)
}

fn do_doc_children_to_html<'a>(
    env: Env<'a>,
    html: &DynamicHtml,
    handle: &ArticulatedDocResource,
    skip_first: &std::collections::HashMap<String, usize>,
) -> Term<'a> {
    let result: tarnish::Result<Vec<Option<String>>> = (0..handle.doc.child_count())
        .map(|i| {
            let child = handle.doc.child(i)?;
            if child.node_type().is_leaf() {
                return Ok(None);
            }
            let skip = skip_first
                .get(child.node_type().name())
                .copied()
                .unwrap_or(0);
            let rendered = if skip == 0 {
                html.to_html_fragment(child.content())?
            } else if skip >= child.child_count() {
                String::new()
            } else {
                let tail: Vec<Node<'static>> = (skip..child.child_count())
                    .map(|j| child.child(j))
                    .collect::<tarnish::Result<_>>()?;
                let frag = tarnish::Fragment::from_array(tail);
                html.to_html_fragment(&frag)?
            };
            Ok(Some(rendered))
        })
        .collect();
    match result {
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
    if handle.doc.content().size() > crate::LIGHT.weight {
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
        let val = handle.doc.to_json().to_value();
        let mut writer = Writer::new(env);
        writer.write(&val)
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
    managed_attrs: Term<'a>,
) -> NifResult<Term<'a>> {
    crate::light(env, || {
        let mut reader = Reader::new(crate::LIGHT.weight);
        let doc_input = read_light!(
            env,
            JsonInput::read(&mut reader, doc_term, crate::LIGHT.weight)
        );
        let opts_val = read_light!(env, reader.read(managed_attrs));
        Ok(run_to_xml(env, &schema.0, doc_input, state, &opts_val))
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_to_xml_dirty<'a>(
    env: Env<'a>,
    schema: ResourceArc<SchemaResource>,
    doc_term: Term<'a>,
    state: &str,
    managed_attrs: Term<'a>,
) -> NifResult<Term<'a>> {
    let mut reader = Reader::new(usize::MAX);
    let Ok(doc_input) = JsonInput::read(&mut reader, doc_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    let Ok(opts_val) = reader.read(managed_attrs) else {
        return Err(rustler::Error::BadArg);
    };
    Ok(run_to_xml(env, &schema.0, doc_input, state, &opts_val))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_to_xml_batch<'a>(
    env: Env<'a>,
    schema: ResourceArc<SchemaResource>,
    items: Vec<(Term<'a>, String)>,
    managed_attrs: Term<'a>,
) -> NifResult<Term<'a>> {
    let mut reader = Reader::new(usize::MAX);
    let Ok(opts_val) = reader.read(managed_attrs) else {
        return Err(rustler::Error::BadArg);
    };
    let opts = XmlOptions::from_json(Some(&opts_val));

    let mut decoded = Vec::with_capacity(items.len());
    for (doc_term, state) in items {
        let Ok(doc_input) = JsonInput::read(&mut reader, doc_term, usize::MAX) else {
            return Err(rustler::Error::BadArg);
        };
        decoded.push((doc_input, state));
    }

    let s = &schema.0;
    let results: Vec<Result<String, String>> = decoded
        .into_par_iter()
        .map(|(doc_input, state)| {
            let doc_val = doc_input.into_value()?;
            let doc = Node::from_json(s, &doc_val).map_err(|e| e.to_string())?;
            let id_list = IdList::from_compact_json_str(&state).map_err(|e| e.to_string())?;
            to_xml(&doc, &id_list, &opts).map_err(|e| e.to_string())
        })
        .collect();

    let terms: Vec<Term<'a>> = results
        .into_iter()
        .map(|res| match res {
            Ok(xml) => (ok(), xml).encode(env),
            Err(e) => (error(), e).encode(env),
        })
        .collect();
    Ok(terms.encode(env))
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
    crate::light(env, || {
        let mut reader = Reader::new(crate::LIGHT.weight);
        let doc_input = read_light!(
            env,
            JsonInput::read(&mut reader, doc_term, crate::LIGHT.weight)
        );
        let edit_input = read_light!(
            env,
            JsonInput::read(&mut reader, edit_term, crate::LIGHT.weight)
        );
        Ok(write_edit_result(
            env,
            run_edit(&schema.0, doc_input, state, edit_input, bunch_prefix),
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
    let mut reader = Reader::new(usize::MAX);
    let Ok(doc_input) = JsonInput::read(&mut reader, doc_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    let Ok(edit_input) = JsonInput::read(&mut reader, edit_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    Ok(write_edit_result(
        env,
        run_edit(&schema.0, doc_input, state, edit_input, bunch_prefix),
    ))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_updates_from_edit_batch<'a>(
    env: Env<'a>,
    schema: ResourceArc<SchemaResource>,
    items: Vec<(Term<'a>, String, Term<'a>, String)>,
) -> NifResult<Term<'a>> {
    let mut reader = Reader::new(usize::MAX);
    let mut decoded = Vec::with_capacity(items.len());
    for (doc_term, state, edit_term, prefix) in items {
        let Ok(doc_input) = JsonInput::read(&mut reader, doc_term, usize::MAX) else {
            return Err(rustler::Error::BadArg);
        };
        let Ok(edit_input) = JsonInput::read(&mut reader, edit_term, usize::MAX) else {
            return Err(rustler::Error::BadArg);
        };
        decoded.push((doc_input, state, edit_input, prefix));
    }

    let s = &schema.0;
    let results: Vec<Result<Value, String>> = decoded
        .into_par_iter()
        .map(|(doc_input, state, edit_input, prefix)| {
            run_edit(s, doc_input, &state, edit_input, &prefix)
        })
        .collect();

    let terms: Vec<Term<'a>> = results
        .into_iter()
        .map(|res| write_edit_result(env, res))
        .collect();
    Ok(terms.encode(env))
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
    crate::light(env, || {
        let mut reader = Reader::new(crate::LIGHT.weight);
        let doc_input = read_light!(
            env,
            JsonInput::read(&mut reader, doc_term, crate::LIGHT.weight)
        );
        let updates_input = read_light!(
            env,
            JsonInput::read(&mut reader, updates_term, crate::LIGHT.weight)
        );
        Ok(write_edit_result(
            env,
            run_apply(
                &schema.0,
                None,
                doc_input,
                state,
                updates_input,
                require_anchor,
                raw_json,
            ),
        ))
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
    let mut reader = Reader::new(usize::MAX);
    let Ok(doc_input) = JsonInput::read(&mut reader, doc_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    let Ok(updates_input) = JsonInput::read(&mut reader, updates_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    Ok(write_edit_result(
        env,
        run_apply(
            &schema.0,
            None,
            doc_input,
            state,
            updates_input,
            require_anchor,
            raw_json,
        ),
    ))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_apply_updates_batch<'a>(
    env: Env<'a>,
    schema: ResourceArc<SchemaResource>,
    items: Vec<(Term<'a>, String, Term<'a>)>,
    require_anchor: bool,
    raw_json: bool,
) -> NifResult<Term<'a>> {
    let mut reader = Reader::new(usize::MAX);
    let mut decoded = Vec::with_capacity(items.len());
    for (doc_term, state, updates_term) in items {
        let Ok(doc_input) = JsonInput::read(&mut reader, doc_term, usize::MAX) else {
            return Err(rustler::Error::BadArg);
        };
        let Ok(updates_input) = JsonInput::read(&mut reader, updates_term, usize::MAX) else {
            return Err(rustler::Error::BadArg);
        };
        decoded.push((doc_input, state, updates_input));
    }

    let s = &schema.0;
    let results: Vec<Result<Value, String>> = decoded
        .into_par_iter()
        .map(|(doc_input, state, updates_input)| {
            run_apply(
                s,
                None,
                doc_input,
                &state,
                updates_input,
                require_anchor,
                raw_json,
            )
        })
        .collect();

    let terms: Vec<Term<'a>> = results
        .into_iter()
        .map(|res| write_edit_result(env, res))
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
    crate::light(env, || {
        let mut reader = Reader::new(crate::LIGHT.weight);
        let doc_input = read_light!(
            env,
            JsonInput::read(&mut reader, doc_term, crate::LIGHT.weight)
        );
        let updates_input = read_light!(
            env,
            JsonInput::read(&mut reader, updates_term, crate::LIGHT.weight)
        );
        Ok(write_edit_result(
            env,
            run_apply(
                html.0.schema(),
                Some(&html.0),
                doc_input,
                state,
                updates_input,
                require_anchor,
                raw_json,
            ),
        ))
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
    let mut reader = Reader::new(usize::MAX);
    let Ok(doc_input) = JsonInput::read(&mut reader, doc_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    let Ok(updates_input) = JsonInput::read(&mut reader, updates_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    Ok(write_edit_result(
        env,
        run_apply(
            html.0.schema(),
            Some(&html.0),
            doc_input,
            state,
            updates_input,
            require_anchor,
            raw_json,
        ),
    ))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_apply_updates_with_html_batch<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    items: Vec<(Term<'a>, String, Term<'a>)>,
    require_anchor: bool,
    raw_json: bool,
) -> NifResult<Term<'a>> {
    let mut reader = Reader::new(usize::MAX);
    let mut decoded = Vec::with_capacity(items.len());
    for (doc_term, state, updates_term) in items {
        let Ok(doc_input) = JsonInput::read(&mut reader, doc_term, usize::MAX) else {
            return Err(rustler::Error::BadArg);
        };
        let Ok(updates_input) = JsonInput::read(&mut reader, updates_term, usize::MAX) else {
            return Err(rustler::Error::BadArg);
        };
        decoded.push((doc_input, state, updates_input));
    }

    let engine = &html.0;
    let s = engine.schema();
    let results: Vec<Result<Value, String>> = decoded
        .into_par_iter()
        .map(|(doc_input, state, updates_input)| {
            run_apply(
                s,
                Some(engine),
                doc_input,
                &state,
                updates_input,
                require_anchor,
                raw_json,
            )
        })
        .collect();

    let terms: Vec<Term<'a>> = results
        .into_iter()
        .map(|res| write_edit_result(env, res))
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

fn run_to_xml<'a>(
    env: Env<'a>,
    schema: &tarnish::Schema,
    doc_input: JsonInput,
    state: &str,
    opts_val: &Value,
) -> Term<'a> {
    let opts = XmlOptions::from_json(Some(opts_val));
    let res = doc_input.into_value().and_then(|doc_val| {
        Node::from_json(schema, &doc_val)
            .and_then(|doc| {
                IdList::from_compact_json_str(state).and_then(|ids| to_xml(&doc, &ids, &opts))
            })
            .map_err(|e| e.to_string())
    });
    match res {
        Ok(xml) => (ok(), xml).encode(env),
        Err(err) => (error(), err).encode(env),
    }
}

fn run_edit(
    schema: &tarnish::Schema,
    doc_input: JsonInput,
    state: &str,
    edit_input: JsonInput,
    bunch_prefix: &str,
) -> Result<Value, String> {
    let doc_val = doc_input.into_value()?;
    let edit_val = edit_input.into_value()?;
    let doc = Node::from_json(schema, &doc_val).map_err(|e| e.to_string())?;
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

fn run_apply(
    schema: &tarnish::Schema,
    html: Option<&DynamicHtml>,
    doc_input: JsonInput,
    state: &str,
    updates_input: JsonInput,
    require_anchor: bool,
    raw_json: bool,
) -> Result<Value, String> {
    let doc_val = doc_input.into_value()?;
    let updates_val = updates_input.into_value()?;
    let doc = Node::from_json(schema, &doc_val).map_err(|e| e.to_string())?;
    let id_list = IdList::from_compact_json_str(state).map_err(|e| e.to_string())?;
    let updates = updates_val
        .as_array()
        .ok_or_else(|| "updates must be an array".to_owned())?;

    match apply_updates_atomic(updates, doc, id_list, require_anchor) {
        ApplyResult::Ok {
            doc: after,
            id_list: after_ids,
        } => {
            let doc_json = if raw_json {
                Value::String(after.to_json().to_string().into())
            } else {
                after.to_json().to_value()
            };
            let mut out = json::Map::new();
            out.insert(
                "proseMirror".into(),
                json::json!({
                    "json": doc_json,
                    "articulatedState": after_ids.save_compact_json_string()
                }),
            );
            if let Some(engine) = html {
                let rendered = engine.to_html(&after).map_err(|e| e.to_string())?;
                out.insert("html".into(), Value::String(rendered.into()));
            }
            Ok(Value::Object(out))
        }
        ApplyResult::Conflict { reason } => Ok(json::json!({
            "conflict": reason
        })),
    }
}
