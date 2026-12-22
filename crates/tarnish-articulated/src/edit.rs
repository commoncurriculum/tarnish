//! Content-agnostic `updates_from_edit` covering all articulated XML ops (`replace`, `mark`,
//! `set`, `insert`, `delete`, `split`, `join`, `rewrite`) on `tarnish`.

use rustc_hash::FxHashSet;
use tarnish::transform::{Mappable, MarkMatch, Step, StepResult, Transform};
use tarnish::{Error, Fragment, Mark, Node, NodeType, Result, Schema, Slice, Value, json};

use crate::attr_schema::{AttrSchemas, TypeKind};
use crate::find;
use crate::generate::{self, StepIntent};
use crate::id_list::{self, ElementIdGenerator, IdList};
use crate::rewrite;
use crate::word_diff;
use crate::xml::XmlOptions;
use crate::xml_parse::{self, IdAttr, NewBlockAttrs, ParseContext, TrimMode, XmlNode};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MarkInheritance {
    Inherit,
    Explicit,
}

/// Policy passed to [`updates_from_edit`] for managed attributes, schema validation, and
/// automatic ObjectId generation for newly created blocks.
#[derive(Clone, Copy, Debug, Default)]
#[non_exhaustive]
pub struct EditOptions<'a> {
    xml_opts: Option<&'a XmlOptions>,
    attr_schemas: Option<&'a AttrSchemas>,
    new_block_id_types: &'a [String],
}

impl<'a> EditOptions<'a> {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_xml_opts(mut self, xml_opts: &'a XmlOptions) -> Self {
        self.xml_opts = Some(xml_opts);
        self
    }

    #[must_use]
    pub fn with_attr_schemas(mut self, attr_schemas: &'a AttrSchemas) -> Self {
        self.attr_schemas = Some(attr_schemas);
        self
    }

    #[must_use]
    pub fn with_new_block_id_types(mut self, new_block_id_types: &'a [String]) -> Self {
        self.new_block_id_types = new_block_id_types;
        self
    }
}

/// Outcome of preparing articulated updates from a structured edit.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum EditResult {
    Ok {
        updates: Vec<Value>,
        new_ids: Vec<String>,
    },
    Refused {
        reason: String,
    },
}

struct EditOutput {
    updates: Vec<Value>,
    new_ids: Vec<String>,
}

/// Apply any structured articulated XML edit (`replace`, `mark`, `set`, `insert`, `delete`,
/// `split`, `join`, `rewrite`) to `(doc, id_list)` and generate articulated `Update[]` + `newIds`.
#[must_use]
pub fn updates_from_edit(
    doc: &Node<'_>,
    id_list: &IdList,
    edit: &Value,
    bunch_prefix: &str,
    opts: &EditOptions<'_>,
) -> EditResult {
    match run_edit(doc, id_list, edit, bunch_prefix, opts) {
        Ok(output) => EditResult::Ok {
            updates: output.updates,
            new_ids: output.new_ids,
        },
        Err(err) => EditResult::Refused {
            reason: err.to_string(),
        },
    }
}

fn check_allowed_keys(obj: &json::Map, op: &str, allowed: &[&str]) -> Result<()> {
    for (key, _) in obj {
        if !allowed.contains(&key.as_str()) {
            return Err(Error::Other(format!(
                "unknown field \"{key}\" on {op} edit"
            )));
        }
    }
    Ok(())
}

fn parse_attr_entries(val: Option<&Value>) -> Result<Vec<(String, String)>> {
    let Some(val) = val else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let arr = val
        .as_array()
        .ok_or_else(|| Error::Type("attrs must be an array".into()))?;
    let mut entries = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| Error::Type("attr entry must be an object".into()))?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Type("attr entry missing name".into()))?;
        let value = obj
            .get("value")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Type("attr entry missing value".into()))?;
        entries.push((name.to_owned(), value.to_owned()));
    }
    Ok(entries)
}

fn parse_optional_nth(val: Option<&Value>) -> Result<Option<usize>> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(v) => Ok(Some(id_list::value_to_usize(v, "nth")?)),
    }
}

fn is_container(node_type: &NodeType<'_>) -> bool {
    !node_type.is_leaf() && !node_type.inline_content()
}

