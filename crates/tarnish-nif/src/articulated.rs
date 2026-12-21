//! Schema-agnostic articulated XML, edit-to-updates, and atomic update replay NIFs backed
//! by `tarnish-articulated` and `tarnish-html`.

use rayon::prelude::*;
use rustler::{Encoder, Env, NifResult, ResourceArc, Term};
use tarnish::{Node, Value, json};
use tarnish_articulated::{
    ApplyResult, EditResult, IdList, XmlOptions, apply_updates_atomic, to_xml, updates_from_edit,
};
use tarnish_html::DynamicHtml;

use crate::html::HtmlResource;
use crate::prosemirror::SchemaResource;
use crate::term::{Reader, Writer};

rustler::atoms! {
    ok,
    error,
}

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
        let doc_val = match reader.read(doc_term) {
            Ok(v) => v,
            Err(crate::term::Unread::Heavy) => return Ok(crate::dirty(env)),
            Err(crate::term::Unread::NotJson) => return Err(rustler::Error::BadArg),
        };
        let opts_val = match reader.read(managed_attrs) {
            Ok(v) => v,
            Err(crate::term::Unread::Heavy) => return Ok(crate::dirty(env)),
            Err(crate::term::Unread::NotJson) => return Err(rustler::Error::BadArg),
        };
        Ok(run_to_xml(env, &schema.0, &doc_val, state, &opts_val))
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
    let Ok(doc_val) = reader.read(doc_term) else {
        return Err(rustler::Error::BadArg);
    };
    let Ok(opts_val) = reader.read(managed_attrs) else {
        return Err(rustler::Error::BadArg);
    };
    Ok(run_to_xml(env, &schema.0, &doc_val, state, &opts_val))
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
        let Ok(doc_val) = reader.read(doc_term) else {
            return Err(rustler::Error::BadArg);
        };
        decoded.push((doc_val, state));
    }

    let s = &schema.0;
    let results: Vec<Result<String, String>> = decoded
        .par_iter()
        .map(|(doc_val, state)| {
            let doc = Node::from_json(s, doc_val).map_err(|e| e.to_string())?;
            let id_list = IdList::from_compact_json_str(state).map_err(|e| e.to_string())?;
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
        let doc_val = match reader.read(doc_term) {
            Ok(v) => v,
            Err(crate::term::Unread::Heavy) => return Ok(crate::dirty(env)),
            Err(crate::term::Unread::NotJson) => return Err(rustler::Error::BadArg),
        };
        let edit_val = match reader.read(edit_term) {
            Ok(v) => v,
            Err(crate::term::Unread::Heavy) => return Ok(crate::dirty(env)),
            Err(crate::term::Unread::NotJson) => return Err(rustler::Error::BadArg),
        };
        Ok(write_edit_result(
            env,
            run_edit(&schema.0, &doc_val, state, &edit_val, bunch_prefix),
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
    let Ok(doc_val) = reader.read(doc_term) else {
        return Err(rustler::Error::BadArg);
    };
    let Ok(edit_val) = reader.read(edit_term) else {
        return Err(rustler::Error::BadArg);
    };
    Ok(write_edit_result(
        env,
        run_edit(&schema.0, &doc_val, state, &edit_val, bunch_prefix),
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
        let Ok(doc_val) = reader.read(doc_term) else {
            return Err(rustler::Error::BadArg);
        };
        let Ok(edit_val) = reader.read(edit_term) else {
            return Err(rustler::Error::BadArg);
        };
        decoded.push((doc_val, state, edit_val, prefix));
    }

    let s = &schema.0;
    let results: Vec<Result<Value, String>> = decoded
        .par_iter()
        .map(|(doc_val, state, edit_val, prefix)| run_edit(s, doc_val, state, edit_val, prefix))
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
) -> NifResult<Term<'a>> {
    crate::light(env, || {
        let mut reader = Reader::new(crate::LIGHT.weight);
        let doc_val = match reader.read(doc_term) {
            Ok(v) => v,
            Err(crate::term::Unread::Heavy) => return Ok(crate::dirty(env)),
            Err(crate::term::Unread::NotJson) => return Err(rustler::Error::BadArg),
        };
        let updates_val = match reader.read(updates_term) {
            Ok(v) => v,
            Err(crate::term::Unread::Heavy) => return Ok(crate::dirty(env)),
            Err(crate::term::Unread::NotJson) => return Err(rustler::Error::BadArg),
        };
        Ok(write_edit_result(
            env,
            run_apply(
                &schema.0,
                None,
                &doc_val,
                state,
                &updates_val,
                require_anchor,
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
) -> NifResult<Term<'a>> {
    let mut reader = Reader::new(usize::MAX);
    let Ok(doc_val) = reader.read(doc_term) else {
        return Err(rustler::Error::BadArg);
    };
    let Ok(updates_val) = reader.read(updates_term) else {
        return Err(rustler::Error::BadArg);
    };
    Ok(write_edit_result(
        env,
        run_apply(
            &schema.0,
            None,
            &doc_val,
            state,
            &updates_val,
            require_anchor,
        ),
    ))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_apply_updates_batch<'a>(
    env: Env<'a>,
    schema: ResourceArc<SchemaResource>,
    items: Vec<(Term<'a>, String, Term<'a>)>,
    require_anchor: bool,
) -> NifResult<Term<'a>> {
    let mut reader = Reader::new(usize::MAX);
    let mut decoded = Vec::with_capacity(items.len());
    for (doc_term, state, updates_term) in items {
        let Ok(doc_val) = reader.read(doc_term) else {
            return Err(rustler::Error::BadArg);
        };
        let Ok(updates_val) = reader.read(updates_term) else {
            return Err(rustler::Error::BadArg);
        };
        decoded.push((doc_val, state, updates_val));
    }

    let s = &schema.0;
    let results: Vec<Result<Value, String>> = decoded
        .par_iter()
        .map(|(doc_val, state, updates_val)| {
            run_apply(s, None, doc_val, state, updates_val, require_anchor)
        })
        .collect();

    let terms: Vec<Term<'a>> = results
        .into_iter()
        .map(|res| write_edit_result(env, res))
        .collect();
    Ok(terms.encode(env))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_apply_updates_with_html<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    doc_term: Term<'a>,
    state: &str,
    updates_term: Term<'a>,
    require_anchor: bool,
) -> NifResult<Term<'a>> {
    let mut reader = Reader::new(usize::MAX);
    let Ok(doc_val) = reader.read(doc_term) else {
        return Err(rustler::Error::BadArg);
    };
    let Ok(updates_val) = reader.read(updates_term) else {
        return Err(rustler::Error::BadArg);
    };
    Ok(write_edit_result(
        env,
        run_apply(
            html.0.schema(),
            Some(&html.0),
            &doc_val,
            state,
            &updates_val,
            require_anchor,
        ),
    ))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn articulated_apply_updates_with_html_batch<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    items: Vec<(Term<'a>, String, Term<'a>)>,
    require_anchor: bool,
) -> NifResult<Term<'a>> {
    let mut reader = Reader::new(usize::MAX);
    let mut decoded = Vec::with_capacity(items.len());
    for (doc_term, state, updates_term) in items {
        let Ok(doc_val) = reader.read(doc_term) else {
            return Err(rustler::Error::BadArg);
        };
        let Ok(updates_val) = reader.read(updates_term) else {
            return Err(rustler::Error::BadArg);
        };
        decoded.push((doc_val, state, updates_val));
    }

    let engine = &html.0;
    let s = engine.schema();
    let results: Vec<Result<Value, String>> = decoded
        .par_iter()
        .map(|(doc_val, state, updates_val)| {
            run_apply(s, Some(engine), doc_val, state, updates_val, require_anchor)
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
    doc_val: &Value,
    state: &str,
    opts_val: &Value,
) -> Term<'a> {
    let opts = XmlOptions::from_json(Some(opts_val));
    match Node::from_json(schema, doc_val).and_then(|doc| {
        IdList::from_compact_json_str(state).and_then(|ids| to_xml(&doc, &ids, &opts))
    }) {
        Ok(xml) => (ok(), xml).encode(env),
        Err(err) => (error(), err.to_string()).encode(env),
    }
}

fn run_edit(
    schema: &tarnish::Schema,
    doc_val: &Value,
    state: &str,
    edit_val: &Value,
    bunch_prefix: &str,
) -> Result<Value, String> {
    let doc = Node::from_json(schema, doc_val).map_err(|e| e.to_string())?;
    let id_list = IdList::from_compact_json_str(state).map_err(|e| e.to_string())?;
    match updates_from_edit(doc, id_list, edit_val, bunch_prefix) {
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
    doc_val: &Value,
    state: &str,
    updates_val: &Value,
    require_anchor: bool,
) -> Result<Value, String> {
    let doc = Node::from_json(schema, doc_val).map_err(|e| e.to_string())?;
    let id_list = IdList::from_compact_json_str(state).map_err(|e| e.to_string())?;
    let updates = updates_val
        .as_array()
        .ok_or_else(|| "updates must be an array".to_owned())?;

    match apply_updates_atomic(updates, doc, id_list, require_anchor) {
        ApplyResult::Ok {
            doc: after,
            id_list: after_ids,
        } => {
            let mut out = json::Map::new();
            out.insert(
                "proseMirror".into(),
                json::json!({
                    "json": after.to_json().to_value(),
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
