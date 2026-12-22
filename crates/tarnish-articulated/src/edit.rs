//! Content-agnostic `updates_from_edit` covering all articulated XML ops (`replace`, `mark`,
//! `set`, `insert`, `delete`, `split`, `join`, `rewrite`) on `tarnish`.
//!
//! External edit JSON is parsed once at the boundary into the closed [`EditOp`] enum so
//! impossible field combinations (`nth` without `find`, `attrs` on mark remove, undeclared keys
//! such as `newBlockAttrs`) cannot reach internal op execution.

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

/// Text needle target inside a block (`find` with optional 1-based `nth` occurrence).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct FindTarget {
    pub find: String,
    pub nth: Option<usize>,
}

/// Mark edit action: `Add` carries optional XML attributes; `Remove` carries none.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MarkAction {
    Add { attrs: Vec<(String, String)> },
    Remove,
}

/// Insertion position relative to the target block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum InsertAt {
    Before,
    After,
    Start,
    End,
}

/// Closed typed representation of a structured articulated XML edit.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EditOp {
    Replace {
        in_block: String,
        content: String,
        target: Option<FindTarget>,
    },
    Mark {
        in_block: String,
        target: FindTarget,
        mark: String,
        action: MarkAction,
    },
    Set {
        ids: Vec<String>,
        node_type: Option<String>,
        attrs: Vec<(String, String)>,
    },
    Insert {
        at: InsertAt,
        id: String,
        content: String,
    },
    Delete {
        ids: Vec<String>,
    },
    Split {
        before: String,
        into: String,
    },
    Join {
        first: String,
        second: String,
        separator: Option<String>,
    },
    Rewrite {
        content: String,
    },
}

impl EditOp {
    /// Parse an untrusted edit JSON object into a typed [`EditOp`], rejecting unknown keys and
    /// invalid field combinations at the boundary.
    pub fn from_json(edit: &Value) -> Result<Self> {
        let obj = edit
            .as_object()
            .ok_or_else(|| Error::Type("edit must be an object".into()))?;
        let op = obj
            .get("op")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Type("edit missing op".into()))?;

        match op {
            "replace" => {
                check_allowed_keys(obj, op, &["op", "in", "content", "find", "nth"])?;
                let in_block = require_str(obj, "in", "replace")?.to_owned();
                let content = require_str(obj, "content", "replace")?.to_owned();
                let find = optional_str(obj, "find")?;
                let nth = parse_optional_nth(obj.get("nth"))?;
                let target = match (find, nth) {
                    (Some(needle), nth) => Some(FindTarget {
                        find: needle.to_owned(),
                        nth,
                    }),
                    (None, Some(_)) => {
                        return Err(Error::Other(
                            "replace edit \"nth\" requires \"find\"".into(),
                        ));
                    }
                    (None, None) => None,
                };
                Ok(Self::Replace {
                    in_block,
                    content,
                    target,
                })
            }
            "mark" => {
                check_allowed_keys(
                    obj,
                    op,
                    &["op", "in", "find", "nth", "action", "mark", "attrs"],
                )?;
                let in_block = require_str(obj, "in", "mark")?.to_owned();
                let find = require_str(obj, "find", "mark")?.to_owned();
                let nth = parse_optional_nth(obj.get("nth"))?;
                let mark = require_str(obj, "mark", "mark")?.to_owned();
                let action_str = require_str(obj, "action", "mark")?;
                let action = match action_str {
                    "add" => MarkAction::Add {
                        attrs: parse_attr_entries(obj.get("attrs"))?,
                    },
                    "remove" => {
                        if obj.get("attrs").is_some_and(|v| !v.is_null()) {
                            return Err(Error::Other("mark remove does not take \"attrs\"".into()));
                        }
                        MarkAction::Remove
                    }
                    other => return Err(Error::Other(format!("invalid mark action \"{other}\""))),
                };
                Ok(Self::Mark {
                    in_block,
                    target: FindTarget { find, nth },
                    mark,
                    action,
                })
            }
            "set" => {
                check_allowed_keys(obj, op, &["op", "ids", "type", "attrs"])?;
                let ids = parse_string_list(obj.get("ids"), "set")?;
                if ids.is_empty() {
                    return Err(Error::Other("set names no blocks".into()));
                }
                let node_type = optional_str(obj, "type")?.map(str::to_owned);
                let attrs = parse_attr_entries(obj.get("attrs"))?;
                if node_type.is_none() && attrs.is_empty() {
                    return Err(Error::Other("set takes a type, attributes, or both".into()));
                }
                Ok(Self::Set {
                    ids,
                    node_type,
                    attrs,
                })
            }
            "insert" => {
                check_allowed_keys(obj, op, &["op", "at", "id", "content"])?;
                let at = match require_str(obj, "at", "insert")? {
                    "before" => InsertAt::Before,
                    "after" => InsertAt::After,
                    "start" => InsertAt::Start,
                    "end" => InsertAt::End,
                    other => return Err(Error::Other(format!("invalid insert at \"{other}\""))),
                };
                let id = require_str(obj, "id", "insert")?.to_owned();
                let content = require_str(obj, "content", "insert")?.to_owned();
                Ok(Self::Insert { at, id, content })
            }
            "delete" => {
                check_allowed_keys(obj, op, &["op", "ids"])?;
                let ids = parse_string_list(obj.get("ids"), "delete")?;
                if ids.is_empty() {
                    return Err(Error::Other("delete names no blocks".into()));
                }
                Ok(Self::Delete { ids })
            }
            "split" => {
                check_allowed_keys(obj, op, &["op", "before", "into"])?;
                let before = require_str(obj, "before", "split")?.to_owned();
                let into = require_str(obj, "into", "split")?.to_owned();
                Ok(Self::Split { before, into })
            }
            "join" => {
                check_allowed_keys(obj, op, &["op", "first", "second", "separator"])?;
                let first = require_str(obj, "first", "join")?.to_owned();
                let second = require_str(obj, "second", "join")?.to_owned();
                let separator = optional_str(obj, "separator")?.map(str::to_owned);
                Ok(Self::Join {
                    first,
                    second,
                    separator,
                })
            }
            "rewrite" => {
                check_allowed_keys(obj, op, &["op", "content"])?;
                let content = require_str(obj, "content", "rewrite")?.to_owned();
                Ok(Self::Rewrite { content })
            }
            other => Err(Error::Other(format!("unsupported edit op: {other}"))),
        }
    }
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