pub(crate) fn apply_checked<'a>(tr: &mut Transform<'a>, step: Step<'a>, what: &str) -> Result<()> {
    match tr.maybe_step(step)? {
        StepResult::Ok(_) => Ok(()),
        StepResult::Failed(reason) => Err(Error::Other(format!("cannot {what}: {reason}"))),
    }
}

pub(crate) fn set_changed_attrs<'a>(
    tr: &mut Transform<'a>,
    node: &Node<'a>,
    pos: usize,
    attrs: json::Map,
) -> Result<()> {
    let mapped = tr.mapping().map(pos, 1);
    for (key, value) in attrs {
        let current = node.attrs().get(key.as_str()).map(|val| val.to_value());
        if current.as_ref() != Some(&value) {
            apply_checked(
                tr,
                Step::Attr {
                    pos: mapped,
                    attr: key.into(),
                    value: Some(value),
                },
                "set attribute",
            )?;
        }
    }
    Ok(())
}

pub(crate) fn set_changed_optional_attrs<'a>(
    tr: &mut Transform<'a>,
    node: &Node<'a>,
    pos: usize,
    attrs: Vec<(String, Option<Value>)>,
) -> Result<()> {
    let mapped = tr.mapping().map(pos, 1);
    for (key, value) in attrs {
        let current = node.attrs().get(key.as_str()).map(|val| val.to_value());
        if current != value {
            apply_checked(
                tr,
                Step::Attr {
                    pos: mapped,
                    attr: key,
                    value,
                },
                "set attribute",
            )?;
        }
    }
    Ok(())
}

/// Computes the marks common to every inline node inside `fragment`.
fn common_marks<'a>(fragment: &Fragment<'a>) -> Result<Vec<Mark<'a>>> {
    let count = fragment.child_count();
    if count == 0 {
        return Ok(Vec::new());
    }
    let first = fragment.child(0)?;
    let mut common: Vec<Mark<'a>> = first.marks().iter().collect();
    for index in 1..count {
        let child = fragment.child(index)?;
        let marks = child.marks();
        common.retain(|mark| marks.iter().any(|other| other == *mark));
        if common.is_empty() {
            break;
        }
    }
    Ok(common)
}

/// Replaces `[start, end)` inside `block` with `parsed_nodes`. When `inheritance` is
/// [`MarkInheritance::Inherit`] and `parsed_nodes` is plain unmarked text, diffs at word
/// granularity so untouched words keep their marks and articulated IDs, and inherits the common
/// marks of the replaced span.
pub(crate) fn replace_inline<'a>(
    tr: &mut Transform<'a>,
    block: &Node<'a>,
    block_pos: usize,
    start: usize,
    end: usize,
    parsed_nodes: Vec<Node<'a>>,
    inheritance: MarkInheritance,
) -> Result<()> {
    let schema = block.schema();
    let content_start = block_pos + 1;
    let inherit = inheritance == MarkInheritance::Inherit
        && parsed_nodes
            .iter()
            .all(|node| node.is_text() && node.marks().is_empty());

    if inherit {
        let mut new_text = String::new();
        for node in &parsed_nodes {
            if let Some(text) = node.text().and_then(|t| t.as_str()) {
                new_text.push_str(text);
            }
        }

        let old_frag = block.content().cut(start, end);
        let (old_plain, old_offsets) = find::inline_plain_text(&block.copy(old_frag))?;
        let hunks = word_diff::diff_words(&old_plain, &old_offsets, &new_text);

        for hunk in hunks.into_iter().rev() {
            let sub_start = start + hunk.old_from;
            let sub_end = start + hunk.old_to;
            let slice = if hunk.replacement.is_empty() {
                Slice::empty()
            } else {
                let replaced_frag = block.content().cut(sub_start, sub_end);
                let marks = if replaced_frag.child_count() > 0 {
                    common_marks(&replaced_frag)?
                } else {
                    let resolved = block.resolve(sub_start)?;
                    resolved.marks().iter().collect()
                };
                let text_node = schema.text(hunk.replacement.as_str(), &marks)?;
                Slice::new(Fragment::from_node(text_node), 0, 0)
            };
            tr.replace(content_start + sub_start, content_start + sub_end, &slice)?;
        }
        return Ok(());
    }

    let new_frag = Fragment::from_array(parsed_nodes);
    if block.content().cut(start, end) == new_frag {
        return Ok(());
    }
    let slice = if new_frag.size() == 0 {
        Slice::empty()
    } else {
        Slice::new(new_frag, 0, 0)
    };
    tr.replace(content_start + start, content_start + end, &slice)?;
    Ok(())
}

