//! Pre- and post-replay validation helpers (target runs, managed attributes, unique ObjectIds,
//! and changed-only JSON Schema attribute validation).

use rustc_hash::FxHashSet;
use tarnish::js::stack;
use tarnish::{AttributeDefault, Error, Node, Result, Slice, Value};

use super::parse::TargetRun;
use super::{ApplyOptions, ReplaceKind};
use crate::attr_schema::{AttrSchemas, TypeKind};
use crate::id_list::{Bias, IdList};
use crate::object_id;
use crate::xml::XmlOptions;

/// Lazily initialized set of existing ObjectIds in `before_doc`, avoiding a full-document
/// descendant walk on updates that never insert or retype managed blocks.
pub(crate) struct LazyObjectIds<'a> {
    before_doc: &'a Node<'a>,
    seen: Option<FxHashSet<String>>,
}

impl<'a> LazyObjectIds<'a> {
    pub(crate) fn new(before_doc: &'a Node<'a>) -> Self {
        Self {
            before_doc,
            seen: None,
        }
    }

    fn insert_unique(
        &mut self,
        xml_opts: &XmlOptions,
        id_attr: &str,
        candidate: &str,
    ) -> Result<bool> {
        if self.seen.is_none() {
            self.seen = Some(collect_existing_object_ids(
                self.before_doc,
                xml_opts,
                id_attr,
            )?);
        }
        Ok(self
            .seen
            .as_mut()
            .is_some_and(|set| set.insert(candidate.to_owned())))
    }
}

pub(crate) fn verify_target_runs(
    id_list: &IdList,
    from: isize,
    runs: Option<&[TargetRun]>,
) -> Result<usize> {
    if from < 0 {
        return Err(Error::Other("target no longer exists".into()));
    }
    let Some(runs) = runs else {
        return Err(Error::Other("missing targetIds".into()));
    };
    if runs.is_empty() {
        return Err(Error::Other("empty targetIds".into()));
    }
    let mut pos = from as usize;
    for run in runs {
        let end = pos
            .checked_add(run.count)
            .ok_or_else(|| Error::Other("target range overflow".into()))?;
        if end > id_list.len() {
            return Err(Error::Other("target range out of bounds".into()));
        }
        for off in 0..run.count {
            let (bunch_id, counter) = id_list.at(pos)?;
            if bunch_id != run.bunch_id || counter != run.counter + off as u64 {
                return Err(Error::Other("target ids changed".into()));
            }
            pos += 1;
        }
    }
    Ok(pos)
}

pub(crate) fn assert_declared_attr(node: &Node<'_>, attr: &str) -> Result<()> {
    if !node
        .node_type()
        .spec()
        .attrs
        .iter()
        .any(|(name, _)| name == attr)
    {
        return Err(Error::Other(format!(
            "<{}> has no attribute \"{attr}\"",
            node.node_type().name()
        )));
    }
    Ok(())
}

fn collect_existing_object_ids(
    doc: &Node<'_>,
    xml_opts: &XmlOptions,
    id_attr: &str,
) -> Result<FxHashSet<String>> {
    let mut seen = FxHashSet::default();
    doc.descendants(&mut |node, _, _, _| {
        if xml_opts.is_managed(node.node_type().name(), id_attr)
            && let Some(val) = node.attrs().get(id_attr)
            && let tarnish::chunk::Kind::String(text) = val.kind()
        {
            seen.insert(text.to_owned());
        }
        Ok(true)
    })?;
    Ok(seen)
}

/// Exact port of `articulated-ops/src/managed-attrs.ts`'s `checkManagedAttrs` plus
/// `allowInitialAttribute` for unique ObjectId + schema defaults on new managed nodes.
pub(crate) fn check_managed_attrs(
    doc: &Node<'_>,
    span: std::ops::Range<usize>,
    slice: &Slice<'_>,
    kind: ReplaceKind,
    opts: &ApplyOptions<'_>,
    seen_ids: &mut LazyObjectIds<'_>,
) -> Result<()> {
    let Some(xml_opts) = opts.xml_opts else {
        return Ok(());
    };
    let is_retype = kind == ReplaceKind::Retype;
    let original = if is_retype {
        doc.node_at(span.start)?
    } else {
        None
    };
    if is_retype {
        let valid_retype = original.as_ref().is_some_and(|orig| {
            span.start + orig.node_size() == span.end
                && slice.content().child_count() == 1
                && slice.open_start() == 0
                && slice.open_end() == 0
        });
        if !valid_retype {
            return Err(Error::Other("A retype must replace one block".into()));
        }
    }

    let open_start = slice.open_start();
    slice.content().descendants(&mut |node, pos, _, _| {
        if pos < open_start {
            return Ok(true);
        }
        let node_type = node.node_type();
        let managed = xml_opts.managed_for(node_type.name());
        if managed.is_empty() {
            return Ok(true);
        }
        for name in managed {
            let new_val = node.attrs().get(name).map(|v| v.to_value());
            if pos == 0
                && let Some(ref orig) = original
                && xml_opts.is_managed(orig.node_type().name(), name)
                && let Some(orig_val) = orig.attrs().get(name).map(|v| v.to_value())
            {
                if new_val.as_ref() != Some(&orig_val) {
                    return Err(Error::Other(format!(
                        "Cannot change managed attribute {name}"
                    )));
                }
                continue;
            }
            if opts.unique_object_id_attr == Some(name.as_str()) {
                let Some(Value::String(ref id_str)) = new_val else {
                    return Err(Error::Other(format!(
                        "Invalid initial managed attribute {name}"
                    )));
                };
                if !object_id::is_object_id(id_str.as_str())
                    || !seen_ids.insert_unique(xml_opts, name, id_str.as_str())?
                {
                    return Err(Error::Other(format!(
                        "Invalid initial managed attribute {name}"
                    )));
                }
            } else {
                let default = node_type
                    .spec()
                    .attrs
                    .iter()
                    .find(|(k, _)| k == name)
                    .map(|(_, spec)| &spec.default);
                let matches_default = match (default, new_val.as_ref()) {
                    (Some(AttributeDefault::Value(def)), Some(actual)) => actual == def,
                    (Some(AttributeDefault::Undefined), None) => true,
                    _ => false,
                };
                if !matches_default {
                    return Err(Error::Other(format!(
                        "Invalid initial managed attribute {name}"
                    )));
                }
            }
        }
        Ok(true)
    })
}

