//! In-place ID-preserving `rewrite` op matching `articulated-ops`: diffs attributes, inline
//! content, and child gaps around kept blocks without moving or recreating kept IDs.

use std::collections::{HashMap, HashSet};

use tarnish::transform::{Mappable, Step, StepResult, Transform};
use tarnish::{Error, Fragment, Node, Result, Schema, Slice, json};

use crate::edit::replace_inline;
use crate::find::locate_block;
use crate::id_list::IdList;
use crate::xml_parse::{
    XmlNode, build_attrs_map, build_block_node, collect_inline_from_xml, parse_xml_fragment,
};

enum RewriteNode<'a> {
    Text {
        id: String,
        attrs: json::Map,
        inline: Vec<Node<'a>>,
    },
    Container {
        id: String,
        attrs: json::Map,
        children: Vec<ChildItem<'a>>,
    },
    Leaf {
        id: String,
        attrs: json::Map,
    },
}

enum ChildItem<'a> {
    Rewrite(RewriteNode<'a>),
    New(Node<'a>),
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

pub(crate) fn run_rewrite<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    schema: &Schema,
    content_xml: &str,
    tr: &mut Transform<'a>,
) -> Result<()> {
    let ast = parse_xml_fragment(content_xml)?;
    let elems: Vec<&XmlNode> = ast
        .iter()
        .filter(|n| !matches!(n, XmlNode::Text(t) if t.trim().is_empty()))
        .collect();
    if elems.is_empty() {
        return Err(Error::Other("rewrite holds no nodes".into()));
    }

    let mut targets = Vec::with_capacity(elems.len());
    let mut seen_ids = HashSet::new();
    for elem in elems {
        let rw = parse_rewrite_node(schema, elem)?;
        let id = rw.id().to_owned();
        if !seen_ids.insert(id.clone()) {
            return Err(Error::Other(
                format!("{id} written twice in the same rewrite").into(),
            ));
        }
        let located = locate_block(doc, id_list, &id)?;
        targets.push((rw, located));
    }

    for i in 0..targets.len() {
        let (node_a, pos_a) = &targets[i].1;
        for (j, (_, (node_b, pos_b))) in targets.iter().enumerate() {
            if i != j && *pos_a > *pos_b && *pos_a < *pos_b + node_b.node_size() {
                return Err(Error::Other(
                    format!(
                        "{} is inside another node in the same rewrite",
                        targets[i].0.id()
                    )
                    .into(),
                ));
            }
        }
        let _ = node_a;
    }

    for (rw, (node, pos)) in targets {
        rewrite_node(doc, id_list, tr, rw, node, pos)?;
    }
    Ok(())
}

impl RewriteNode<'_> {
    fn id(&self) -> &str {
        match self {
            Self::Text { id, .. } | Self::Container { id, .. } | Self::Leaf { id, .. } => id,
        }
    }
}

fn parse_rewrite_node(schema: &Schema, xml_node: &XmlNode) -> Result<RewriteNode<'static>> {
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
        .find(|(k, _)| k == "id")
        .map(|(_, v)| v.clone())
        .ok_or_else(|| {
            Error::Other(
                format!("rewrite holds nodes written with their ids, but <{tag}> has none").into(),
            )
        })?;
    let nt = schema
        .node_type(tag)
        .ok_or_else(|| Error::Other(format!("unknown block type <{tag}>").into()))?;
    if nt.is_inline() {
        return Err(Error::Other(
            format!("<{tag}> is inline, not a block").into(),
        ));
    }
    let attr_map = build_attrs_map(&nt.spec().attrs, attrs, true)?;

    if nt.is_leaf() {
        return Ok(RewriteNode::Leaf {
            id,
            attrs: attr_map,
        });
    }
    if nt.inline_content() {
        let inline = collect_inline_from_xml(schema, children)?;
        return Ok(RewriteNode::Text {
            id,
            attrs: attr_map,
            inline,
        });
    }

    let mut out_children = Vec::new();
    for child in children {
        match child {
            XmlNode::Text(t) if t.trim().is_empty() => {}
            XmlNode::Text(t) => {
                return Err(Error::Other(
                    format!("unexpected text {:?} inside container <{tag}>", t.trim()).into(),
                ));
            }
            XmlNode::Element { attrs: c_attrs, .. } => {
                if c_attrs.iter().any(|(k, _)| k == "id") {
                    out_children.push(ChildItem::Rewrite(parse_rewrite_node(schema, child)?));
                } else {
                    out_children.push(ChildItem::New(build_block_node(schema, child)?));
                }
            }
        }
    }
    Ok(RewriteNode::Container {
        id,
        attrs: attr_map,
        children: out_children,
    })
}

