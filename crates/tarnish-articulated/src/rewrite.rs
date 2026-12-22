//! In-place ID-preserving `rewrite` op matching `articulated-ops`: diffs attributes, inline
//! content, and child gaps around kept blocks (including `<keep id="..."/>`) without moving or
//! recreating kept IDs.

use rustc_hash::{FxHashMap, FxHashSet};
use tarnish::js::stack;
use tarnish::transform::{Mappable, Step, Transform};
use tarnish::{Error, Fragment, Node, Result, Schema, Slice, json};

use crate::attr_schema::TypeKind;
use crate::edit::{MarkInheritance, apply_checked, replace_inline, set_changed_attrs};
use crate::find::{self, LocatedBlock};
use crate::id_list::IdList;
use crate::xml_parse::{self, IdAttr, NewBlockAttrs, ParseContext, XmlNode};

enum RewriteNode<'a> {
    Text {
        id: String,
        tag: String,
        attrs: json::Map,
        inline: Vec<Node<'a>>,
    },
    Container {
        id: String,
        tag: String,
        attrs: json::Map,
        children: Vec<ChildItem<'a>>,
    },
    Leaf {
        id: String,
        tag: String,
        attrs: json::Map,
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
        .filter(|node| !matches!(node, XmlNode::Text(text) if text.trim().is_empty()))
        .collect();
    if elems.is_empty() {
        return Err(Error::Other("rewrite holds no nodes".into()));
    }

    let mut targets = Vec::with_capacity(elems.len());
    let mut seen_ids: FxHashSet<String> =
        FxHashSet::with_capacity_and_hasher(elems.len(), Default::default());
    for elem in elems {
        let rewrite = parse_rewrite_node(schema, elem, new_attrs, ctx)?;
        let id = rewrite.id().to_owned();
        if !seen_ids.insert(id.clone()) {
            return Err(Error::Other(format!(
                "{id} written twice in the same rewrite"
            )));
        }
        let located = find::locate_block(doc, id_list, &id)?;
        targets.push(RewriteTarget { rewrite, located });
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
        return Err(Error::Other(
            "<keep> takes the id of the node it keeps".into(),
        ));
    };
    let kept = attrs
        .iter()
        .find(|(key, _)| key == "id")
        .map(|(_, val)| val.as_str())
        .filter(|val| !val.is_empty())
        .ok_or_else(|| Error::Other("<keep> takes the id of the node it keeps".into()))?;
    for (key, _) in attrs {
        if key != "id" {
            return Err(Error::Other(format!("<keep> has no attribute \"{key}\"")));
        }
    }
    if !children.is_empty() {
        return Err(Error::Other(format!(
            "<keep> holds no content; write it as <keep id=\"{kept}\"/>"
        )));
    }
    Ok(kept.to_owned())
}

fn parse_rewrite_node(
    schema: &Schema,
    xml_node: &XmlNode,
    new_attrs: &mut NewBlockAttrs,
    ctx: ParseContext<'_>,
) -> Result<RewriteNode<'static>> {
    stack::grow(|| parse_rewrite_node_inner(schema, xml_node, new_attrs, ctx))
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
    let attr_map = xml_parse::build_attrs_map(
        &node_type.spec().attrs,
        attrs,
        IdAttr::Skip,
        Some((node_type.name(), ctx.xml_opts)),
    )?;

    if node_type.is_leaf() {
        return Ok(RewriteNode::Leaf {
            id,
            tag: tag.clone(),
            attrs: attr_map,
        });
    }
    if node_type.inline_content() {
        let inline = xml_parse::collect_inline_from_xml(schema, children, ctx)?;
        return Ok(RewriteNode::Text {
            id,
            tag: tag.clone(),
            attrs: attr_map,
            inline,
        });
    }

    let mut out_children = Vec::with_capacity(children.len());
    for child in children {
        match child {
            XmlNode::Text(text) if text.trim().is_empty() => {}
            XmlNode::Text(text) => {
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
        attrs: attr_map,
        children: out_children,
    })
}

fn validate_merged_rewrite_attrs(
    node: &Node<'_>,
    updates: &json::Map,
    ctx: ParseContext<'_>,
) -> Result<()> {
    let Some(schemas) = ctx.attr_schemas else {
        return Ok(());
    };
    if updates.is_empty() {
        return Ok(());
    }
    let mut merged = node.attrs().to_map();
    for (key, value) in updates {
        merged.insert(key.clone(), value.clone());
    }
    schemas
        .validate_map(TypeKind::Node, node.node_type().name(), &merged)
        .map_err(Error::Other)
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
            set_changed_attrs(tr, &node, pos, attrs)
        }
        RewriteNode::Text { attrs, inline, .. } => {
            if !node.node_type().inline_content() {
                return Err(Error::Other("node kind mismatch in rewrite".into()));
            }
            validate_merged_rewrite_attrs(&node, &attrs, ctx)?;
            set_changed_attrs(tr, &node, pos, attrs)?;
            let mapped_pos = tr.mapping().map(pos, 1);
            let current_node = tr
                .doc()
                .node_at(mapped_pos)?
                .ok_or_else(|| Error::Other("block missing during rewrite".into()))?;
            let end = current_node.content().size();
            replace_inline(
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
            set_changed_attrs(tr, &node, pos, attrs)?;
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
        match item {
            ChildItem::New(new_node) => pending.push(new_node),
            ChildItem::Keep(child_id) => {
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
                    item: KeptAction::Keep,
                    existing_node,
                    existing_pos: located.pos,
                });
            }
            ChildItem::Rewrite(rewrite) => {
                let child_id = rewrite.id().to_owned();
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
                    item: KeptAction::Rewrite(rewrite),
                    existing_node,
                    existing_pos: located.pos,
                });
            }
        }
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
        apply_checked(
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
    apply_checked(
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