/// Exact port of `articulated-ops/src/replay.ts`'s `changedAttrError`: validates only nodes and
/// marks that were created or whose markup/attrs changed relative to `(before_doc, before_ids)`.
fn value_refs_eq(a: tarnish::chunk::ValueRef<'_>, b: tarnish::chunk::ValueRef<'_>) -> bool {
    use tarnish::chunk::Kind;
    match (a.kind(), b.kind()) {
        (Kind::Null, Kind::Null) => true,
        (Kind::Bool(x), Kind::Bool(y)) => x == y,
        (Kind::Number(x), Kind::Number(y)) => x == y,
        (Kind::String(x), Kind::String(y)) => x == y,
        (Kind::Array(n), Kind::Array(m)) => {
            n == m && stack::grow(|| a.items().zip(b.items()).all(|(x, y)| value_refs_eq(x, y)))
        }
        (Kind::Object(n), Kind::Object(m)) => {
            n == m
                && stack::grow(|| {
                    a.entries()
                        .all(|(k, x)| b.get(k).is_some_and(|y| value_refs_eq(x, y)))
                })
        }
        _ => false,
    }
}

fn attrs_eq(a: &tarnish::Attrs<'_>, b: &tarnish::Attrs<'_>) -> bool {
    a.len() == b.len()
        && a.iter()
            .all(|(k, x)| b.get(k).is_some_and(|y| value_refs_eq(x, y)))
}

pub(crate) fn changed_attr_error(
    before_doc: &Node<'_>,
    before_ids: &IdList,
    after_doc: &Node<'_>,
    after_ids: &IdList,
    schemas: &AttrSchemas,
) -> Result<Option<String>> {
    if schemas.is_empty() {
        return Ok(None);
    }
    let root_changed = before_doc.node_type().name() != after_doc.node_type().name()
        || !attrs_eq(&before_doc.attrs(), &after_doc.attrs());
    if root_changed
        && let Err(err) = schemas.validate_attrs(
            TypeKind::Node,
            after_doc.node_type().name(),
            &after_doc.attrs(),
        )
    {
        return Ok(Some(err.to_string()));
    }

    let mut error: Option<String> = None;
    stack::grow(|| {
        after_doc.descendants(&mut |node, pos, _, _| {
            if error.is_some() {
                return Ok(false);
            }
            let (bunch_id, counter) = after_ids.at(pos)?;
            let previous = match before_ids.index_of_parts(bunch_id, counter, Bias::None) {
                Some(old_pos) => before_doc.node_at(old_pos as usize)?,
                None => None,
            };
            if previous.as_ref().is_some_and(|prev| *prev == *node) {
                return Ok(false);
            }

            let markup_changed = match previous.as_ref() {
                None => true,
                Some(prev) => {
                    prev.node_type().name() != node.node_type().name()
                        || !attrs_eq(&prev.attrs(), &node.attrs())
                }
            };
            if markup_changed
                && let Err(reason) =
                    schemas.validate_attrs(TypeKind::Node, node.node_type().name(), &node.attrs())
            {
                error = Some(reason.to_string());
                return Ok(false);
            }

            for mark in node.marks().iter() {
                let Err(failure) =
                    schemas.validate_attrs(TypeKind::Mark, mark.mark_type().name(), &mark.attrs())
                else {
                    continue;
                };
                let end = pos + if node.is_text() { node.node_size() } else { 1 };
                for offset in pos..end {
                    let char_id = after_ids.at_id(offset)?;
                    let old_node = match before_ids.index_of(&char_id, Bias::None) {
                        Some(old_pos) => before_doc.node_at(old_pos as usize)?,
                        None => None,
                    };
                    let had_mark = old_node
                        .as_ref()
                        .is_some_and(|old| old.marks().iter().any(|existing| existing == mark));
                    if !had_mark {
                        error = Some(failure.to_string());
                        return Ok(false);
                    }
                }
            }
            Ok(true)
        })
    })?;
    Ok(error)
}