fn rewrite_node<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    tr: &mut Transform<'a>,
    rw: RewriteNode<'a>,
    node: Node<'a>,
    pos: usize,
) -> Result<()> {
    match rw {
        RewriteNode::Leaf { attrs, .. } => {
            if !node.node_type().is_leaf() {
                return Err(Error::Other("node kind mismatch in rewrite".into()));
            }
            set_changed_attrs(tr, &node, pos, attrs)
        }
        RewriteNode::Text { attrs, inline, .. } => {
            if !node.node_type().inline_content() {
                return Err(Error::Other("node kind mismatch in rewrite".into()));
            }
            set_changed_attrs(tr, &node, pos, attrs)?;
            let mapped_pos = tr.mapping().map(pos, 1);
            let cur_node = tr
                .doc()
                .node_at(mapped_pos)?
                .ok_or_else(|| Error::Other("block missing during rewrite".into()))?;
            let end = cur_node.content().size();
            replace_inline(tr, &cur_node, mapped_pos, 0, end, inline, false)
        }
        RewriteNode::Container {
            id,
            attrs,
            children,
        } => {
            if node.node_type().is_leaf() || node.node_type().inline_content() {
                return Err(Error::Other("node kind mismatch in rewrite".into()));
            }
            set_changed_attrs(tr, &node, pos, attrs)?;
            rewrite_children(doc, id_list, tr, &id, children, &node, pos)
        }
    }
}

fn set_changed_attrs<'a>(
    tr: &mut Transform<'a>,
    node: &Node<'a>,
    pos: usize,
    attrs: json::Map,
) -> Result<()> {
    let mapped = tr.mapping().map(pos, 1);
    for (k, v) in attrs {
        let current = node.attrs().get(k.as_str()).map(|val| val.to_value());
        if current.as_ref() != Some(&v) {
            apply_checked(
                tr,
                Step::Attr {
                    pos: mapped,
                    attr: k.into(),
                    value: Some(v),
                },
                "set attribute",
            )?;
        }
    }
    Ok(())
}

fn rewrite_children<'a>(
    doc: &Node<'a>,
    id_list: &IdList,
    tr: &mut Transform<'a>,
    id: &str,
    written: Vec<ChildItem<'a>>,
    node: &Node<'a>,
    pos: usize,
) -> Result<()> {
    let mut child_at: HashMap<usize, Node<'a>> = HashMap::new();
    let mut off = 0usize;
    for i in 0..node.child_count() {
        let child = node.child(i)?;
        child_at.insert(pos + 1 + off, child.clone());
        off += child.node_size();
    }

    let mut cursor = pos + 1;
    let mut kept_positions = HashSet::new();
    let mut pending: Vec<Node<'a>> = Vec::new();
    let mut kept_list: Vec<(RewriteNode<'a>, Node<'a>, usize)> = Vec::new();
    let mut gaps: Vec<Gap<'a>> = Vec::new();

    for item in written {
        match item {
            ChildItem::New(n) => pending.push(n),
            ChildItem::Rewrite(rw) => {
                let child_id = rw.id().to_owned();
                let (_, existing_pos) = locate_block(doc, id_list, &child_id)?;
                let Some(existing_node) = child_at.get(&existing_pos).cloned() else {
                    return Err(Error::Other(
                        format!("{child_id} is not a child of {id}; rewrite can't move nodes")
                            .into(),
                    ));
                };
                if !kept_positions.insert(existing_pos) {
                    return Err(Error::Other(
                        format!("{child_id} is written twice in {id}").into(),
                    ));
                }
                if existing_pos < cursor {
                    return Err(Error::Other(
                        format!("{child_id} is out of order; rewrite can't move nodes").into(),
                    ));
                }
                gaps.push(Gap {
                    from: cursor,
                    to: existing_pos,
                    insert: std::mem::take(&mut pending),
                });
                cursor = existing_pos + existing_node.node_size();
                kept_list.push((rw, existing_node, existing_pos));
            }
        }
    }
    gaps.push(Gap {
        from: cursor,
        to: pos + node.node_size() - 1,
        insert: pending,
    });

    let interior_inactive = gaps
        .get(1..gaps.len().saturating_sub(1))
        .is_none_or(|mid| mid.iter().all(|g| !g.is_active()));

    if !kept_list.is_empty()
        && interior_inactive
        && gaps[0].is_active()
        && gaps[kept_list.len()].is_active()
    {
        let last = gaps.pop().unwrap();
        let first = gaps.remove(0);
        let before = Fragment::from_array(first.insert);
        let after = Fragment::from_array(last.insert);
        let insert_pos = before.size();
        let combined = before.append(&after);
        apply_checked(
            tr,
            Step::ReplaceAround {
                from: tr.mapping().map(first.from, 1),
                to: tr.mapping().map(last.to, -1),
                gap_from: tr.mapping().map(first.to, 1),
                gap_to: tr.mapping().map(last.from, -1),
                slice: Slice::new(combined, 0, 0),
                insert: insert_pos,
                structure: false,
            },
            "rewrite children",
        )?;
        for (rw, existing_node, existing_pos) in kept_list {
            rewrite_node(doc, id_list, tr, rw, existing_node, existing_pos)?;
        }
        return Ok(());
    }

    let last_gap = gaps.pop().unwrap();
    for (gap, (rw, existing_node, existing_pos)) in gaps.into_iter().zip(kept_list.into_iter()) {
        apply_gap(tr, gap)?;
        rewrite_node(doc, id_list, tr, rw, existing_node, existing_pos)?;
    }
    apply_gap(tr, last_gap)?;
    Ok(())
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

fn apply_checked<'a>(tr: &mut Transform<'a>, step: Step<'a>, what: &str) -> Result<()> {
    match tr.maybe_step(step)? {
        StepResult::Ok(_) => Ok(()),
        StepResult::Failed(reason) => Err(Error::Other(format!("cannot {what}: {reason}").into())),
    }
}
