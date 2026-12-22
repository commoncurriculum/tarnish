//! In-place ID-preserving `rewrite` op matching `articulated-ops`: diffs attributes (resetting
//! omitted non-managed attrs to schema defaults), inline content, and child gaps around kept
//! blocks (including `<keep id="..."/>`) without moving or recreating kept IDs.

use rustc_hash::{FxHashMap, FxHashSet};
use tarnish::js::stack;
use tarnish::transform::{Mappable, Step, Transform};
use tarnish::{Error, Fragment, Node, Result, Schema, Slice, Value};

use crate::attr_schema::TypeKind;
use crate::edit::{self, MarkInheritance};
use crate::find::{self, LocatedBlock};
use crate::id_list::IdList;
use crate::xml_parse::{self, IdAttr, NewBlockAttrs, ParseContext, TrimMode, XmlNode};

type RewriteAttrs = Vec<(String, Option<Value>)>;

enum RewriteNode<'a> {
    Text {
        id: String,
        tag: String,
        attrs: RewriteAttrs,
        inline: Vec<Node<'a>>,
    },
    Container {
        id: String,
        tag: String,
        attrs: RewriteAttrs,
        children: Vec<ChildItem<'a>>,
    },
    Leaf {
        id: String,
        tag: String,
        attrs: RewriteAttrs,
    },
}

enum ChildItem<'a> {
    Rewrite(RewriteNode<'a>),
    Keep(String),
    New(Node<'a>),
}

struct KeptChild<'a> {
    item: KeptAction<'a>,
    existing_node: Node<'a>,
    existing_pos: usize,
}

enum KeptAction<'a> {
    Rewrite(RewriteNode<'a>),
    Keep,
}

struct Gap<'a> {
    from: usize,
    to: usize,
    insert: Vec<Node<'a>>,
}

impl Gap<'_> {
    fn is_active(&self) -> bool {
        !self.insert.is_empty() || self.to > self.from
    }
}

struct RewriteTarget<'a> {
    rewrite: RewriteNode<'a>,
    located: LocatedBlock<'a>,
}

pub(crate) fn run_rewrite<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    schema: &Schema,
    content_xml: &str,
    new_attrs: &mut NewBlockAttrs,
    ctx: ParseContext<'_>,
    tr: &mut Transform<'a>,
) -> Result<()> {
    let ast = xml_parse::parse_xml_fragment(content_xml)?;
    let elems: Vec<&XmlNode> = ast
        .iter()
        .filter(|node| {
            !matches!(node, XmlNode::Text(text) | XmlNode::EscapedText(text) if text.trim().is_empty())
        })
        .collect();
    if elems.is_empty() {
        return Err(Error::Other("rewrite holds no nodes".into()));
    }

    let mut targets = Vec::with_capacity(elems.len());
    for elem in elems {
        let rewrite = parse_rewrite_node(schema, elem, new_attrs, ctx)?;
        let located = find::locate_block(doc, id_list, rewrite.id())?;
        targets.push(RewriteTarget { rewrite, located });
    }
    let mut seen_ids: FxHashSet<&str> =
        FxHashSet::with_capacity_and_hasher(targets.len(), Default::default());
    for target in &targets {
        if !seen_ids.insert(target.rewrite.id()) {
            return Err(Error::Other(format!(
                "{} written twice in the same rewrite",
                target.rewrite.id()
            )));
        }
    }

    for i in 0..targets.len() {
        let pos_a = targets[i].located.pos;
        for (j, other) in targets.iter().enumerate() {
            if i != j
                && pos_a > other.located.pos
                && pos_a < other.located.pos + other.located.node.node_size()
            {
                return Err(Error::Other(format!(
                    "{} is inside another node in the same rewrite",
                    targets[i].rewrite.id()
                )));
            }
        }
    }

    for target in targets {
        rewrite_node(
            doc,
            id_list,
            tr,
            target.rewrite,
            target.located.node,
            target.located.pos,
            ctx,
        )?;
    }
    Ok(())
}

impl RewriteNode<'_> {
    fn id(&self) -> &str {
        match self {
            Self::Text { id, .. } | Self::Container { id, .. } | Self::Leaf { id, .. } => id,
        }
    }

    fn tag(&self) -> &str {
        match self {
            Self::Text { tag, .. } | Self::Container { tag, .. } | Self::Leaf { tag, .. } => tag,
        }
    }
}