fn run_edit(
    doc: &Node<'_>,
    id_list: &IdList,
    edit: &Value,
    bunch_prefix: &str,
    opts: &EditOptions<'_>,
) -> Result<EditOutput> {
    if id_list.len() != doc.content().size() {
        return Err(Error::Range(format!(
            "the document has {} character ids for {} positions",
            id_list.len(),
            doc.content().size()
        )));
    }

    let obj = edit
        .as_object()
        .ok_or_else(|| Error::Type("edit must be an object".into()))?;
    let op = obj
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("edit missing op".into()))?;

    let default_xml_opts = XmlOptions::default();
    let ctx = ParseContext {
        xml_opts: opts.xml_opts.unwrap_or(&default_xml_opts),
        attr_schemas: opts.attr_schemas,
    };

    let schema = doc.schema().clone();
    let mut tr = Transform::new(doc.clone());
    let mut intents: Vec<Option<StepIntent>> = Vec::new();
    let mut matches: Vec<(usize, usize)> = Vec::new();

    let mut new_attrs =
        NewBlockAttrs::default().with_object_id_types(opts.new_block_id_types.iter().cloned());

    match op {
        "replace" => {
            check_allowed_keys(obj, op, &["op", "in", "content", "find", "nth"])?;
            op_replace(doc, id_list, &schema, obj, ctx, &mut tr, &mut matches)?;
        }
        "mark" => {
            check_allowed_keys(
                obj,
                op,
                &["op", "in", "find", "nth", "action", "mark", "attrs"],
            )?;
            op_mark(doc, id_list, &schema, obj, ctx, &mut tr, &mut matches)?;
        }
        "set" => {
            check_allowed_keys(obj, op, &["op", "ids", "type", "attrs"])?;
            op_set(
                doc,
                id_list,
                &schema,
                obj,
                &mut new_attrs,
                ctx,
                &mut tr,
                &mut intents,
            )?;
        }
        "insert" => {
            check_allowed_keys(obj, op, &["op", "at", "id", "content"])?;
            op_insert(
                doc,
                id_list,
                &schema,
                obj,
                &mut new_attrs,
                ctx,
                &mut tr,
                &mut intents,
            )?;
        }
        "delete" => {
            check_allowed_keys(obj, op, &["op", "ids"])?;
            op_delete(doc, id_list, obj, &mut tr)?;
        }
        "split" => {
            check_allowed_keys(obj, op, &["op", "before", "into"])?;
            op_split(doc, id_list, &schema, obj, &mut new_attrs, ctx, &mut tr)?;
        }
        "join" => {
            check_allowed_keys(obj, op, &["op", "first", "second", "separator"])?;
            op_join(doc, id_list, &schema, obj, &mut tr)?;
        }
        "rewrite" => {
            check_allowed_keys(obj, op, &["op", "content"])?;
            let content_xml = obj
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::Type("rewrite edit missing \"content\"".into()))?;
            rewrite::run_rewrite(
                doc,
                id_list,
                &schema,
                content_xml,
                &mut new_attrs,
                ctx,
                &mut tr,
            )?;
        }
        other => {
            return Err(Error::Other(format!("unsupported edit op: {other}")));
        }
    }

    if !tr.doc_changed() {
        return Ok(EditOutput {
            updates: Vec::new(),
            new_ids: Vec::new(),
        });
    }

    let mut id_gen = ElementIdGenerator::new(bunch_prefix);
    let generated = generate::generate_updates_with_meta(
        &tr,
        id_list.clone(),
        &mut id_gen,
        &intents,
        &matches,
    )?;
    let new_ids = find::collect_new_block_ids(tr.doc(), &generated.id_list, &id_gen)?;

    Ok(EditOutput {
        updates: generated.updates,
        new_ids,
    })
}

