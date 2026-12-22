//! Dynamic, compile-once HTML parsing, DOM-less HTML serialization, and compiled articulated
//! schema policies backed by [`tarnish_html::DynamicHtml`].

use std::panic::{AssertUnwindSafe, catch_unwind};

use rayon::iter::{IntoParallelIterator, ParallelIterator};
use rustler::{Encoder, Env, NifResult, Resource, ResourceArc, Term};
use tarnish::{Value, json};
use tarnish_articulated::ArticulatedPolicy;
use tarnish_html::DynamicHtml;

use crate::budget::{BudgetedEnv, ShareMode, doc_weight};
use crate::prosemirror::{Answer, SchemaResource};

rustler::atoms! {
    ok,
    error,
}

/// Maximum number of items accepted by a single batch NIF call to prevent unbounded dirty-CPU
/// hold times or memory spikes.
pub(crate) const MAX_BATCH_ITEMS: usize = 4_096;

/// Number of items decoded, processed, and encoded per internal batch wave to bound peak RAM.
pub(crate) const BATCH_WAVE_SIZE: usize = 64;

/// Maximum cumulative decoded input bytes per batch NIF call (32 MiB).
pub(crate) const MAX_BATCH_BYTES: usize = 32 * 1024 * 1024;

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
    pub(crate) fn into_value(self) -> Result<Value, String> {
        match self {
            Self::Value(val) => Ok(val),
            Self::Raw(raw) => json::from_str(&raw).map_err(|err| format!("invalid JSON: {err:?}")),
        }
    }

    pub(crate) fn approx_bytes(&self) -> usize {
        match self {
            Self::Raw(raw) => raw.len(),
            Self::Value(val) => approx_value_bytes(val),
        }
    }
}

fn approx_value_bytes(root: &Value) -> usize {
    let mut total: usize = 0;
    let mut stack = vec![root];
    while let Some(val) = stack.pop() {
        match val {
            Value::Null | Value::Bool(_) | Value::Number(_) => {
                total = total.saturating_add(8);
            }
            Value::String(s) => {
                total = total.saturating_add(s.len().saturating_add(8));
            }
            Value::Array(items) => {
                total = total.saturating_add(16);
                stack.extend(items.iter());
            }
            Value::Object(map) => {
                total = total.saturating_add(16);
                for (k, v) in map {
                    total = total.saturating_add(k.len());
                    stack.push(v);
                }
            }
        }
    }
    total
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
    match ctx.with_deadline(|| engine.parse_html(input))? {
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
    let read = match ctx.read_doc(engine.schema(), doc_term, ShareMode::Untracked)? {
        Ok(read) => read,
        Err(err) => return Ok(ctx.error(err)),
    };
    ctx.charge_html_serialize(&read.doc)?;
    match engine.to_html(&read.doc) {
        Ok(out) => {
            let encoded = ctx.write_string(out)?;
            Ok(ctx.ok(encoded))
        }
        Err(err) => Ok(ctx.error(err.to_string())),
    }
}

pub(crate) fn run_batch_wave<T, R, F>(items: Vec<T>, work: F) -> Vec<R>
where
    T: Send,
    R: Send,
    F: Fn(T) -> R + Sync + Send,
{
    let pool = crate::batch_pool();
    if items.len() <= 2 || pool.current_num_threads() <= 1 {
        items.into_iter().map(work).collect()
    } else {
        pool.install(|| items.into_par_iter().map(work).collect())
    }
}

#[rustler::nif(schedule = "DirtyCpu")]
fn html_serialize_batch<'a>(
    env: Env<'a>,
    html: ResourceArc<HtmlResource>,
    docs_term: Term<'a>,
) -> NifResult<Term<'a>> {
    let len = docs_term
        .list_length()
        .map_err(|_| rustler::Error::BadArg)?;
    if len > MAX_BATCH_ITEMS {
        return Err(rustler::Error::BadArg);
    }
    BudgetedEnv::dirty(env, |ctx| {
        let engine = &html.engine;
        let mut cursor = docs_term;
        let mut total_bytes: usize = 0;
        let mut terms: Vec<Term<'a>> = Vec::with_capacity(len);
        let mut remaining = len;

        while remaining > 0 {
            let wave_len = remaining.min(BATCH_WAVE_SIZE);
            let mut wave = Vec::with_capacity(wave_len);
            for _ in 0..wave_len {
                let (head, tail) = cursor
                    .list_get_cell()
                    .map_err(|_| crate::prosemirror::Unanswered::BadArg)?;
                cursor = tail;
                let parsed = match ctx.read_doc(engine.schema(), head, ShareMode::Untracked) {
                    Ok(Ok(rd)) => {
                        total_bytes = total_bytes.saturating_add(doc_weight(&rd.doc));
                        if total_bytes > MAX_BATCH_BYTES {
                            return Err(crate::prosemirror::Unanswered::BadArg);
                        }
                        Ok(rd.doc)
                    }
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err("document is not valid JSON".to_owned()),
                };
                wave.push(parsed);
            }
            remaining -= wave_len;

            let results: Vec<Result<String, String>> = run_batch_wave(wave, |doc_res| {
                catch_unwind(AssertUnwindSafe(|| {
                    let doc = doc_res?;
                    engine.to_html(&doc).map_err(|err| err.to_string())
                }))
                .unwrap_or_else(|_| Err("internal panic during HTML serialization".to_owned()))
            });

            for res in results {
                let encoded = match res {
                    Ok(html_out) => (ok(), html_out).encode(env),
                    Err(err) => (error(), err).encode(env),
                };
                terms.push(encoded);
            }
        }

        Ok(terms.encode(env))
    })
}
