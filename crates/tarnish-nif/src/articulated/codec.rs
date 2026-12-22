//! Codec, schema/policy resolution, budget checks, and Erlang term encoding for articulated NIFs.

use rustc_hash::FxHashMap;
use rustler::{Encoder, Env, Resource, ResourceArc, Term};
use tarnish::{Change, Node, Schema, Value};
use tarnish_articulated::{
    AnchorPolicy, ApplyOptions, ApplyResult, ArticulatedPolicy, EditOptions, EditResult, IdList,
    TargetsPolicy, XmlOptions,
};
use tarnish_html::DynamicHtml;

use crate::html::HtmlResource;
use crate::prosemirror::{Limits, SchemaResource, Unanswered, within, within_size};
use crate::share::{self, Base};
use crate::term::{Reader, Unread, Writer};
use crate::view;

pub(crate) mod atoms {
    rustler::atoms! {
        ok,
        error,
        conflict,
        none,
        full,
        children,
        html,
        require_anchor,
        require_targets,
        raw_json,
        return_handle,
        skip_first,
    }
}

/// Multiplier turning stored `IdList` run count (including tombstones) into read-budget weight
/// since `index_of` / `has` scan runs linearly.
const TOMBSTONE_WEIGHT_PER_RUN: usize = 16;

/// Opaque handle holding a parsed ProseMirror `Node` + `IdList` in Rust memory.
#[derive(Debug)]
pub(crate) struct ArticulatedDocResource {
    pub(crate) doc: Node<'static>,
    pub(crate) id_list: IdList,
}

#[rustler::resource_impl]
impl Resource for ArticulatedDocResource {}

/// Accepts either a compiled [`HtmlResource`] (carrying `DynamicHtml` + compiled
/// [`ArticulatedPolicy`]) or a plain [`SchemaResource`].
pub(crate) enum TargetSchema {
    Html(ResourceArc<HtmlResource>),
    Schema(ResourceArc<SchemaResource>),
}

impl TargetSchema {
    pub(crate) fn decode(term: Term<'_>) -> Result<Self, Unanswered> {
        if let Ok(html) = term.decode::<ResourceArc<HtmlResource>>() {
            return Ok(Self::Html(html));
        }
        if let Ok(schema) = term.decode::<ResourceArc<SchemaResource>>() {
            return Ok(Self::Schema(schema));
        }
        Err(Unanswered::BadArg)
    }

    pub(crate) fn schema(&self) -> &Schema {
        match self {
            Self::Html(html) => html.engine.schema(),
            Self::Schema(schema) => &schema.0,
        }
    }

    pub(crate) fn engine(&self) -> Option<&DynamicHtml> {
        match self {
            Self::Html(html) => Some(&html.engine),
            Self::Schema(_) => None,
        }
    }

    pub(crate) fn policy(&self) -> Option<&ArticulatedPolicy> {
        match self {
            Self::Html(html) => Some(&html.policy),
            Self::Schema(_) => None,
        }
    }