fn op_replace<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    schema: &Schema,
    obj: &json::Map,
    ctx: ParseContext<'_>,
    tr: &mut Transform<'a>,
    matches: &mut Vec<(usize, usize)>,
) -> Result<()> {
    let block_id_str = obj
        .get("in")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("replace edit missing \"in\"".into()))?;
    let content = obj
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("replace edit missing \"content\"".into()))?;
    let find = obj.get("find").and_then(Value::as_str);
    let nth = parse_optional_nth(obj.get("nth"))?;
    if find.is_none() && nth.is_some() {
        return Err(Error::Other(
            "replace edit \"nth\" requires \"find\"".into(),
        ));
    }

    let hit = if let Some(needle) = find {
        let hit = find::find_match(doc, id_list, block_id_str, needle, nth)?;
        matches.push((hit.pos + 1 + hit.start, hit.pos + 1 + hit.end));
        hit
    } else {
        let hit = find::whole_text_block(doc, id_list, block_id_str)?;
        matches.push((hit.pos, hit.pos + hit.block.node_size()));
        hit
    };

    let trim = if find.is_none() && hit.block.node_type().whitespace() != tarnish::Whitespace::Pre {
        TrimMode::Trim
    } else {
        TrimMode::Preserve
    };
    let parsed_nodes = xml_parse::parse_inline_nodes(schema, content, trim, ctx)?;
    replace_inline(
        tr,
        &hit.block,
        hit.pos,
        hit.start,
        hit.end,
        parsed_nodes,
        MarkInheritance::Inherit,
    )
}

fn refuse_excluding_marks(
    block: &Node<'_>,
    start: usize,
    end: usize,
    mark: &Mark<'_>,
) -> Result<()> {
    let adding_type = mark.mark_type();
    let mut conflict: Option<String> = None;
    block.nodes_between(
        start,
        end,
        &mut |node, _, _, _| {
            if conflict.is_some() || !node.is_inline() {
                return Ok(false);
            }
            for existing in node.marks().iter() {
                let existing_type = existing.mark_type();
                if existing_type.name() != adding_type.name()
                    && (adding_type.excludes(&existing_type)
                        || existing_type.excludes(&adding_type))
                {
                    conflict = Some(format!(
                        "<{}> excludes <{}>; remove <{}> first",
                        adding_type.name(),
                        existing_type.name(),
                        existing_type.name()
                    ));
                    return Ok(false);
                }
            }
            Ok(true)
        },
        0,
    )?;
    if let Some(reason) = conflict {
        return Err(Error::Other(reason));
    }
    Ok(())
}