fn parse_keep(xml_node: &XmlNode) -> Result<String> {
    let XmlNode::Element {
        attrs, children, ..
    } = xml_node
    else {
        return Err(Error::Other("expected <keep> element".into()));
    };
    if !children.is_empty() {
        return Err(Error::Other("<keep> cannot have children".into()));
    }
    let mut id: Option<&str> = None;
    for (key, value) in attrs {
        if key == "id" {
            if id.is_some() {
                return Err(Error::Other("duplicate attribute \"id\" on <keep>".into()));
            }
            id = Some(value.as_str());
        } else {
            return Err(Error::Other(format!(
                "<keep> does not take attribute \"{key}\""
            )));
        }
    }
    id.map(str::to_owned)
        .ok_or_else(|| Error::Other("<keep> requires an id attribute".into()))
}

fn parse_rewrite_node(
    schema: &Schema,
    xml_node: &XmlNode,
    new_attrs: &mut NewBlockAttrs,
    ctx: ParseContext<'_>,
) -> Result<RewriteNode<'static>> {
    stack::grow(|| parse_rewrite_node_inner(schema, xml_node, new_attrs, ctx))
}

fn build_rewrite_attrs(
    node_type: &tarnish::NodeType<'_>,
    entries: &[(String, String)],
    ctx: ParseContext<'_>,
) -> Result<RewriteAttrs> {
    let explicit = xml_parse::build_attrs_map(
        &node_type.spec().attrs,
        TypeKind::Node,
        node_type.name(),
        entries,
        IdAttr::Skip,
        Some((node_type.name(), ctx.xml_opts)),
        ctx.attr_schemas,
    )?;

    // Mirror articulated-ops `visibleDefaults(type)` overlaid with explicitly written XML attrs
    // so omitting an attribute resets it to its schema default (including `undefined` defaults).
    let mut out = Vec::with_capacity(node_type.spec().attrs.len());
    for (attr_name, spec) in &node_type.spec().attrs {
        if attr_name == "id" || ctx.xml_opts.is_managed(node_type.name(), attr_name) {
            continue;
        }
        if let Some(val) = explicit.get(attr_name.as_str()) {
            out.push((attr_name.clone(), Some(val.clone())));
        } else {
            match &spec.default {
                tarnish::AttributeDefault::Value(default_val) => {
                    out.push((attr_name.clone(), Some(default_val.clone())));
                }
                tarnish::AttributeDefault::Undefined => {
                    out.push((attr_name.clone(), None));
                }
                tarnish::AttributeDefault::Required => {}
            }
        }
    }
    Ok(out)
}

fn parse_rewrite_node_inner(
    schema: &Schema,
    xml_node: &XmlNode,
    new_attrs: &mut NewBlockAttrs,
    ctx: ParseContext<'_>,
) -> Result<RewriteNode<'static>> {
    let XmlNode::Element {
        tag,
        attrs,
        children,
    } = xml_node
    else {
        return Err(Error::Other(
            "expected a block XML element in rewrite".into(),
        ));
    };
    let id = attrs
        .iter()
        .find(|(key, _)| key == "id")
        .map(|(_, val)| val.clone())
        .ok_or_else(|| {
            Error::Other(format!(
                "rewrite holds nodes written with their ids, but <{tag}> has none"
            ))
        })?;
    let node_type = schema
        .node_type(tag)
        .ok_or_else(|| Error::Other(format!("unknown block type <{tag}>")))?;
    if node_type.is_inline() {
        return Err(Error::Other(format!("<{tag}> is inline, not a block")));
    }
    let attr_updates = build_rewrite_attrs(&node_type, attrs, ctx)?;

    if node_type.is_leaf() {
        if !children.is_empty() {
            return Err(Error::Other(format!(
                "<{tag}> is a leaf node and cannot have content"
            )));
        }
        return Ok(RewriteNode::Leaf {
            id,
            tag: tag.clone(),
            attrs: attr_updates,
        });
    }
    if node_type.inline_content() {
        let trim = if node_type.whitespace() == tarnish::Whitespace::Pre {
            TrimMode::Preserve
        } else {
            TrimMode::Trim
        };
        let inline = xml_parse::collect_inline_from_xml(schema, children, trim, ctx)?;
        return Ok(RewriteNode::Text {
            id,
            tag: tag.clone(),
            attrs: attr_updates,
            inline,
        });
    }

    let mut out_children = Vec::with_capacity(children.len());
    for child in children {
        match child {
            XmlNode::Text(text) | XmlNode::EscapedText(text) if text.trim().is_empty() => {}
            XmlNode::Text(text) | XmlNode::EscapedText(text) => {
                return Err(Error::Other(format!(
                    "unexpected text {:?} inside container <{tag}>",
                    text.trim()
                )));
            }
            XmlNode::Element {
                tag: child_tag,
                attrs: child_attrs,
                ..
            } => {
                if child_tag == "keep" {
                    out_children.push(ChildItem::Keep(parse_keep(child)?));
                } else if child_attrs.iter().any(|(key, _)| key == "id") {
                    out_children.push(ChildItem::Rewrite(parse_rewrite_node(
                        schema, child, new_attrs, ctx,
                    )?));
                } else {
                    out_children.push(ChildItem::New(xml_parse::build_block_node(
                        schema, child, new_attrs, ctx,
                    )?));
                }
            }
        }
    }
    Ok(RewriteNode::Container {
        id,
        tag: tag.clone(),
        attrs: attr_updates,
        children: out_children,
    })
}