    pub(crate) fn edit_options(&self) -> EditOptions<'_> {
        match self.policy() {
            Some(policy) => EditOptions::new()
                .with_xml_opts(policy.xml_opts())
                .with_attr_schemas(policy.attr_schemas())
                .with_new_block_id_types(policy.new_block_id_types()),
            None => EditOptions::new(),
        }
    }

    pub(crate) fn apply_options(
        &self,
        anchor: AnchorPolicy,
        targets: TargetsPolicy,
    ) -> ApplyOptions<'_> {
        let mut opts = ApplyOptions::new()
            .with_anchor(anchor)
            .with_targets(targets);
        if let Some(policy) = self.policy() {
            opts = opts
                .with_xml_opts(policy.xml_opts())
                .with_attr_schemas(policy.attr_schemas());
            if let Some(id_attr) = policy.unique_object_id_attr() {
                opts = opts.with_unique_object_id_attr(id_attr);
            }
        }
        opts
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DocEncoding {
    Term,
    RawJson,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DocSource {
    Map,
    RawJson,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HtmlMode {
    None,
    Full,
    Children,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HandleReturn {
    Omit,
    Include,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShareMode {
    Track,
    Untracked,
}

pub(crate) struct ReadDoc {
    pub(crate) doc: Node<'static>,
    pub(crate) source: DocSource,
}

pub(crate) struct ApplyOpts {
    pub(crate) html_mode: HtmlMode,
    pub(crate) anchor: AnchorPolicy,
    pub(crate) targets: TargetsPolicy,
    pub(crate) encoding: DocEncoding,
    pub(crate) return_handle: HandleReturn,
    pub(crate) skip_first_override: Option<FxHashMap<String, usize>>,
}

impl ApplyOpts {
    pub(crate) fn decode(term: Term<'_>, limits: &Limits) -> Result<Self, Unanswered> {
        if !term.is_map() {
            return Err(Unanswered::BadArg);
        }
        let html_mode = match term.map_get(atoms::html()) {
            Ok(val) => {
                if atoms::full() == val {
                    HtmlMode::Full
                } else if atoms::children() == val {
                    HtmlMode::Children
                } else if atoms::none() == val {
                    HtmlMode::None
                } else {
                    return Err(Unanswered::BadArg);
                }
            }
            Err(_) => HtmlMode::None,
        };
        let anchor = match term.map_get(atoms::require_anchor()) {
            Ok(val) => match val.decode::<bool>() {
                Ok(true) => AnchorPolicy::Required,
                Ok(false) => AnchorPolicy::Optional,
                Err(_) => return Err(Unanswered::BadArg),
            },
            Err(_) => AnchorPolicy::Required,
        };
        let targets = match term.map_get(atoms::require_targets()) {
            Ok(val) => match val.decode::<bool>() {
                Ok(true) => TargetsPolicy::Required,
                Ok(false) => TargetsPolicy::Optional,
                Err(_) => return Err(Unanswered::BadArg),
            },
            Err(_) => TargetsPolicy::Required,
        };
        let encoding = match term.map_get(atoms::raw_json()) {
            Ok(val) => match val.decode::<bool>() {
                Ok(true) => DocEncoding::RawJson,
                Ok(false) => DocEncoding::Term,
                Err(_) => return Err(Unanswered::BadArg),
            },
            Err(_) => DocEncoding::Term,
        };
        let return_handle = match term.map_get(atoms::return_handle()) {
            Ok(val) => match val.decode::<bool>() {
                Ok(true) => HandleReturn::Include,
                Ok(false) => HandleReturn::Omit,
                Err(_) => return Err(Unanswered::BadArg),
            },
            Err(_) => HandleReturn::Omit,
        };
        let skip_first_override = match term.map_get(atoms::skip_first()) {
            Ok(val) => decode_skip_first(val, limits)?,
            Err(_) => None,
        };

        Ok(Self {
            html_mode,
            anchor,
            targets,
            encoding,
            return_handle,
            skip_first_override,
        })
    }
}

fn decode_skip_first(
    term: Term<'_>,
    limits: &Limits,
) -> Result<Option<FxHashMap<String, usize>>, Unanswered> {
    if !term.is_map() {
        return Err(Unanswered::BadArg);
    }
    let mut reader = Reader::new(limits.read);
    let val = reader.read(term)?;
    let Some(obj) = val.as_object() else {
        return Err(Unanswered::BadArg);
    };
    if obj.is_empty() {
        return Ok(None);
    }
    let mut map = FxHashMap::with_capacity_and_hasher(obj.len(), Default::default());
    for (key, count_val) in obj {
        let Some(n) = count_val.as_f64() else {
            return Err(Unanswered::BadArg);
        };
        if !n.is_finite() || n < 0.0 || n.fract() != 0.0 || n >= (usize::MAX as f64) {
            return Err(Unanswered::BadArg);
        }
        map.insert(key.to_string(), n as usize);
    }
    Ok(Some(map))
}

/// Estimates document weight in bytes, factoring both ProseMirror positions and the compact
/// chunk byte length (which captures large JSON attributes on zero-text leaf nodes).
pub(crate) fn doc_weight(doc: &Node<'_>) -> usize {
    doc.content().size().max(doc.chunk().bytes().len())
}

pub(crate) fn check_doc_budget(
    doc: &Node<'_>,
    id_list: &IdList,
    limits: &Limits,
) -> Result<(), Unanswered> {
    let work = doc_weight(doc)
        .saturating_add(id_list.run_count().saturating_mul(TOMBSTONE_WEIGHT_PER_RUN));
    within(work, limits.read)
}

pub(crate) fn check_apply_budget(
    doc: &Node<'_>,
    id_list: &IdList,
    updates_len: usize,
    limits: &Limits,
) -> Result<(), Unanswered> {
    let step_work = updates_len.saturating_mul(doc.child_count().max(1));
    within(step_work, limits.apply)?;
    let id_work = updates_len.saturating_mul(
        id_list
            .run_count()
            .saturating_mul(TOMBSTONE_WEIGHT_PER_RUN)
            .max(1),
    );
    within(id_work, limits.read)
}

pub(crate) fn check_html_budget(doc: &Node<'_>, limits: &Limits) -> Result<(), Unanswered> {
    if limits.read < usize::MAX {
        within(doc_weight(doc), crate::LIGHT.weight)?;
    }
    Ok(())
}

pub(crate) fn verify_handle_schema(
    target: &TargetSchema,
    handle: &ArticulatedDocResource,
) -> Result<(), String> {
    if handle.doc.schema() != target.schema() {
        return Err("document handle belongs to a different schema".to_owned());
    }
    Ok(())
}

pub(crate) fn decode_managed_attrs_override(
    term: Term<'_>,
    limits: &Limits,
) -> Result<Option<XmlOptions>, Unanswered> {
    if atoms::none() == term {
        return Ok(None);
    }
    if !term.is_map() {
        return Err(Unanswered::BadArg);
    }
    let mut reader = Reader::new(limits.read);
    let val = reader.read(term)?;
    let Some(obj) = val.as_object() else {
        return Err(Unanswered::BadArg);
    };
    if obj.is_empty() {
        return Ok(None);
    }
    let mut map = std::collections::HashMap::with_capacity(obj.len());
    for (node_name, list_val) in obj {
        let Some(arr) = list_val.as_array() else {
            return Err(Unanswered::BadArg);
        };
        let mut attrs = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(attr) = item.as_str() else {
                return Err(Unanswered::BadArg);
            };
            attrs.push(attr.to_owned());
        }
        map.insert(node_name.to_string(), attrs);
    }
    Ok(Some(XmlOptions::from(map)))
}

fn validate_doc_root(schema: &Schema, doc: Node<'static>) -> Result<Node<'static>, String> {
    if doc.node_type() != schema.top_node_type() {
        return Err(format!(
            "document root must be <{}>, got <{}>",
            schema.top_node_type().name(),
            doc.node_type().name()
        ));
    }
    doc.check().map_err(|err| err.to_string())?;
    Ok(doc)
}

pub(crate) fn read_doc(
    schema: &Schema,
    term: Term<'_>,
    weight: usize,
    share_mode: ShareMode,
) -> Result<Result<ReadDoc, String>, Unread> {
    if let Ok(raw) = term.decode::<&str>() {
        if raw.len() > weight {
            return Err(Unread::Heavy);
        }
        let parsed = Node::from_json_text(schema, raw)
            .map_err(|err| err.to_string())
            .and_then(|doc| validate_doc_root(schema, doc))
            .map(|doc| ReadDoc {
                doc,
                source: DocSource::RawJson,
            });
        return Ok(parsed);
    }
    let read_result = match share_mode {
        ShareMode::Track => view::read(term, weight, |json| Node::from_json(schema, json)),
        ShareMode::Untracked => {
            view::read_untracked(term, weight, |json| Node::from_json(schema, json))
        }
    }?;
    Ok(read_result
        .map_err(|err| err.to_string())
        .and_then(|doc| validate_doc_root(schema, doc))
        .map(|doc| ReadDoc {
            doc,
            source: DocSource::Map,
        }))
}

pub(crate) fn encode_doc_limited<'a>(
    env: Env<'a>,
    doc: &Node<'static>,
    before: Option<(&Node<'static>, Term<'a>, Base)>,
    encoding: DocEncoding,
    write_limit: usize,
) -> Result<Term<'a>, Unanswered> {
    match encoding {
        DocEncoding::RawJson => {
            within(doc_weight(doc), write_limit)?;
            Ok(doc.to_json_string().encode(env))
        }
        DocEncoding::Term => {
            if let Some((before_doc, before_term, base)) = before {
                let change = Change::whole(doc.clone());
                match share::json(
                    env,
                    &change,
                    Some(before_doc.view()),
                    before_term,
                    base,
                    write_limit,
                ) {
                    Ok(term) => Ok(term),
                    Err(share::TooBig) => Err(Unanswered::Dirty),
                }
            } else {
                within(doc_weight(doc), write_limit)?;
                let mut writer = Writer::new(env);
                Ok(writer.fields(doc.view()))
            }
        }
    }
}

pub(crate) fn encode_doc_unlimited<'a>(
    env: Env<'a>,
    doc: &Node<'static>,
    before: Option<(&Node<'static>, Term<'a>, Base)>,
    encoding: DocEncoding,
) -> Term<'a> {
    match encoding {
        DocEncoding::RawJson => doc.to_json_string().encode(env),
        DocEncoding::Term => {
            if let Some((before_doc, before_term, base)) = before {
                let change = Change::whole(doc.clone());
                if let Ok(term) = share::json(
                    env,
                    &change,
                    Some(before_doc.view()),
                    before_term,
                    base,
                    usize::MAX,
                ) {
                    return term;
                }
            }
            let mut writer = Writer::new(env);
            writer.fields(doc.view())
        }
    }
}