fn op_mark<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    schema: &Schema,
    obj: &json::Map,
    ctx: ParseContext<'_>,
    tr: &mut Transform<'a>,
    matches: &mut Vec<(usize, usize)>,
) -> Result<()> {
    let block_id_str = obj
        .get("in")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("mark edit missing \"in\"".into()))?;
    let needle = obj
        .get("find")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("mark edit missing \"find\"".into()))?;
    let action = obj
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("mark edit missing \"action\"".into()))?;
    let mark_name = obj
        .get("mark")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("mark edit missing \"mark\"".into()))?;
    let nth = parse_optional_nth(obj.get("nth"))?;

    let hit = find::find_match(doc, id_list, block_id_str, needle, nth)?;
    let from = hit.pos + 1 + hit.start;
    let to = hit.pos + 1 + hit.end;
    matches.push((from, to));

    let mark_type = schema
        .mark_type(mark_name)
        .ok_or_else(|| Error::Other(format!("unknown mark <{mark_name}>")))?;

    if !hit.block.node_type().allows_mark_type(&mark_type) {
        return Err(Error::Other(format!(
            "<{}> can't hold <{}>",
            hit.block.node_type().name(),
            mark_type.name()
        )));
    }

    match action {
        "add" => {
            let entries = parse_attr_entries(obj.get("attrs"))?;
            let attr_map = xml_parse::build_attrs_map(
                &mark_type.spec().attrs,
                TypeKind::Mark,
                mark_type.name(),
                &entries,
                IdAttr::Keep,
                None,
                ctx.attr_schemas,
            )?;
            let mark = schema.mark(&mark_type, Some(&attr_map))?;
            if let Some(schemas) = ctx.attr_schemas
                && let Err(reason) =
                    schemas.validate_attrs(TypeKind::Mark, mark_type.name(), &mark.attrs())
            {
                return Err(Error::Other(reason.to_string()));
            }
            refuse_excluding_marks(&hit.block, hit.start, hit.end, &mark)?;
            tr.add_mark(from, to, &mark)?;
            Ok(())
        }
        "remove" => {
            if obj.get("attrs").is_some_and(|v| !v.is_null()) {
                return Err(Error::Other("mark remove does not take \"attrs\"".into()));
            }
            tr.remove_mark(from, to, Some(MarkMatch::Type(mark_type)))?;
            Ok(())
        }
        other => Err(Error::Other(format!("invalid mark action \"{other}\""))),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal op dispatcher mirrors edit state without extra wrapper churn"
)]
fn op_set<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    schema: &Schema,
    obj: &json::Map,
    new_attrs: &mut NewBlockAttrs,
    ctx: ParseContext<'_>,
    tr: &mut Transform<'a>,
    intents: &mut Vec<Option<StepIntent>>,
) -> Result<()> {
    let ids_arr = obj
        .get("ids")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Type("set edit missing ids".into()))?;
    if ids_arr.is_empty() {
        return Err(Error::Other("set names no blocks".into()));
    }
    let new_type_name = obj.get("type").and_then(Value::as_str);
    let entries = parse_attr_entries(obj.get("attrs"))?;
    if new_type_name.is_none() && entries.is_empty() {
        return Err(Error::Other("set takes a type, attributes, or both".into()));
    }

    let mut seen: FxHashSet<&str> =
        FxHashSet::with_capacity_and_hasher(ids_arr.len(), Default::default());
    let mut located = Vec::with_capacity(ids_arr.len());
    for value in ids_arr {
        let id_str = value
            .as_str()
            .ok_or_else(|| Error::Type("set id must be a string".into()))?;
        if !seen.insert(id_str) {
            return Err(Error::Other(format!("{id_str} set twice in the same set")));
        }
        located.push(find::locate_block(doc, id_list, id_str)?);
    }

    for target in located {
        let old_type_name = target.node.node_type().name();
        let target_type = match new_type_name {
            Some(name) => schema
                .node_type(name)
                .ok_or_else(|| Error::Other(format!("unknown block type <{name}>")))?,
            None => target.node.node_type(),
        };
        let retype = target_type.name() != old_type_name;
        let parsed_attrs = xml_parse::build_attrs_map(
            &target_type.spec().attrs,
            TypeKind::Node,
            target_type.name(),
            &entries,
            IdAttr::Keep,
            Some((target_type.name(), ctx.xml_opts)),
            ctx.attr_schemas,
        )?;

        let mapped = tr.mapping().map(target.pos, 1);
        if retype {
            let mut merged = json::Map::new();
            let old_map = target.node.attrs().to_map();
            for (key, _) in &target_type.spec().attrs {
                let target_managed = ctx.xml_opts.is_managed(target_type.name(), key);
                let old_managed = ctx.xml_opts.is_managed(old_type_name, key);
                if target_managed && !old_managed {
                    continue;
                }
                if let Some(val) = old_map.get(key.as_str()) {
                    merged.insert(key.as_str().into(), val.clone());
                }
            }
            if let Some(extra) = new_attrs.take_for(target_type.name()) {
                for (key, val) in extra {
                    if !merged.contains_key(key.as_str()) {
                        merged.insert(key, val);
                    }
                }
            }
            for (key, val) in parsed_attrs {
                merged.insert(key, val);
            }
            let full_attrs = target_type.compute_attrs(Some(&merged))?;
            if let Some(schemas) = ctx.attr_schemas
                && let Err(reason) =
                    schemas.validate_map(TypeKind::Node, target_type.name(), &full_attrs)
            {
                return Err(Error::Other(reason.to_string()));
            }
            let current_node = tr
                .doc()
                .node_at(mapped)?
                .ok_or_else(|| Error::Other("block missing during set".into()))?;
            let wrapper = target_type.create(Some(&full_attrs), Fragment::empty(), &[])?;
            let slice = Slice::new(Fragment::from_node(wrapper), 0, 0);
            let node_size = current_node.node_size();
            let prev_len = tr.steps().len();
            apply_checked(
                tr,
                Step::ReplaceAround {
                    from: mapped,
                    to: mapped + node_size,
                    gap_from: mapped + 1,
                    gap_to: mapped + node_size - 1,
                    slice,
                    insert: 1,
                    structure: true,
                },
                "retype block",
            )?;
            while intents.len() < prev_len {
                intents.push(None);
            }
            intents.push(Some(StepIntent::Retype));
        } else {
            if let Some(schemas) = ctx.attr_schemas {
                let mut merged = target.node.attrs().to_map();
                for (key, val) in &parsed_attrs {
                    merged.insert(key.clone(), val.clone());
                }
                if let Err(reason) =
                    schemas.validate_map(TypeKind::Node, target_type.name(), &merged)
                {
                    return Err(Error::Other(reason.to_string()));
                }
            }
            set_changed_attrs(tr, &target.node, target.pos, parsed_attrs)?;
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal op dispatcher mirrors edit state without extra wrapper churn"
)]
fn op_insert<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    schema: &Schema,
    obj: &json::Map,
    new_attrs: &mut NewBlockAttrs,
    ctx: ParseContext<'_>,
    tr: &mut Transform<'a>,
    intents: &mut Vec<Option<StepIntent>>,
) -> Result<()> {
    let at = obj
        .get("at")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("insert edit missing \"at\"".into()))?;
    let id_str = obj
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("insert edit missing \"id\"".into()))?;
    let content_xml = obj
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("insert edit missing \"content\"".into()))?;

    let blocks = xml_parse::parse_block_nodes(schema, content_xml, new_attrs, ctx)?;
    if blocks.is_empty() {
        return Err(Error::Other("insert content is empty".into()));
    }
    let fragment = Fragment::from_array(blocks);
    let target = find::locate_block(doc, id_list, id_str)?;
    let insert_pos = match at {
        "before" => target.pos,
        "after" => target.pos + target.node.node_size(),
        "start" | "end" => {
            if !is_container(&target.node.node_type()) {
                return Err(Error::Other(format!(
                    "{id_str} holds no blocks; use before or after"
                )));
            }
            let inside = doc.resolve(target.pos + 1)?;
            let count = target.node.child_count();
            let depth = inside.depth();
            let mut chosen = if at == "end" {
                inside.pos_at_index(count, depth)
            } else {
                inside.pos_at_index(0, depth)
            };
            for step in 0..=count {
                let idx = if at == "end" { count - step } else { step };
                if target
                    .node
                    .can_replace(idx, idx, &fragment, 0, fragment.child_count())?
                {
                    chosen = inside.pos_at_index(idx, depth);
                    break;
                }
            }
            chosen
        }
        other => {
            return Err(Error::Other(format!("invalid insert at \"{other}\"")));
        }
    };

    let slice = Slice::new(fragment, 0, 0);
    apply_checked(
        tr,
        Step::Replace {
            from: insert_pos,
            to: insert_pos,
            slice,
            structure: false,
        },
        "insert blocks",
    )?;
    if at == "before" {
        intents.push(Some(StepIntent::Before));
    }
    Ok(())
}