fn validate_merged_rewrite_attrs(
    node: &Node<'_>,
    updates: &RewriteAttrs,
    ctx: ParseContext<'_>,
) -> Result<()> {
    let Some(schemas) = ctx.attr_schemas else {
        return Ok(());
    };
    let any_changed = updates.iter().any(|(key, next)| {
        let current = node.attrs().get(key.as_str()).map(|val| val.to_value());
        current.as_ref() != next.as_ref()
    });
    if !any_changed {
        return Ok(());
    }
    let mut merged = node.attrs().to_map();
    for (key, value) in updates {
        match value {
            Some(val) => {
                merged.insert(key.as_str().into(), val.clone());
            }
            None => {
                merged.remove(key.as_str());
            }
        }
    }
    schemas
        .validate_map(TypeKind::Node, node.node_type().name(), &merged)
        .map_err(|err| Error::Other(err.to_string()))
}

fn rewrite_node<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    tr: &mut Transform<'a>,
    rewrite: RewriteNode<'a>,
    node: Node<'a>,
    pos: usize,
    ctx: ParseContext<'_>,
) -> Result<()> {
    stack::grow(|| rewrite_node_inner(doc, id_list, tr, rewrite, node, pos, ctx))
}

fn rewrite_node_inner<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    tr: &mut Transform<'a>,
    rewrite: RewriteNode<'a>,
    node: Node<'a>,
    pos: usize,
    ctx: ParseContext<'_>,
) -> Result<()> {
    if node.node_type().name() != rewrite.tag() {
        return Err(Error::Other(format!(
            "{} is a <{}>, not a <{}>; change a type with set",
            rewrite.id(),
            node.node_type().name(),
            rewrite.tag()
        )));
    }
    match rewrite {
        RewriteNode::Leaf { attrs, .. } => {
            if !node.node_type().is_leaf() {
                return Err(Error::Other("node kind mismatch in rewrite".into()));
            }
            validate_merged_rewrite_attrs(&node, &attrs, ctx)?;
            edit::set_changed_optional_attrs(tr, &node, pos, attrs)
        }
        RewriteNode::Text { attrs, inline, .. } => {
            if !node.node_type().inline_content() {
                return Err(Error::Other("node kind mismatch in rewrite".into()));
            }
            validate_merged_rewrite_attrs(&node, &attrs, ctx)?;
            edit::set_changed_optional_attrs(tr, &node, pos, attrs)?;
            let mapped_pos = tr.mapping().map(pos, 1);
            let current_node = tr
                .doc()
                .node_at(mapped_pos)?
                .ok_or_else(|| Error::Other("block missing during rewrite".into()))?;
            let end = current_node.content().size();
            edit::replace_inline(
                tr,
                &current_node,
                mapped_pos,
                0,
                end,
                inline,
                MarkInheritance::Explicit,
            )
        }
        RewriteNode::Container {
            id,
            attrs,
            children,
            ..
        } => {
            if node.node_type().is_leaf() || node.node_type().inline_content() {
                return Err(Error::Other("node kind mismatch in rewrite".into()));
            }
            validate_merged_rewrite_attrs(&node, &attrs, ctx)?;
            edit::set_changed_optional_attrs(tr, &node, pos, attrs)?;
            rewrite_children(doc, id_list, tr, &id, children, &node, pos, ctx)
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal child-gap rewriter mirrors rewrite context"
)]
fn rewrite_children<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    tr: &mut Transform<'a>,
    id: &str,
    written: Vec<ChildItem<'a>>,
    node: &Node<'a>,
    pos: usize,
    ctx: ParseContext<'_>,
) -> Result<()> {
    // Store `Option<Node>` so taking an entry marks it consumed without a second HashSet or clone.
    let mut child_at: FxHashMap<usize, Option<Node<'a>>> =
        FxHashMap::with_capacity_and_hasher(node.child_count(), Default::default());
    let mut off = 0usize;
    for index in 0..node.child_count() {
        let child = node.child(index)?;
        let size = child.node_size();
        child_at.insert(pos + 1 + off, Some(child));
        off += size;
    }

    let mut cursor = pos + 1;
    let mut pending: Vec<Node<'a>> = Vec::new();
    let mut kept_list: Vec<KeptChild<'a>> = Vec::new();
    let mut leading_gaps: Vec<Gap<'a>> = Vec::new();

    for item in written {
        let (child_id, action) = match item {
            ChildItem::New(new_node) => {
                pending.push(new_node);
                continue;
            }
            ChildItem::Keep(child_id) => (child_id, KeptAction::Keep),
            ChildItem::Rewrite(rewrite) => {
                let child_id = rewrite.id().to_owned();
                (child_id, KeptAction::Rewrite(rewrite))
            }
        };
        let located = find::locate_block(doc, id_list, &child_id)?;
        let existing_node = take_child(&mut child_at, located.pos, &child_id, id)?;
        if located.pos < cursor {
            return Err(Error::Other(format!(
                "{child_id} is out of order; rewrite can't move nodes"
            )));
        }
        leading_gaps.push(Gap {
            from: cursor,
            to: located.pos,
            insert: std::mem::take(&mut pending),
        });
        cursor = located.pos + existing_node.node_size();
        kept_list.push(KeptChild {
            item: action,
            existing_node,
            existing_pos: located.pos,
        });
    }

    let trailing_gap = Gap {
        from: cursor,
        to: pos + node.node_size() - 1,
        insert: pending,
    };

    let interior_inactive = leading_gaps
        .get(1..)
        .is_none_or(|mid| mid.iter().all(|gap| !gap.is_active()));

    if !kept_list.is_empty()
        && interior_inactive
        && leading_gaps.first().is_some_and(Gap::is_active)
        && trailing_gap.is_active()
    {
        let first = leading_gaps.remove(0);
        let before = Fragment::from_array(first.insert);
        let after = Fragment::from_array(trailing_gap.insert);
        let insert_pos = before.size();
        let combined = before.append(&after);
        edit::apply_checked(
            tr,
            Step::ReplaceAround {
                from: tr.mapping().map(first.from, 1),
                to: tr.mapping().map(trailing_gap.to, -1),
                gap_from: tr.mapping().map(first.to, 1),
                gap_to: tr.mapping().map(trailing_gap.from, -1),
                slice: Slice::new(combined, 0, 0),
                insert: insert_pos,
                structure: false,
            },
            "rewrite children",
        )?;
        for kept in kept_list {
            if let KeptAction::Rewrite(rewrite) = kept.item {
                rewrite_node(
                    doc,
                    id_list,
                    tr,
                    rewrite,
                    kept.existing_node,
                    kept.existing_pos,
                    ctx,
                )?;
            }
        }
        return Ok(());
    }

    for (gap, kept) in leading_gaps.into_iter().zip(kept_list) {
        apply_gap(tr, gap)?;
        if let KeptAction::Rewrite(rewrite) = kept.item {
            rewrite_node(
                doc,
                id_list,
                tr,
                rewrite,
                kept.existing_node,
                kept.existing_pos,
                ctx,
            )?;
        }
    }
    apply_gap(tr, trailing_gap)?;
    Ok(())
}

fn take_child<'a>(
    child_at: &mut FxHashMap<usize, Option<Node<'a>>>,
    existing_pos: usize,
    child_id: &str,
    parent_id: &str,
) -> Result<Node<'a>> {
    match child_at.get_mut(&existing_pos) {
        None => Err(Error::Other(format!(
            "{child_id} is not a child of {parent_id}; rewrite can't move nodes"
        ))),
        Some(slot) => slot
            .take()
            .ok_or_else(|| Error::Other(format!("{child_id} is written twice in {parent_id}"))),
    }
}

fn apply_gap<'a>(tr: &mut Transform<'a>, gap: Gap<'a>) -> Result<()> {
    if !gap.is_active() {
        return Ok(());
    }
    let from = tr.mapping().map(gap.from, 1);
    let to = tr.mapping().map(gap.to, -1);
    let slice = if gap.insert.is_empty() {
        Slice::empty()
    } else {
        Slice::new(Fragment::from_array(gap.insert), 0, 0)
    };
    edit::apply_checked(
        tr,
        Step::Replace {
            from,
            to,
            slice,
            structure: false,
        },
        "rewrite children",
    )
}