pub(crate) fn encode_edit_result<'a>(
    env: Env<'a>,
    result: EditResult,
    write_limit: usize,
) -> Result<Term<'a>, Unanswered> {
    match result {
        EditResult::Ok { updates, new_ids } => {
            let updates_val = Value::Array(updates);
            if write_limit < usize::MAX {
                let mut left = write_limit;
                within_size(&updates_val, &mut left)?;
                let ids_bytes: usize = new_ids
                    .iter()
                    .map(|id| id.len().saturating_add(8))
                    .fold(0usize, usize::saturating_add);
                within(ids_bytes, left)?;
            }
            let mut writer = Writer::new(env);
            let updates_term = writer.write(&updates_val);
            let base = writer.begin_map();
            writer.entry("updates", updates_term);
            writer.entry("newIds", new_ids.encode(env));
            let map = writer.map(base);
            Ok((atoms::ok(), map).encode(env))
        }
        EditResult::Refused { reason } => {
            let mut writer = Writer::new(env);
            let base = writer.begin_map();
            writer.entry("refused", reason.encode(env));
            let map = writer.map(base);
            Ok((atoms::ok(), map).encode(env))
        }
        _ => Ok((atoms::error(), "unexpected edit result").encode(env)),
    }
}

pub(crate) enum RenderedHtml {
    None,
    Full(String),
    Children(Vec<Option<String>>),
}