fn op_delete<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    obj: &json::Map,
    tr: &mut Transform<'a>,
) -> Result<()> {
    let ids_arr = obj
        .get("ids")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Type("delete edit missing ids".into()))?;
    if ids_arr.is_empty() {
        return Err(Error::Other("delete names no blocks".into()));
    }
    let mut seen: FxHashSet<&str> =
        FxHashSet::with_capacity_and_hasher(ids_arr.len(), Default::default());
    let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(ids_arr.len());
    for value in ids_arr {
        let id_str = value
            .as_str()
            .ok_or_else(|| Error::Type("delete id must be a string".into()))?;
        if !seen.insert(id_str) {
            return Err(Error::Other(format!(
                "{id_str} listed twice in the same delete"
            )));
        }
        let target = find::locate_block(doc, id_list, id_str)?;
        ranges.push((target.pos, target.pos + target.node.node_size()));
    }
    ranges.sort_by_key(|&(from, _)| from);

    let mut outer: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (from, to) in ranges {
        if let Some(&(_, last_to)) = outer.last()
            && to <= last_to
        {
            continue;
        }
        outer.push((from, to));
    }

    let mut runs: Vec<(usize, usize)> = Vec::with_capacity(outer.len());
    for (from, to) in outer {
        if let Some(last) = runs.last_mut()
            && last.1 == from
            && doc.resolve(last.0)?.same_parent(&doc.resolve(from)?)
        {
            last.1 = to;
        } else {
            runs.push((from, to));
        }
    }
    for (from, to) in runs.into_iter().rev() {
        apply_checked(
            tr,
            Step::Replace {
                from,
                to,
                slice: Slice::empty(),
                structure: false,
            },
            "delete block",
        )?;
    }
    Ok(())
}

