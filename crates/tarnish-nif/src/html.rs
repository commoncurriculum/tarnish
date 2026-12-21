//! Dynamic, compile-once HTML parsing and DOM-less HTML serialization NIFs backed by
//! [`tarnish_html::DynamicHtml`].

use rayon::prelude::*;
use rustler::{Encoder, Env, NifResult, Resource, ResourceArc, Term};
use tarnish::{Node, Value, json};
use tarnish_html::DynamicHtml;

use crate::prosemirror::SchemaResource;
use crate::term::{Reader, Unread, Writer};

rustler::atoms! {
    ok,
    error,
}

pub struct HtmlResource(pub DynamicHtml);

#[rustler::resource_impl]
impl Resource for HtmlResource {}

/// Accepts either an Elixir map/list term or a raw JSON binary string so callers can skip
/// Elixir-side `Jason.decode!` and parse JSON in Rust (including in parallel inside `rayon`).
pub(crate) enum JsonInput {
    Value(Value),
    Raw(String),
}

impl JsonInput {
    pub(crate) fn read(
        reader: &mut Reader,
        term: Term<'_>,
        weight_limit: usize,
    ) -> Result<Self, Unread> {
        if let Ok(raw) = term.decode::<&str>() {
            if raw.len() > weight_limit {
                return Err(Unread::Heavy);
            }
            return Ok(Self::Raw(raw.to_owned()));
        }
        reader.read(term).map(Self::Value)
    }

    pub(crate) fn into_value(self) -> Result<Value, String> {
        match self {
            Self::Value(v) => Ok(v),
            Self::Raw(s) => json::from_str(&s).map_err(|_| "invalid JSON".to_owned()),
        }
    }
}

#[rustler::nif(schedule = "DirtyCpu")]
fn html_compile<'a>(env: Env<'a>, spec: Term<'a>) -> NifResult<Term<'a>> {
    let mut reader = Reader::new(usize::MAX);
    let Ok(input) = JsonInput::read(&mut reader, spec, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    let val = match input.into_value() {
        Ok(v) => v,
        Err(e) => return Ok((error(), e).encode(env)),
    };
    match DynamicHtml::from_json(&val) {
        Ok(compiled) => Ok((ok(), ResourceArc::new(HtmlResource(compiled))).encode(env)),
        Err(err) => Ok((error(), err.to_string()).encode(env)),
    }
}

#[rustler::nif]
fn html_schema<'a>(env: Env<'a>, html: ResourceArc<HtmlResource>) -> Term<'a> {
    ResourceArc::new(SchemaResource(html.0.schema().clone())).encode(env)
}

#[rustler::nif]
fn html_parse<'a>(env: Env<'a>, html: ResourceArc<HtmlResource>, input: &str) -> Term<'a> {
    if input.len() > 8_192 {
        return crate::dirty(env);
    }
    crate::light(env, || do_parse(env, &html.0, input))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn html_parse_dirty<'a>(env: Env<'a>, html: ResourceArc<HtmlResource>, input: &str) -> Term<'a> {
    do_parse(env, &html.0, input)
}

fn do_parse<'a>(env: Env<'a>, engine: &DynamicHtml, input: &str) -> Term<'a> {
    match engine.parse_html(input) {
        Ok(doc) => {
            let val = doc.to_json().to_value();
            let mut writer = Writer::new(env);
            let term = writer.write(&val);
            (ok(), term).encode(env)
        }
        Err(err) => (error(), err.to_string()).encode(env),
    }
}

#[rustler::nif]
fn html_serialize<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    doc_term: Term<'a>,
) -> NifResult<Term<'a>> {
    crate::light(env, || {
        let mut reader = Reader::new(crate::LIGHT.weight);
        let input = match JsonInput::read(&mut reader, doc_term, crate::LIGHT.weight) {
            Ok(v) => v,
            Err(Unread::Heavy) => return Ok(crate::dirty(env)),
            Err(Unread::NotJson) => return Err(rustler::Error::BadArg),
        };
        Ok(do_serialize(env, &html.0, input))
    })
}

#[rustler::nif(schedule = "DirtyCpu")]
fn html_serialize_dirty<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    doc_term: Term<'a>,
) -> NifResult<Term<'a>> {
    let mut reader = Reader::new(usize::MAX);
    let Ok(input) = JsonInput::read(&mut reader, doc_term, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    Ok(do_serialize(env, &html.0, input))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn html_serialize_batch<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    docs: Vec<Term<'a>>,
) -> NifResult<Term<'a>> {
    let mut reader = Reader::new(usize::MAX);
    let mut inputs = Vec::with_capacity(docs.len());
    for term in docs {
        let Ok(input) = JsonInput::read(&mut reader, term, usize::MAX) else {
            return Err(rustler::Error::BadArg);
        };
        inputs.push(input);
    }

    let engine = &html.0;
    let results: Vec<Result<String, String>> = inputs
        .into_par_iter()
        .map(|input| {
            let val = input.into_value()?;
            let doc = Node::from_json(engine.schema(), &val).map_err(|e| e.to_string())?;
            engine.to_html(&doc).map_err(|e| e.to_string())
        })
        .collect();

    let terms: Vec<Term<'a>> = results
        .into_iter()
        .map(|res| match res {
            Ok(s) => (ok(), s).encode(env),
            Err(e) => (error(), e).encode(env),
        })
        .collect();
    Ok(terms.encode(env))
}

fn do_serialize<'a>(env: Env<'a>, engine: &DynamicHtml, input: JsonInput) -> Term<'a> {
    let result = input.into_value().and_then(|val| {
        Node::from_json(engine.schema(), &val)
            .and_then(|doc| engine.to_html(&doc))
            .map_err(|e| e.to_string())
    });
    match result {
        Ok(out) => (ok(), out).encode(env),
        Err(err) => (error(), err).encode(env),
    }
}
