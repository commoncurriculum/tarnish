//! Dynamic, compile-once HTML parsing, DOM-less HTML serialization, and compiled articulated
//! schema policies backed by [`tarnish_html::DynamicHtml`].

use rayon::iter::{IntoParallelIterator, ParallelIterator};
use rustler::{Encoder, Env, NifResult, Resource, ResourceArc, Term};
use tarnish::{Node, Value, json};
use tarnish_articulated::ArticulatedPolicy;
use tarnish_html::DynamicHtml;

use crate::budget::BudgetedEnv;
use crate::prosemirror::{Answer, SchemaResource};
use crate::term::{Reader, Unread};

rustler::atoms! {
    ok,
    error,
}

/// Maximum number of items accepted by a single batch NIF call to prevent unbounded dirty-CPU
/// hold times or memory spikes.
pub(crate) const MAX_BATCH_ITEMS: usize = 4_096;

#[derive(Debug)]
pub(crate) struct HtmlResource {
    pub(crate) engine: DynamicHtml,
    pub(crate) policy: ArticulatedPolicy,
}

#[rustler::resource_impl]
impl Resource for HtmlResource {}

/// Accepts either an Elixir map/list term or a raw JSON binary string so callers can skip
/// Elixir-side `Jason.decode!` and parse JSON in Rust (including in parallel inside the batch pool).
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
            Self::Value(val) => Ok(val),
            Self::Raw(raw) => json::from_str(&raw).map_err(|err| format!("invalid JSON: {err:?}")),
        }
    }
}

#[rustler::nif(schedule = "DirtyCpu")]
fn html_compile<'a>(env: Env<'a>, spec: Term<'a>) -> NifResult<Term<'a>> {
    BudgetedEnv::dirty(env, |ctx| {
        let input = ctx.read_json_input(spec)?;
        let val = match input.into_value() {
            Ok(val) => val,
            Err(err) => return Ok(ctx.error(err)),
        };
        let engine = match DynamicHtml::from_json(&val) {
            Ok(compiled) => compiled,
            Err(err) => return Ok(ctx.error(err.to_string())),
        };
        let policy = match ArticulatedPolicy::from_spec(&val) {
            Ok(policy) => policy,
            Err(err) => return Ok(ctx.error(err.to_string())),
        };
        Ok(ctx.ok(ResourceArc::new(HtmlResource { engine, policy })))
    })
}

#[rustler::nif]
fn html_schema<'a>(env: Env<'a>, html: ResourceArc<HtmlResource>) -> Term<'a> {
    ResourceArc::new(SchemaResource(html.engine.schema().clone())).encode(env)
}

#[rustler::nif]
fn html_parse<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    input: &str,
) -> NifResult<Term<'a>> {
    BudgetedEnv::normal(env, |ctx| do_parse(ctx, &html.engine, input))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn html_parse_dirty<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    input: &str,
) -> NifResult<Term<'a>> {
    BudgetedEnv::dirty(env, |ctx| do_parse(ctx, &html.engine, input))
}

fn do_parse<'a>(ctx: &mut BudgetedEnv<'a>, engine: &DynamicHtml, input: &str) -> Answer<'a> {
    ctx.charge_html_input(input)?;
    match engine.parse_html(input) {
        Ok(doc) => {
            let term = ctx.write_node_fields(&doc)?;
            Ok(ctx.ok(term))
        }
        Err(err) => Ok(ctx.error(err.to_string())),
    }
}

#[rustler::nif]
fn html_serialize<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    doc_term: Term<'a>,
) -> NifResult<Term<'a>> {
    BudgetedEnv::normal(env, |ctx| do_serialize(ctx, &html.engine, doc_term))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn html_serialize_dirty<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    doc_term: Term<'a>,
) -> NifResult<Term<'a>> {
    BudgetedEnv::dirty(env, |ctx| do_serialize(ctx, &html.engine, doc_term))
}

fn do_serialize<'a>(
    ctx: &mut BudgetedEnv<'a>,
    engine: &DynamicHtml,
    doc_term: Term<'a>,
) -> Answer<'a> {
    let input = ctx.read_json_input(doc_term)?;
    let val = match input.into_value() {
        Ok(val) => val,
        Err(err) => return Ok(ctx.error(err)),
    };
    let doc = match Node::from_json(engine.schema(), &val) {
        Ok(doc) => doc,
        Err(err) => return Ok(ctx.error(err.to_string())),
    };
    ctx.charge_html(&doc)?;
    match engine.to_html(&doc) {
        Ok(out) => {
            let encoded = ctx.write_string(out)?;
            Ok(ctx.ok(encoded))
        }
        Err(err) => Ok(ctx.error(err.to_string())),
    }
}

#[rustler::nif(schedule = "DirtyCpu")]
fn html_serialize_batch<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    docs: Vec<Term<'a>>,
) -> NifResult<Term<'a>> {
    if docs.len() > MAX_BATCH_ITEMS {
        return Err(rustler::Error::BadArg);
    }
    let mut reader = Reader::new(usize::MAX);
    let mut inputs: Vec<Result<JsonInput, String>> = Vec::with_capacity(docs.len());
    for term in docs {
        let parsed = JsonInput::read(&mut reader, term, usize::MAX)
            .map_err(|_| "document is not valid JSON".to_owned());
        inputs.push(parsed);
    }

    let engine = &html.engine;
    let results: Vec<Result<String, String>> = crate::batch_pool().install(|| {
        inputs
            .into_par_iter()
            .map(|input| {
                let val = input?.into_value()?;
                let doc = Node::from_json(engine.schema(), &val).map_err(|err| err.to_string())?;
                engine.to_html(&doc).map_err(|err| err.to_string())
            })
            .collect()
    });

    let terms: Vec<Term<'a>> = results
        .into_iter()
        .map(|res| match res {
            Ok(html_out) => (ok(), html_out).encode(env),
            Err(err) => (error(), err).encode(env),
        })
        .collect();
    Ok(terms.encode(env))
}