pub(crate) fn render_html_for_mode(
    target: &TargetSchema,
    doc: &Node<'static>,
    mode: HtmlMode,
    skip_override: Option<&FxHashMap<String, usize>>,
) -> Result<RenderedHtml, String> {
    match mode {
        HtmlMode::None => Ok(RenderedHtml::None),
        HtmlMode::Full => {
            let engine = target
                .engine()
                .ok_or_else(|| "HTML mode requires a compiled Tarnish.Html engine".to_owned())?;
            engine
                .to_html(doc)
                .map(RenderedHtml::Full)
                .map_err(|err| err.to_string())
        }
        HtmlMode::Children => {
            let engine = target
                .engine()
                .ok_or_else(|| "HTML mode requires a compiled Tarnish.Html engine".to_owned())?;
            let policy = target.policy();
            let empty = FxHashMap::default();
            let skip = skip_override
                .or_else(|| policy.map(ArticulatedPolicy::children_skip_first))
                .unwrap_or(&empty);
            let prefix = policy.map_or("", ArticulatedPolicy::children_wrapper_prefix);
            let suffix = policy.map_or("", ArticulatedPolicy::children_wrapper_suffix);
            let list = engine
                .to_html_children(doc, skip, prefix, suffix)
                .map_err(|err| err.to_string())?;
            Ok(RenderedHtml::Children(list))
        }
    }
}

