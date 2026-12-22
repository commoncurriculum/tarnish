//! Individual XML edit operation executors bundled behind [`EditCtx`].

use rustc_hash::FxHashSet;
use tarnish::transform::{Mappable, MarkMatch, Step, Transform};
use tarnish::{Error, Fragment, Mark, Node, NodeType, Result, Schema, Slice, Value, json};

use super::parse::{FindTarget, InsertAt, MarkAction};
use super::{MarkInheritance, apply_checked, replace_inline, set_changed_attrs};
use crate::attr_schema::TypeKind;
use crate::find;
use crate::generate::StepIntent;
use crate::id_list::IdList;
use crate::xml_parse::{self, IdAttr, NewBlockAttrs, ParseContext, TrimMode, XmlNode};

pub(super) struct EditCtx<'a, 'b> {
    pub(super) doc: &'b Node<'a>,
    pub(super) id_list: &'b IdList,
    pub(super) schema: &'b Schema,
    pub(super) new_attrs: &'b mut NewBlockAttrs,
    pub(super) parse_ctx: ParseContext<'b>,
    pub(super) tr: &'b mut Transform<'a>,
    pub(super) matches: &'b mut Vec<(usize, usize)>,
    pub(super) intents: &'b mut Vec<Option<StepIntent>>,
}

