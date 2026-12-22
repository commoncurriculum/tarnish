//! Schema/policy resolution, options decoding, and payload encoding for articulated NIFs.

use rustc_hash::FxHashMap;
use rustler::{Encoder, Env, Resource, ResourceArc, Term};
use tarnish::{Change, Node, Schema};
use tarnish_articulated::{
    AnchorPolicy, ApplyOptions, ArticulatedPolicy, EditOptions, EditResult, TargetsPolicy, Update,
    ValidatedApplyResult, ValidatedDoc, XmlOptions,
};
use tarnish_html::DynamicHtml;

use crate::budget::{BudgetedEnv, DocEncoding};
use crate::html::HtmlResource;
use crate::prosemirror::{Answer, SchemaResource, Unanswered};
use crate::share::{self, Base};
use crate::term::Writer;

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

/// Opaque handle holding a [`ValidatedDoc`] (guaranteed top-node match, `doc.check()`, and
/// `id_list.len() == doc.content().size()`).
#[derive(Debug)]
pub(crate) struct ArticulatedDocResource {
    pub(crate) doc: ValidatedDoc<'static>,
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

pub(crate) struct ApplyOpts {
    pub(crate) html_mode: HtmlMode,
    pub(crate) anchor: AnchorPolicy,
    pub(crate) targets: TargetsPolicy,
    pub(crate) encoding: DocEncoding,
    pub(crate) return_handle: HandleReturn,
    pub(crate) skip_first_override: Option<FxHashMap<String, usize>>,
}

impl ApplyOpts {
    pub(crate) fn decode<'a>(
        ctx: &mut BudgetedEnv<'a>,
        term: Term<'a>,
    ) -> Result<Self, Unanswered> {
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
            Ok(val) => decode_skip_first(ctx, val)?,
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

fn decode_skip_first<'a>(
    ctx: &mut BudgetedEnv<'a>,
    term: Term<'a>,
) -> Result<Option<FxHashMap<String, usize>>, Unanswered> {
    if !term.is_map() {
        return Err(Unanswered::BadArg);
    }
    let val = ctx.read_json_value(term)?;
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

pub(crate) fn decode_managed_attrs_override<'a>(
    ctx: &mut BudgetedEnv<'a>,
    term: Term<'a>,
) -> Result<Option<XmlOptions>, Unanswered> {
    if atoms::none() == term {
        return Ok(None);
    }
    if !term.is_map() {
        return Err(Unanswered::BadArg);
    }
    let val = ctx.read_json_value(term)?;
    let Some(obj) = val.as_object() else {
        return Err(Unanswered::BadArg);
    };
    if obj.is_empty() {
        return Ok(None);
    }
    XmlOptions::try_from_json(Some(&val))
        .map(Some)
        .map_err(|_| Unanswered::BadArg)
}

/// Parse an `updates` JSON array and enforce [`TargetsPolicy::Required`] up front so malformed
/// or target-stripped updates consistently return `{:error, reason}` rather than a conflict.
pub(crate) fn parse_and_check_updates(
    val: &tarnish::Value,
    targets: TargetsPolicy,
) -> Result<Vec<Update>, String> {
    let Some(arr) = val.as_array() else {
        return Err("updates must be an array".to_owned());
    };
    let mut out = Vec::with_capacity(arr.len());
    for raw in arr {
        let update = Update::from_json(raw).map_err(|err| err.to_string())?;
        out.push(update);
    }
    if targets == TargetsPolicy::Required && !out.iter().all(Update::has_targets) {
        return Err("updates require original targets and values".to_owned());
    }
    Ok(out)
}

pub(crate) enum RenderedHtml {
    None,
    Full(String),
    Children(Vec<Option<String>>),
}

impl RenderedHtml {
    fn byte_len(&self) -> usize {
        match self {
            Self::None => 0,
            Self::Full(s) => s.len(),
            Self::Children(list) => list
                .iter()
                .map(|item| item.as_ref().map_or(8, |s| s.len().saturating_add(8)))
                .fold(0usize, usize::saturating_add),
        }
    }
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

pub(crate) fn encode_edit_result_unlimited<'a>(env: Env<'a>, result: EditResult) -> Term<'a> {
    match result {
        EditResult::Ok { updates, new_ids } => {
            let updates_val = tarnish::Value::Array(updates);
            let mut writer = Writer::new(env);
            let updates_term = writer.write(&updates_val);
            let base = writer.begin_map();
            writer.entry("updates", updates_term);
            writer.entry("newIds", new_ids.encode(env));
            let map = writer.map(base);
            (atoms::ok(), map).encode(env)
        }
        EditResult::Refused { reason } => {
            let mut writer = Writer::new(env);
            let base = writer.begin_map();
            writer.entry("refused", reason.encode(env));
            let map = writer.map(base);
            (atoms::ok(), map).encode(env)
        }
        _ => (atoms::error(), "unexpected edit result").encode(env),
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
    ctx: &mut BudgetedEnv<'a>,
    target: &TargetSchema,
    before: Option<(&Node<'static>, Term<'a>, Base)>,
    before_html_weight: usize,
    result: ValidatedApplyResult<'static>,
    opts: &ApplyOpts,
) -> Answer<'a> {
    match result {
        ValidatedApplyResult::Ok(validated) => {
            if opts.html_mode != HtmlMode::None {
                ctx.charge_html_serialize_growth(before_html_weight, validated.doc())?;
            }
            let rendered = match render_html_for_mode(
                target,
                validated.doc(),
                opts.html_mode,
                opts.skip_first_override.as_ref(),
            ) {
                Ok(rendered) => rendered,
                Err(err) => return Ok(ctx.error(err)),
            };
            ctx.charge_write(rendered.byte_len())?;
            let state = validated.id_list().save_compact_json_string();
            ctx.charge_write(state.len())?;
            let doc_term = ctx.write_doc(validated.doc(), before, opts.encoding)?;
            let handle = match opts.return_handle {
                HandleReturn::Include => {
                    Some(ResourceArc::new(ArticulatedDocResource { doc: validated }))
                }
                HandleReturn::Omit => None,
            };
            Ok(encode_applied_payload(
                ctx.env(),
                doc_term,
                state,
                rendered,
                handle,
            ))
        }
        ValidatedApplyResult::Conflict { reason } => Ok(ctx.conflict_map(reason)),
        _ => Ok(ctx.error("unexpected apply result")),
    }
}