/// Parse `edit` JSON into an [`EditOp`] and apply it to `(doc, id_list)` to produce articulated
/// `Update[]` + `newIds`.
#[must_use]
pub fn updates_from_edit(
    doc: &Node<'_>,
    id_list: &IdList,
    edit: &Value,
    bunch_prefix: &str,
    opts: &EditOptions<'_>,
) -> EditResult {
    let op = match EditOp::from_json(edit) {
        Ok(op) => op,
        Err(err) => {
            return EditResult::Refused {
                reason: err.to_string(),
            };
        }
    };
    updates_from_edit_op(doc, id_list, &op, bunch_prefix, opts)
}

/// Apply an already-parsed [`EditOp`] to `(doc, id_list)` and generate articulated `Update[]` +
/// `newIds`.
#[must_use]
pub fn updates_from_edit_op(
    doc: &Node<'_>,
    id_list: &IdList,
    op: &EditOp,
    bunch_prefix: &str,
    opts: &EditOptions<'_>,
) -> EditResult {
    match run_edit(doc, id_list, op, bunch_prefix, opts) {
        Ok(output) => EditResult::Ok {
            updates: output.updates,
            new_ids: output.new_ids,
        },
        Err(err) => EditResult::Refused {
            reason: err.to_string(),
        },
    }
}

fn require_str<'a>(obj: &'a json::Map, field: &str, op: &str) -> Result<&'a str> {
    obj.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type(format!("{op} edit missing \"{field}\"")))
}

fn optional_str<'a>(obj: &'a json::Map, field: &str) -> Result<Option<&'a str>> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(Some)
            .ok_or_else(|| Error::Type(format!("edit \"{field}\" must be a string"))),
    }
}