fn is_container(node_type: &NodeType<'_>) -> bool {
    !node_type.is_leaf() && !node_type.inline_content()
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

impl EditCtx<'_, '_> {
    pub(super) fn op_replace(
        &mut self,
        block_id_str: &str,
        content: &str,
        target: Option<&FindTarget>,
    ) -> Result<()> {
        let hit = if let Some(target) = target {
            let hit = find::find_match(
                self.doc,
                self.id_list,
                block_id_str,
                &target.find,
                target.nth,
            )?;
            self.matches
                .push((hit.pos + 1 + hit.start, hit.pos + 1 + hit.end));
            hit
        } else {
            let hit = find::whole_text_block(self.doc, self.id_list, block_id_str)?;
            self.matches
                .push((hit.pos, hit.pos + hit.block.node_size()));
            hit
        };

        let trim =
            if target.is_none() && hit.block.node_type().whitespace() != tarnish::Whitespace::Pre {
                TrimMode::Trim
            } else {
                TrimMode::Preserve
            };
        let parsed_nodes =
            xml_parse::parse_inline_nodes(self.schema, content, trim, self.parse_ctx)?;
        replace_inline(
            self.tr,
            &hit.block,
            hit.pos,
            hit.start,
            hit.end,
            parsed_nodes,
            MarkInheritance::Inherit,
        )
    }

    pub(super) fn op_mark(
        &mut self,
        block_id_str: &str,
        target: &FindTarget,
        mark_name: &str,
        action: &MarkAction,
    ) -> Result<()> {
        let hit = find::find_match(
            self.doc,
            self.id_list,
            block_id_str,
            &target.find,
            target.nth,
        )?;
        let from = hit.pos + 1 + hit.start;
        let to = hit.pos + 1 + hit.end;
        self.matches.push((from, to));

        let mark_type = self
            .schema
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
                    self.parse_ctx.attr_schemas,
                )?;
                let mark = self.schema.mark(&mark_type, Some(&attr_map))?;
                if let Some(schemas) = self.parse_ctx.attr_schemas
                    && let Err(reason) =
                        schemas.validate_attrs(TypeKind::Mark, mark_type.name(), &mark.attrs())
                {
                    return Err(Error::Other(reason.to_string()));
                }
                refuse_excluding_marks(&hit.block, hit.start, hit.end, &mark)?;
                self.tr.add_mark(from, to, &mark)?;
                Ok(())
            }
            MarkAction::Remove => {
                self.tr
                    .remove_mark(from, to, Some(MarkMatch::Type(mark_type)))?;
                Ok(())
            }
        }
    }

    pub(super) fn op_set(
        &mut self,
        ids: &[String],
        new_type_name: Option<&str>,
        entries: &[(String, String)],
    ) -> Result<()> {
        let mut seen: FxHashSet<&str> =
            FxHashSet::with_capacity_and_hasher(ids.len(), Default::default());
        let mut located = Vec::with_capacity(ids.len());
        for id_str in ids {
            if !seen.insert(id_str.as_str()) {
                return Err(Error::Other(format!("{id_str} set twice in the same set")));
            }
            located.push((
                id_str.as_str(),
                find::locate_block(self.doc, self.id_list, id_str)?,
            ));
        }

        for (id_str, target) in located {
            let old_type_name = target.node.node_type().name();
            let target_type = match new_type_name {
                Some(name) => {
                    let nt = self
                        .schema
                        .node_type(name)
                        .ok_or_else(|| Error::Other(format!("unknown block type <{name}>")))?;
                    if nt.is_inline() || nt == self.schema.top_node_type() {
                        return Err(Error::Other(format!("<{name}> is not a block type")));
                    }
                    nt
                }
                None => target.node.node_type(),
            };
            let retype = target_type.name() != old_type_name;
            let parsed_attrs = xml_parse::build_attrs_map(
                &target_type.spec().attrs,
                TypeKind::Node,
                target_type.name(),
                entries,
                IdAttr::Forbid,
                Some((target_type.name(), self.parse_ctx.xml_opts)),
                self.parse_ctx.attr_schemas,
            )?;

            let mapped = self.tr.mapping().map(target.pos, 1);
            if retype {
                let mut merged = json::Map::new();
                let old_map = target.node.attrs().to_map();
                for (key, _) in &target_type.spec().attrs {
                    let target_managed =
                        self.parse_ctx.xml_opts.is_managed(target_type.name(), key);
                    let old_managed = self.parse_ctx.xml_opts.is_managed(old_type_name, key);
                    if target_managed && !old_managed {
                        continue;
                    }
                    if let Some(val) = old_map.get(key.as_str()) {
                        merged.insert(key.as_str().into(), val.clone());
                    }
                }
                if let Some(extra) = self.new_attrs.take_for(target_type.name()) {
                    for (key, val) in extra {
                        if merged.get(key.as_str()).is_none_or(Value::is_null) {
                            merged.insert(key, val);
                        }
                    }
                }
                for (key, val) in parsed_attrs {
                    merged.insert(key, val);
                }
                let full_attrs = target_type.compute_attrs(Some(&merged))?;
                if let Some(schemas) = self.parse_ctx.attr_schemas
                    && let Err(reason) =
                        schemas.validate_map(TypeKind::Node, target_type.name(), &full_attrs)
                {
                    return Err(Error::Other(reason.to_string()));
                }
                let resolved = self.tr.doc().resolve(mapped)?;
                let current_node = resolved
                    .node_after()
                    .ok_or_else(|| Error::Other(format!("{id_str} missing during set")))?;
                let idx = resolved.index(resolved.depth());
                if !resolved
                    .parent()
                    .can_replace_with(idx, idx + 1, &target_type, None)?
                {
                    return Err(Error::Other(format!(
                        "{id_str} can't become a <{}> inside a <{}>",
                        target_type.name(),
                        resolved.parent().node_type().name()
                    )));
                }
                if !target_type.valid_content(current_node.content()) {
                    return Err(Error::Other(format!(
                        "{id_str} can't become a <{}>, which can't hold its content",
                        target_type.name()
                    )));
                }
                let prev_len = self.tr.steps().len();
                self.tr
                    .set_node_markup(mapped, Some(&target_type), Some(&full_attrs), None)
                    .map_err(|err| Error::Other(format!("cannot retype block: {err}")))?;
                while self.intents.len() < prev_len {
                    self.intents.push(None);
                }
                if self.tr.steps().len() > prev_len {
                    self.intents.push(Some(StepIntent::Retype));
                }
            } else {
                if let Some(schemas) = self.parse_ctx.attr_schemas {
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
                set_changed_attrs(self.tr, &target.node, target.pos, parsed_attrs)?;
            }
        }
        Ok(())
    }

    pub(super) fn op_insert(
        &mut self,
        at: InsertAt,
        id_str: &str,
        content_xml: &str,
    ) -> Result<()> {
        let blocks =
            xml_parse::parse_block_nodes(self.schema, content_xml, self.new_attrs, self.parse_ctx)?;
        if blocks.is_empty() {
            return Err(Error::Other("insert content is empty".into()));
        }
        let fragment = Fragment::from_array(blocks);
        let target = find::locate_block(self.doc, self.id_list, id_str)?;
        let insert_pos = match at {
            InsertAt::Before => target.pos,
            InsertAt::After => target.pos + target.node.node_size(),
            InsertAt::Start | InsertAt::End => {
                if !is_container(&target.node.node_type()) {
                    return Err(Error::Other(format!(
                        "{id_str} holds no blocks; use before or after"
                    )));
                }
                let inside = self.doc.resolve(target.pos + 1)?;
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
            self.tr,
            Step::Replace {
                from: insert_pos,
                to: insert_pos,
                slice,
                structure: false,
            },
            "insert blocks",
        )?;
        if at == InsertAt::Before {
            self.intents.push(Some(StepIntent::Before));
        }
        Ok(())
    }

    pub(super) fn op_delete(&mut self, ids: &[String]) -> Result<()> {
        let mut seen: FxHashSet<&str> =
            FxHashSet::with_capacity_and_hasher(ids.len(), Default::default());
        let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(ids.len());
        for id_str in ids {
            if !seen.insert(id_str.as_str()) {
                continue;
            }
            let target = find::locate_block(self.doc, self.id_list, id_str)?;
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
                && self
                    .doc
                    .resolve(last.0)?
                    .same_parent(&self.doc.resolve(from)?)
            {
                last.1 = to;
            } else {
                runs.push((from, to));
            }
        }
        for (from, to) in runs.into_iter().rev() {
            apply_checked(
                self.tr,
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

    pub(super) fn op_split(&mut self, before_str: &str, into_xml: &str) -> Result<()> {
        let target = find::locate_block(self.doc, self.id_list, before_str)?;
        let resolved = self.doc.resolve(target.pos)?;
        if resolved.depth() == 0 {
            return Err(Error::Other(format!(
                "{before_str} is at the top of the document, so there is no block around it to split"
            )));
        }
        let parent = resolved.parent();
        let ast = xml_parse::parse_xml_fragment(into_xml)?;
        let elems: Vec<_> = ast
            .into_iter()
            .filter(|node| {
                !matches!(node, XmlNode::Text(text) | XmlNode::EscapedText(text) if text.trim().is_empty())
            })
            .collect();
        let [into_elem] = elems.as_slice() else {
            return Err(Error::Other(
                "split \"into\" must be a single container element".into(),
            ));
        };
        let into_node =
            xml_parse::build_block_shell(self.schema, into_elem, self.new_attrs, self.parse_ctx)?;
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
            self.tr,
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

    pub(super) fn op_join(
        &mut self,
        first_str: &str,
        second_str: &str,
        separator: Option<&str>,
    ) -> Result<()> {
        let first = find::locate_block(self.doc, self.id_list, first_str)?;
        let second = find::locate_block(self.doc, self.id_list, second_str)?;
        if first.pos + first.node.node_size() != second.pos
            || !self
                .doc
                .resolve(first.pos)?
                .same_parent(&self.doc.resolve(second.pos)?)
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
                Fragment::from_node(self.schema.text(sep, &[])?)
            }
            _ => Fragment::empty(),
        };
        apply_checked(
            self.tr,
            Step::Replace {
                from: second.pos - 1,
                to: second.pos + 1,
                slice: Slice::new(between, 0, 0),
                structure: true,
            },
            "join those blocks",
        )
    }
}
