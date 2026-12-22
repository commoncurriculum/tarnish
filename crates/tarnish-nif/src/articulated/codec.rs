//! Codec, schema/policy resolution, budget checks, and Erlang term encoding for articulated NIFs.

use std::collections::HashMap;

use rustc_hash::FxHashMap;
use rustler::{Encoder, Env, Resource, ResourceArc, Term};
use tarnish::{Node, Schema, json};
use tarnish_articulated::{
    AnchorPolicy, ApplyOptions, ApplyResult, EditOptions, EditResult, IdList, TargetsPolicy,
    XmlOptions,
};
use tarnish_html::DynamicHtml;

use crate::html::{ArticulatedPolicy, HtmlResource};
use crate::prosemirror::{Limits, SchemaResource, Unanswered, within};
use crate::share::{self, Base};
use crate::term::{Unread, Writer};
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
        managed_attrs,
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
                .with_xml_opts(&policy.xml_opts)
                .with_attr_schemas(&policy.attr_schemas)
                .with_new_block_id_types(&policy.new_block_id_types),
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
                .with_xml_opts(&policy.xml_opts)
                .with_attr_schemas(&policy.attr_schemas);
            if let Some(ref id_attr) = policy.unique_object_id_attr {
                opts = opts.with_unique_object_id_attr(id_attr.as_str());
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
    pub(crate) from_map: bool,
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
            Ok(val) => {
                // Guard map size before decoding on a normal scheduler.
                let size = val.map_size().map_err(|_| Unanswered::BadArg)?;
                within(size.saturating_mul(8), limits.read)?;
                if size == 0 {
                    None
                } else {
                    let raw: HashMap<String, usize> =
                        val.decode().map_err(|_| Unanswered::BadArg)?;
                    let mut map =
                        FxHashMap::with_capacity_and_hasher(raw.len(), Default::default());
                    map.extend(raw);
                    Some(map)
                }
            }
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

pub(crate) fn check_doc_budget(
    doc: &Node<'_>,
    id_list: &IdList,
    limits: &Limits,
) -> Result<(), Unanswered> {
    let work = doc
        .content()
        .size()
        .saturating_add(id_list.run_count().saturating_mul(TOMBSTONE_WEIGHT_PER_RUN));
    within(work, limits.read)
}

pub(crate) fn check_html_budget(doc: &Node<'_>, limits: &Limits) -> Result<(), Unanswered> {
    if limits.read < usize::MAX {
        within(doc.content().size(), crate::LIGHT.weight)?;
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
    let size = term.map_size().map_err(|_| Unanswered::BadArg)?;
    if size == 0 {
        return Ok(None);
    }
    within(size.saturating_mul(16), limits.read)?;
    let map: HashMap<String, Vec<String>> = term.decode().map_err(|_| Unanswered::BadArg)?;
    Ok(Some(XmlOptions::from(map)))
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
            .map(|doc| ReadDoc {
                doc,
                from_map: false,
            })
            .map_err(|err| err.to_string());
        return Ok(parsed);
    }
    let read_result = match share_mode {
        ShareMode::Track => view::read(term, weight, |json| Node::from_json(schema, json)),
        ShareMode::Untracked => {
            view::read_untracked(term, weight, |json| Node::from_json(schema, json))
        }
    }?;
    Ok(read_result
        .map(|doc| ReadDoc {
            doc,
            from_map: true,
        })
        .map_err(|err| err.to_string()))
}

pub(crate) fn encode_doc_limited<'a>(
    env: Env<'a>,
    doc: &Node<'static>,
    before: Option<(&Node<'static>, Term<'a>, Base)>,
    encoding: DocEncoding,
    write_limit: usize,
) -> Result<(Term<'a>, Option<Base>), Unanswered> {
    match encoding {
        DocEncoding::RawJson => {
            within(doc.content().size(), write_limit)?;
            let encoded = json::to_string(&doc.to_json());
            Ok((encoded.encode(env), None))
        }
        DocEncoding::Term => {
            if let Some((before_doc, before_term, base)) = before {
                let change = tarnish::Change::whole(doc.clone());
                match share::json(
                    env,
                    &change,
                    Some(before_doc.view()),
                    before_term,
                    base,
                    write_limit,
                ) {
                    Ok(term) => Ok((term, Some(Base::Written))),
                    Err(share::TooBig) => Err(Unanswered::Dirty),
                }
            } else {
                within(doc.content().size(), write_limit)?;
                let mut writer = Writer::new(env);
                Ok((writer.fields(doc.view()), Some(Base::Written)))
            }
        }
    }
}

