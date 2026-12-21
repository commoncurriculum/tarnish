//! Schema-agnostic articulated XML NIFs backed by `tarnish-articulated`.

use rayon::prelude::*;
use rustler::{Encoder, Env, NifResult, ResourceArc, Term};
use tarnish::Node;
use tarnish_articulated::{IdList, XmlOptions, to_xml};

use crate::prosemirror::SchemaResource;
use crate::term::Reader;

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

fn run_to_xml<'a>(
    env: Env<'a>,
    schema: &tarnish::Schema,
    doc_val: &tarnish::Value,
    state: &str,
    opts_val: &tarnish::Value,
) -> Term<'a> {
    let opts = XmlOptions::from_json(Some(opts_val));
    match Node::from_json(schema, doc_val).and_then(|doc| {
        IdList::from_compact_json_str(state).and_then(|ids| to_xml(&doc, &ids, &opts))
    }) {
        Ok(xml) => (ok(), xml).encode(env),
        Err(err) => (error(), err.to_string()).encode(env),
    }
}
