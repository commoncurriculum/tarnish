//! Content-agnostic `updates_from_edit` covering all articulated XML ops (`replace`, `mark`,
//! `set`, `insert`, `delete`, `split`, `join`, `rewrite`) on `tarnish`.
//!
//! External edit JSON is parsed once at the boundary into the closed [`EditOp`] enum so
//! impossible field combinations (`nth` without `find`, `attrs` on mark remove, undeclared keys
//! such as `newBlockAttrs`) cannot reach internal op execution.

mod ops;
mod parse;

pub use parse::{EditOp, FindTarget, InsertAt, MarkAction};

use tarnish::transform::{Mappable, Step, StepResult, Transform};
use tarnish::{Error, Fragment, Mark, Node, Result, Slice, Value, json};

use crate::attr_schema::AttrSchemas;
use crate::find;
use crate::generate::{self, StepIntent};
use crate::id_list::{ElementIdGenerator, IdList};
use crate::rewrite;
use crate::word_diff;
use crate::xml::XmlOptions;
use crate::xml_parse::{NewBlockAttrs, ParseContext};
use ops::EditCtx;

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
    let block_type = block.node_type();
    for node in &parsed_nodes {
        for mark in node.marks().iter() {
            let mark_type = mark.mark_type();
            if !block_type.allows_mark_type(&mark_type) {
                return Err(Error::Other(format!(
                    "<{}> can't hold <{}>",
                    block_type.name(),
                    mark_type.name()
                )));
            }
        }
    }
    let existing_text = block
        .text_between(
            0,
            block.content().size(),
            Some(&tarnish::Text::from("\n")),
            None,
        )?
        .to_string_lossy()
        .into_owned();
    crate::xml_parse::check_inline_text_guards(
        schema,
        &parsed_nodes,
        &existing_text,
        &[block_type],
    )?;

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
    let parse_ctx = ParseContext {
        xml_opts: opts.xml_opts.unwrap_or(&default_xml_opts),
        attr_schemas: opts.attr_schemas,
    };

    let schema = doc.schema().clone();
    let mut tr = Transform::new(doc.clone());
    let mut intents: Vec<Option<StepIntent>> = Vec::new();
    let mut matches: Vec<(usize, usize)> = Vec::new();
    let mut new_attrs =
        NewBlockAttrs::default().with_object_id_types(opts.new_block_id_types.iter().cloned());

    {
        let mut ctx = EditCtx {
            doc,
            id_list,
            schema: &schema,
            new_attrs: &mut new_attrs,
            parse_ctx,
            tr: &mut tr,
            matches: &mut matches,
            intents: &mut intents,
        };

        match op {
            EditOp::Replace {
                in_block,
                content,
                target,
            } => ctx.op_replace(in_block, content, target.as_ref())?,
            EditOp::Mark {
                in_block,
                target,
                mark,
                action,
            } => ctx.op_mark(in_block, target, mark, action)?,
            EditOp::Set {
                ids,
                node_type,
                attrs,
            } => ctx.op_set(ids, node_type.as_deref(), attrs)?,
            EditOp::Insert { at, id, content } => ctx.op_insert(*at, id, content)?,
            EditOp::Delete { ids } => ctx.op_delete(ids)?,
            EditOp::Split { before, into } => ctx.op_split(before, into)?,
            EditOp::Join {
                first,
                second,
                separator,
            } => ctx.op_join(first, second, separator.as_deref())?,
            EditOp::Rewrite { content } => rewrite::run_rewrite(
                ctx.doc,
                ctx.id_list,
                ctx.schema,
                content,
                ctx.new_attrs,
                ctx.parse_ctx,
                ctx.tr,
            )?,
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