pub(crate) fn encode_doc_unlimited<'a>(
    env: Env<'a>,
    doc: &Node<'static>,
    encoding: DocEncoding,
) -> (Term<'a>, Option<Base>) {
    match encoding {
        DocEncoding::RawJson => (json::to_string(&doc.to_json()).encode(env), None),
        DocEncoding::Term => {
            let mut writer = Writer::new(env);
            (writer.fields(doc.view()), Some(Base::Written))
        }
    }
}

pub(crate) fn encode_edit_result<'a>(env: Env<'a>, result: EditResult) -> Term<'a> {
    match result {
        EditResult::Ok { updates, new_ids } => {
            let mut writer = Writer::new(env);
            let updates_term = writer.write(&tarnish::Value::Array(updates));
            let map = Term::map_from_pairs(
                env,
                &[
                    ("updates".encode(env), updates_term),
                    ("newIds".encode(env), new_ids.encode(env)),
                ],
            )
            .expect("edit ok map");
            (atoms::ok(), map).encode(env)
        }
        EditResult::Refused { reason } => {
            let map = Term::map_from_pairs(env, &[("refused".encode(env), reason.encode(env))])
                .expect("edit refused map");
            (atoms::ok(), map).encode(env)
        }
        _ => (atoms::error(), "unexpected edit result").encode(env),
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
                .or_else(|| policy.map(|p| &p.children_skip_first))
                .unwrap_or(&empty);
            let prefix = policy.map_or("", |p| p.children_wrapper_prefix.as_str());
            let suffix = policy.map_or("", |p| p.children_wrapper_suffix.as_str());
            let list = engine
                .to_html_children(doc, skip, prefix, suffix)
                .map_err(|err| err.to_string())?;
            // Represent leaf children (empty string when no wrapper, or empty leaf) as `nil` to
            // match `doc_children_to_html` conventions.
            let mapped = list
                .into_iter()
                .enumerate()
                .map(|(index, html)| {
                    let is_leaf = doc
                        .child(index)
                        .is_ok_and(|child| child.node_type().is_leaf());
                    if is_leaf { None } else { Some(html) }
                })
                .collect();
            Ok(RenderedHtml::Children(mapped))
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
    let pm = Term::map_from_pairs(
        env,
        &[
            ("json".encode(env), doc_term),
            ("articulatedState".encode(env), state.encode(env)),
        ],
    )
    .expect("proseMirror map");

    let mut pairs: Vec<(Term<'a>, Term<'a>)> = Vec::with_capacity(2);
    pairs.push(("proseMirror".encode(env), pm));
    match rendered {
        RenderedHtml::None => {}
        RenderedHtml::Full(html_str) => pairs.push(("html".encode(env), html_str.encode(env))),
        RenderedHtml::Children(children_list) => {
            pairs.push(("childrenHtml".encode(env), children_list.encode(env)));
        }
    }
    let payload = Term::map_from_pairs(env, &pairs).expect("applied payload map");

    match handle {
        Some(arc) => (atoms::ok(), payload, arc).encode(env),
        None => (atoms::ok(), payload).encode(env),
    }
}

pub(crate) fn encode_conflict<'a>(env: Env<'a>, reason: String) -> Term<'a> {
    let map = Term::map_from_pairs(env, &[("conflict".encode(env), reason.encode(env))])
        .expect("conflict map");
    (atoms::ok(), map).encode(env)
}

pub(crate) fn apply_result_to_term<'a>(
    env: Env<'a>,
    target: &TargetSchema,
    before: Option<(&Node<'static>, Term<'a>, Base)>,
    result: ApplyResult<'static>,
    opts: &ApplyOpts,
    write_limit: usize,
) -> Result<Term<'a>, Unanswered> {
    match result {
        ApplyResult::Ok { doc, id_list } => {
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
            let (doc_term, _written_base) =
                encode_doc_limited(env, &doc, before, opts.encoding, write_limit)?;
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