pub(crate) fn encode_applied_payload<'a>(
    env: Env<'a>,
    doc_term: Term<'a>,
    state: String,
    rendered: RenderedHtml,
    handle: Option<ResourceArc<ArticulatedDocResource>>,
) -> Term<'a> {
    let mut writer = Writer::new(env);
    let pm_base = writer.begin_map();
    writer.entry("json", doc_term);
    writer.entry("articulatedState", state.encode(env));
    let pm = writer.map(pm_base);

    let payload_base = writer.begin_map();
    writer.entry("proseMirror", pm);
    match rendered {
        RenderedHtml::None => {}
        RenderedHtml::Full(html_str) => writer.entry("html", html_str.encode(env)),
        RenderedHtml::Children(children_list) => {
            writer.entry("childrenHtml", children_list.encode(env));
        }
    }
    let payload = writer.map(payload_base);

    match handle {
        Some(arc) => (atoms::ok(), payload, arc).encode(env),
        None => (atoms::ok(), payload).encode(env),
    }
}

pub(crate) fn encode_conflict<'a>(env: Env<'a>, reason: String) -> Term<'a> {
    let mut writer = Writer::new(env);
    let base = writer.begin_map();
    writer.entry("conflict", reason.encode(env));
    let map = writer.map(base);
    (atoms::ok(), map).encode(env)
}

pub(crate) fn apply_result_to_term<'a>(
    env: Env<'a>,
    target: &TargetSchema,
    before: Option<(&Node<'static>, Term<'a>, Base)>,
    result: ApplyResult<'static>,
    opts: &ApplyOpts,
    limits: &Limits,
) -> Result<Term<'a>, Unanswered> {
    match result {
        ApplyResult::Ok { doc, id_list } => {
            if opts.html_mode != HtmlMode::None {
                check_html_budget(&doc, limits)?;
            }
            let rendered = match render_html_for_mode(
                target,
                &doc,
                opts.html_mode,
                opts.skip_first_override.as_ref(),
            ) {
                Ok(rendered) => rendered,
                Err(err) => return Ok((atoms::error(), err).encode(env)),
            };
            let state = id_list.save_compact_json_string();
            within(state.len(), limits.write)?;
            let doc_term = encode_doc_limited(env, &doc, before, opts.encoding, limits.write)?;
            let handle = match opts.return_handle {
                HandleReturn::Include => {
                    Some(ResourceArc::new(ArticulatedDocResource { doc, id_list }))
                }
                HandleReturn::Omit => None,
            };
            Ok(encode_applied_payload(
                env, doc_term, state, rendered, handle,
            ))
        }
        ApplyResult::Conflict { reason } => Ok(encode_conflict(env, reason)),
        _ => Ok((atoms::error(), "unexpected apply result").encode(env)),
    }
}