fn op_split<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    schema: &Schema,
    obj: &json::Map,
    new_attrs: &mut NewBlockAttrs,
    ctx: ParseContext<'_>,
    tr: &mut Transform<'a>,
) -> Result<()> {
    let before_str = obj
        .get("before")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("split edit missing \"before\"".into()))?;
    let into_xml = obj
        .get("into")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("split edit missing \"into\"".into()))?;

    let target = find::locate_block(doc, id_list, before_str)?;
    let resolved = doc.resolve(target.pos)?;
    if resolved.depth() == 0 {
        return Err(Error::Other(format!(
            "{before_str} is at the top of the document, so there is no block around it to split"
        )));
    }
    let parent = resolved.parent();
    let ast = xml_parse::parse_xml_fragment(into_xml)?;
    let elems: Vec<_> = ast
        .into_iter()
        .filter(|node| !matches!(node, XmlNode::Text(text) if text.trim().is_empty()))
        .collect();
    let [into_elem] = elems.as_slice() else {
        return Err(Error::Other(
            "split \"into\" must be a single container element".into(),
        ));
    };
    let into_node = xml_parse::build_block_shell(schema, into_elem, new_attrs, ctx)?;
    if !is_container(&into_node.node_type()) {
        return Err(Error::Other(format!(
            "<{}> holds no blocks, so it can't take the blocks from {before_str} on",
            into_node.node_type().name()
        )));
    }
    let end = resolved.end(resolved.depth());
    let into_content_size = into_node.content().size();
    let parent_empty = parent.copy(Fragment::empty());
    let slice = Slice::new(Fragment::from_array(vec![parent_empty, into_node]), 1, 0);
    apply_checked(
        tr,
        Step::ReplaceAround {
            from: target.pos,
            to: end + 1,
            gap_from: target.pos,
            gap_to: end,
            slice,
            insert: 2 + into_content_size,
            structure: true,
        },
        "split block",
    )
}

fn op_join<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    schema: &Schema,
    obj: &json::Map,
    tr: &mut Transform<'a>,
) -> Result<()> {
    let first_str = obj
        .get("first")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("join edit missing \"first\"".into()))?;
    let second_str = obj
        .get("second")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type("join edit missing \"second\"".into()))?;
    let separator = obj.get("separator").and_then(Value::as_str);

    let first = find::locate_block(doc, id_list, first_str)?;
    let second = find::locate_block(doc, id_list, second_str)?;
    if first.pos + first.node.node_size() != second.pos
        || !doc
            .resolve(first.pos)?
            .same_parent(&doc.resolve(second.pos)?)
    {
        return Err(Error::Other(format!(
            "{first_str} and {second_str} aren't next to each other"
        )));
    }
    if first.node.node_type().is_leaf() || second.node.node_type().is_leaf() {
        return Err(Error::Other(
            "cannot join leaf blocks with no content".into(),
        ));
    }
    if first.node.node_type().inline_content() != second.node.node_type().inline_content() {
        return Err(Error::Other(format!(
            "cannot join <{}> and <{}>",
            first.node.node_type().name(),
            second.node.node_type().name()
        )));
    }
    let between = match separator {
        Some(sep) if !sep.is_empty() => {
            if !first.node.node_type().inline_content() {
                return Err(Error::Other(
                    "separator only applies when joining text blocks".into(),
                ));
            }
            Fragment::from_node(schema.text(sep, &[])?)
        }
        _ => Fragment::empty(),
    };
    apply_checked(
        tr,
        Step::Replace {
            from: second.pos - 1,
            to: second.pos + 1,
            slice: Slice::new(between, 0, 0),
            structure: true,
        },
        "join those blocks",
    )
}