fn parse_string_list(val: Option<&Value>, op: &str) -> Result<Vec<String>> {
    let arr = val
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Type(format!("{op} edit missing ids")))?;
    let mut ids = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| Error::Type(format!("{op} id must be a string")))?;
        ids.push(s.to_owned());
    }
    Ok(ids)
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
            if let Some(text) = node.text() {
                new_text.push_str(&text.to_string_lossy());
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
    op: &EditOp,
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
        EditOp::Replace {
            in_block,
            content,
            target,
        } => op_replace(
            doc,
            id_list,
            &schema,
            in_block,
            content,
            target.as_ref(),
            ctx,
            &mut tr,
            &mut matches,
        )?,
        EditOp::Mark {
            in_block,
            target,
            mark,
            action,
        } => op_mark(
            doc,
            id_list,
            &schema,
            in_block,
            target,
            mark,
            action,
            ctx,
            &mut tr,
            &mut matches,
        )?,
        EditOp::Set {
            ids,
            node_type,
            attrs,
        } => op_set(
            doc,
            id_list,
            &schema,
            ids,
            node_type.as_deref(),
            attrs,
            &mut new_attrs,
            ctx,
            &mut tr,
            &mut intents,
        )?,
        EditOp::Insert { at, id, content } => op_insert(
            doc,
            id_list,
            &schema,
            *at,
            id,
            content,
            &mut new_attrs,
            ctx,
            &mut tr,
            &mut intents,
        )?,
        EditOp::Delete { ids } => op_delete(doc, id_list, ids, &mut tr)?,
        EditOp::Split { before, into } => op_split(
            doc,
            id_list,
            &schema,
            before,
            into,
            &mut new_attrs,
            ctx,
            &mut tr,
        )?,
        EditOp::Join {
            first,
            second,
            separator,
        } => op_join(
            doc,
            id_list,
            &schema,
            first,
            second,
            separator.as_deref(),
            &mut tr,
        )?,
        EditOp::Rewrite { content } => {
            rewrite::run_rewrite(doc, id_list, &schema, content, &mut new_attrs, ctx, &mut tr)?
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

#[expect(
    clippy::too_many_arguments,
    reason = "typed op execution receives parsed EditOp fields directly"
)]
fn op_replace<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    schema: &Schema,
    block_id_str: &str,
    content: &str,
    target: Option<&FindTarget>,
    ctx: ParseContext<'_>,
    tr: &mut Transform<'a>,
    matches: &mut Vec<(usize, usize)>,
) -> Result<()> {
    let hit = if let Some(target) = target {
        let hit = find::find_match(doc, id_list, block_id_str, &target.find, target.nth)?;
        matches.push((hit.pos + 1 + hit.start, hit.pos + 1 + hit.end));
        hit
    } else {
        let hit = find::whole_text_block(doc, id_list, block_id_str)?;
        matches.push((hit.pos, hit.pos + hit.block.node_size()));
        hit
    };

    let trim = if target.is_none() && hit.block.node_type().whitespace() != tarnish::Whitespace::Pre
    {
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

#[expect(
    clippy::too_many_arguments,
    reason = "typed op execution receives parsed EditOp fields directly"
)]
fn op_mark<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    schema: &Schema,
    block_id_str: &str,
    target: &FindTarget,
    mark_name: &str,
    action: &MarkAction,
    ctx: ParseContext<'_>,
    tr: &mut Transform<'a>,
    matches: &mut Vec<(usize, usize)>,
) -> Result<()> {
    let hit = find::find_match(doc, id_list, block_id_str, &target.find, target.nth)?;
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
        MarkAction::Add { attrs } => {
            let attr_map = xml_parse::build_attrs_map(
                &mark_type.spec().attrs,
                TypeKind::Mark,
                mark_type.name(),
                attrs,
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
        MarkAction::Remove => {
            tr.remove_mark(from, to, Some(MarkMatch::Type(mark_type)))?;
            Ok(())
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "typed op execution receives parsed EditOp fields directly"
)]
fn op_set<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    schema: &Schema,
    ids: &[String],
    new_type_name: Option<&str>,
    entries: &[(String, String)],
    new_attrs: &mut NewBlockAttrs,
    ctx: ParseContext<'_>,
    tr: &mut Transform<'a>,
    intents: &mut Vec<Option<StepIntent>>,
) -> Result<()> {
    let mut seen: FxHashSet<&str> =
        FxHashSet::with_capacity_and_hasher(ids.len(), Default::default());
    let mut located = Vec::with_capacity(ids.len());
    for id_str in ids {
        if !seen.insert(id_str.as_str()) {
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
            entries,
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
    reason = "typed op execution receives parsed EditOp fields directly"
)]
fn op_insert<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    schema: &Schema,
    at: InsertAt,
    id_str: &str,
    content_xml: &str,
    new_attrs: &mut NewBlockAttrs,
    ctx: ParseContext<'_>,
    tr: &mut Transform<'a>,
    intents: &mut Vec<Option<StepIntent>>,
) -> Result<()> {
    let blocks = xml_parse::parse_block_nodes(schema, content_xml, new_attrs, ctx)?;
    if blocks.is_empty() {
        return Err(Error::Other("insert content is empty".into()));
    }
    let fragment = Fragment::from_array(blocks);
    let target = find::locate_block(doc, id_list, id_str)?;
    let insert_pos = match at {
        InsertAt::Before => target.pos,
        InsertAt::After => target.pos + target.node.node_size(),
        InsertAt::Start | InsertAt::End => {
            if !is_container(&target.node.node_type()) {
                return Err(Error::Other(format!(
                    "{id_str} holds no blocks; use before or after"
                )));
            }
            let inside = doc.resolve(target.pos + 1)?;
            let count = target.node.child_count();
            let depth = inside.depth();
            let mut chosen = if at == InsertAt::End {
                inside.pos_at_index(count, depth)
            } else {
                inside.pos_at_index(0, depth)
            };
            for step in 0..=count {
                let idx = if at == InsertAt::End {
                    count - step
                } else {
                    step
                };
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
    if at == InsertAt::Before {
        intents.push(Some(StepIntent::Before));
    }
    Ok(())
}

fn op_delete<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    ids: &[String],
    tr: &mut Transform<'a>,
) -> Result<()> {
    let mut seen: FxHashSet<&str> =
        FxHashSet::with_capacity_and_hasher(ids.len(), Default::default());
    let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(ids.len());
    for id_str in ids {
        if !seen.insert(id_str.as_str()) {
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

#[expect(
    clippy::too_many_arguments,
    reason = "typed op execution receives parsed EditOp fields directly"
)]
fn op_split<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    schema: &Schema,
    before_str: &str,
    into_xml: &str,
    new_attrs: &mut NewBlockAttrs,
    ctx: ParseContext<'_>,
    tr: &mut Transform<'a>,
) -> Result<()> {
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
    first_str: &str,
    second_str: &str,
    separator: Option<&str>,
    tr: &mut Transform<'a>,
) -> Result<()> {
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
