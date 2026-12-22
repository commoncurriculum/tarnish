//! Dynamic, compile-once HTML parsing, DOM-less HTML serialization, and compiled articulated
//! schema policies backed by [`tarnish_html::DynamicHtml`].

use rayon::iter::{IntoParallelIterator, ParallelIterator};
use rustc_hash::FxHashMap;
use rustler::{Encoder, Env, NifResult, Resource, ResourceArc, Term};
use tarnish::{Node, Value, json};
use tarnish_articulated::{AttrSchemas, XmlOptions};
use tarnish_html::DynamicHtml;

use crate::prosemirror::SchemaResource;
use crate::term::{Reader, Unread, Writer};

rustler::atoms! {
    ok,
    error,
}

/// Optional schema-level articulated editing & HTML projection policy compiled once from the
/// schema JSON alongside [`DynamicHtml`].
#[derive(Debug, Default)]
pub(crate) struct ArticulatedPolicy {
    pub(crate) xml_opts: XmlOptions,
    pub(crate) attr_schemas: AttrSchemas,
    pub(crate) new_block_id_types: Vec<String>,
    pub(crate) unique_object_id_attr: Option<String>,
    pub(crate) children_skip_first: FxHashMap<String, usize>,
    pub(crate) children_wrapper_prefix: String,
    pub(crate) children_wrapper_suffix: String,
}

impl ArticulatedPolicy {
    fn from_spec(spec: &Value) -> Result<Self, String> {
        let Some(obj) = spec.as_object() else {
            return Ok(Self::default());
        };
        let xml_opts = XmlOptions::from_json(obj.get("managedBlockAttrs"));
        let attr_schemas = AttrSchemas::from_json(obj.get("attrSchemas"))
            .map_err(|err| format!("invalid attrSchemas: {err}"))?;
        let new_block_id_types = obj
            .get("newBlockIdTypes")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let unique_object_id_attr = obj
            .get("uniqueObjectIdAttr")
            .and_then(Value::as_str)
            .map(str::to_owned);

        let mut children_skip_first = FxHashMap::default();
        let mut children_wrapper_prefix = String::new();
        let mut children_wrapper_suffix = String::new();

        if let Some(html_opts) = obj.get("htmlOptions").and_then(Value::as_object) {
            if let Some(skip_map) = html_opts
                .get("childrenSkipFirst")
                .and_then(Value::as_object)
            {
                for (name, val) in skip_map {
                    if let Some(n) = val.as_f64()
                        && n.is_finite()
                        && n >= 0.0
                    {
                        children_skip_first.insert(name.to_string(), n as usize);
                    }
                }
            }
            if let Some(wrapper) = html_opts.get("childrenWrapper").and_then(Value::as_object) {
                if let Some(prefix) = wrapper.get("prefix").and_then(Value::as_str) {
                    children_wrapper_prefix = prefix.to_owned();
                }
                if let Some(suffix) = wrapper.get("suffix").and_then(Value::as_str) {
                    children_wrapper_suffix = suffix.to_owned();
                }
            }
        }

        Ok(Self {
            xml_opts,
            attr_schemas,
            new_block_id_types,
            unique_object_id_attr,
            children_skip_first,
            children_wrapper_prefix,
            children_wrapper_suffix,
        })
    }
}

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
    let mut reader = Reader::new(usize::MAX);
    let Ok(input) = JsonInput::read(&mut reader, spec, usize::MAX) else {
        return Err(rustler::Error::BadArg);
    };
    let val = match input.into_value() {
        Ok(val) => val,
        Err(err) => return Ok((error(), err).encode(env)),
    };
    let engine = match DynamicHtml::from_json(&val) {
        Ok(compiled) => compiled,
        Err(err) => return Ok((error(), err.to_string()).encode(env)),
    };
    let policy = match ArticulatedPolicy::from_spec(&val) {
        Ok(policy) => policy,
        Err(err) => return Ok((error(), err).encode(env)),
    };
    Ok((ok(), ResourceArc::new(HtmlResource { engine, policy })).encode(env))
}

#[rustler::nif]
fn html_schema<'a>(env: Env<'a>, html: ResourceArc<HtmlResource>) -> Term<'a> {
    ResourceArc::new(SchemaResource(html.engine.schema().clone())).encode(env)
}

#[rustler::nif]
fn html_parse<'a>(env: Env<'a>, html: ResourceArc<HtmlResource>, input: &str) -> Term<'a> {
    if input.len() > crate::LIGHT.weight {
        return crate::dirty(env);
    }
    crate::light(env, || do_parse(env, &html.engine, input))
}

#[rustler::nif(schedule = "DirtyCpu")]
fn html_parse_dirty<'a>(env: Env<'a>, html: ResourceArc<HtmlResource>, input: &str) -> Term<'a> {
    do_parse(env, &html.engine, input)
}

fn do_parse<'a>(env: Env<'a>, engine: &DynamicHtml, input: &str) -> Term<'a> {
    match engine.parse_html(input) {
        Ok(doc) => {
            let mut writer = Writer::new(env);
            let term = writer.fields(doc.view());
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
            Ok(val) => val,
            Err(Unread::Heavy) => return Ok(crate::dirty(env)),
            Err(Unread::NotJson) => return Err(rustler::Error::BadArg),
        };
        Ok(do_serialize(env, &html.engine, input))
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
    Ok(do_serialize(env, &html.engine, input))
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

    let engine = &html.engine;
    let results: Vec<Result<String, String>> = crate::batch_pool().install(|| {
        inputs
            .into_par_iter()
            .map(|input| {
                let val = input.into_value()?;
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

fn do_serialize<'a>(env: Env<'a>, engine: &DynamicHtml, input: JsonInput) -> Term<'a> {
    let result = input.into_value().and_then(|val| {
        Node::from_json(engine.schema(), &val)
            .and_then(|doc| engine.to_html(&doc))
            .map_err(|err| err.to_string())
    });
    match result {
        Ok(out) => (ok(), out).encode(env),
        Err(err) => (error(), err).encode(env),
    }
}
