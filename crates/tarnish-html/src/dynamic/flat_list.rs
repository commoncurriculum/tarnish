//! Schema-driven flat-list joining and trailing-break AST HTML rendering.
//!
//! Replicates `tiptap-extension-flat-list`'s `JoinListDOMSerializer(..., "getHTML")` and
//! `tiptap-extension-trailing-break`'s `addTrailingBreaks` directly from the ProseMirror AST
//! without intermediate DOM trees or regex post-processing. All HTML elements are emitted through
//! [`HtmlWriter`] using validated [`HtmlTagName`] and [`CssValue`] types.

use rustc_hash::FxHashMap;
use tarnish::chunk::Kind;
use tarnish::js::stack;
use tarnish::{Error, Node, Result, Value, Whitespace};

use crate::HtmlWriter;

use super::safe_names::{CssValue, HtmlTagName};

/// Configuration for a single flat-list item node type.
#[derive(Clone, Debug)]
pub(crate) struct FlatListSpec {
    pub tag: HtmlTagName,
    pub list_style_type: CssValue,
    pub is_task: bool,
}

/// Optional trailing-break injection settings matching `tiptap-extension-trailing-break`.
#[derive(Clone, Debug)]
pub(crate) struct TrailingBreakConfig {
    pub html: Box<str>,
    pub empty_fallback_html: Option<Box<str>>,
}

/// Optional AST-level HTML serialization options parsed from the `"htmlOptions"` section of a
/// [`crate::DynamicHtml`] JSON specification.
#[derive(Clone, Debug, Default)]
pub(crate) struct HtmlOptions {
    pub flat_lists: FxHashMap<String, FlatListSpec>,
    pub trailing_break: Option<TrailingBreakConfig>,
}

impl HtmlOptions {
    pub(crate) fn from_json(val: Option<&Value>) -> Result<Self> {
        let Some(obj) = val.and_then(Value::as_object) else {
            return Ok(Self::default());
        };

        let mut flat_lists = FxHashMap::default();
        if let Some(map) = obj.get("flatLists").and_then(Value::as_object) {
            for (node_name, entry) in map {
                let entry_obj = entry
                    .as_object()
                    .ok_or_else(|| Error::Type("flatLists entry must be an object".into()))?;
                let tag_raw = entry_obj
                    .get("tag")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Error::Type("flatLists entry missing \"tag\"".into()))?;
                let tag = HtmlTagName::parse(tag_raw)?;
                let lower = tag.as_str().to_ascii_lowercase();
                if crate::serialize::is_void(&lower) || crate::serialize::is_raw_text(&lower) {
                    return Err(Error::Type(format!(
                        "flatLists tag {:?} cannot be a void or raw-text HTML element",
                        tag.as_str()
                    )));
                }
                let style_raw = entry_obj
                    .get("listStyleType")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        Error::Type("flatLists entry missing \"listStyleType\"".into())
                    })?;
                let list_style_type = CssValue::parse(style_raw)?;
                let is_task = entry_obj
                    .get("task")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                flat_lists.insert(
                    node_name.to_string(),
                    FlatListSpec {
                        tag,
                        list_style_type,
                        is_task,
                    },
                );
            }
        }

        let trailing_break = if let Some(tb) = obj.get("trailingBreak").and_then(Value::as_object) {
            let html = tb
                .get("html")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::Type("trailingBreak missing \"html\"".into()))?;
            let empty_fallback_html = tb
                .get("emptyFallbackHtml")
                .and_then(Value::as_str)
                .map(Into::into);
            Some(TrailingBreakConfig {
                html: html.into(),
                empty_fallback_html,
            })
        } else {
            None
        };

        Ok(Self {
            flat_lists,
            trailing_break,
        })
    }

    pub(crate) fn is_active(&self) -> bool {
        !self.flat_lists.is_empty() || self.trailing_break.is_some()
    }
}

/// Whether `node` (a textblock) needs an external trailing break, matching
/// `tiptap-extension-trailing-break`'s `addTrailingBreaksNode`.
pub(crate) fn needs_trailing_break(node: &Node<'_>) -> Result<bool> {
    let node_type = node.node_type();
    if !node_type.inline_content() || node_type.whitespace() == Whitespace::Pre {
        return Ok(false);
    }
    let count = node.child_count();
    if count == 0 {
        return Ok(true);
    }
    let last = node.child(count - 1)?;
    if !last.is_text() {
        return Ok(true);
    }
    Ok(last
        .text()
        .is_some_and(|text| text.to_string_lossy().ends_with('\n')))
}

struct ListBlock {
    node_name: String,
    tag: HtmlTagName,
    list_style_type: CssValue,
    is_task: bool,
    items: Vec<ListItem>,
}

struct ListItem {
    checked: bool,
    aria_label: String,
    inline_html: String,
    nested: Vec<usize>,
}

/// Arena of joined/nested flat-list trees matching `JoinListDOMSerializer`'s exact `lastLists`
/// algorithm (including non-contiguous indent jumps such as `0 -> 2 -> 0`), stored as a sparse
/// strictly-ascending `(indent, block_id)` stack so arbitrarily large `indent` values use `O(items)`
/// memory and trimming deeper levels is `O(removed)` (amortized `O(1)`).
pub(crate) struct FlatListJoiner {
    blocks: Vec<ListBlock>,
    roots: Vec<usize>,
    last_lists: Vec<(usize, usize)>,
}

impl FlatListJoiner {
    pub(crate) fn new() -> Self {
        Self {
            blocks: Vec::new(),
            roots: Vec::new(),
            last_lists: Vec::new(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    fn get_list(&self, indent: usize) -> Option<usize> {
        self.last_lists
            .binary_search_by_key(&indent, |&(level, _)| level)
            .ok()
            .map(|idx| self.last_lists[idx].1)
    }

    fn trim_above(&mut self, max_level: usize) {
        while self
            .last_lists
            .last()
            .is_some_and(|&(level, _)| level > max_level)
        {
            self.last_lists.pop();
        }
    }

    pub(crate) fn push_item(
        &mut self,
        node: &Node<'_>,
        spec: &FlatListSpec,
        inline_html: String,
    ) -> Result<()> {
        let indent = read_indent(node);
        let checked = node
            .attrs()
            .get("checked")
            .is_some_and(|val| matches!(val.kind(), Kind::Bool(true)));
        let aria_label = if spec.is_task {
            let text = node_plain_text(node)?;
            if text.is_empty() {
                "Task item checkbox for empty task item".to_owned()
            } else {
                format!("Task item checkbox for {text}")
            }
        } else {
            String::new()
        };

        let item = ListItem {
            checked,
            aria_label,
            inline_html,
            nested: Vec::new(),
        };

        let node_name = node.node_type().name();
        let existing_same = self
            .get_list(indent)
            .filter(|&id| self.blocks[id].node_name == node_name);

        if let Some(list_id) = existing_same {
            self.blocks[list_id].items.push(item);
            self.trim_above(indent);
            return Ok(());
        }

        let new_list_id = self.blocks.len();
        self.blocks.push(ListBlock {
            node_name: node_name.to_owned(),
            tag: spec.tag.clone(),
            list_style_type: spec.list_style_type.clone(),
            is_task: spec.is_task,
            items: vec![item],
        });

        if indent > 0
            && let Some(parent_list_id) = self.get_list(indent - 1)
            && let Some(parent_item) = self.blocks[parent_list_id].items.last_mut()
        {
            parent_item.nested.push(new_list_id);
        } else {
            self.roots.push(new_list_id);
        }

        while self
            .last_lists
            .last()
            .is_some_and(|&(level, _)| level >= indent)
        {
            self.last_lists.pop();
        }
        self.last_lists.push((indent, new_list_id));
        Ok(())
    }

    pub(crate) fn flush_into(&mut self, writer: &mut HtmlWriter) -> Result<()> {
        for &root_id in &self.roots {
            self.write_block(root_id, writer)?;
        }
        self.blocks.clear();
        self.roots.clear();
        self.last_lists.clear();
        Ok(())
    }

    fn write_block(&self, block_id: usize, writer: &mut HtmlWriter) -> Result<()> {
        stack::grow(|| {
            let block = &self.blocks[block_id];
            let style = format!(
                "margin-bottom: 0; list-style-type: {};",
                block.list_style_type.as_str()
            );
            let mut list_attrs: Vec<(&str, &str)> = Vec::with_capacity(2);
            if block.is_task {
                list_attrs.push(("data-task-list", ""));
            }
            list_attrs.push(("style", &style));

            writer.write_element(block.tag.as_str(), &list_attrs, |writer| {
                for item in &block.items {
                    if block.is_task {
                        let mut li_attrs: Vec<(&str, &str)> = Vec::with_capacity(2);
                        if item.checked {
                            li_attrs.push(("data-checked", ""));
                        }
                        li_attrs.push(("style", "position: relative;"));
                        writer.write_element("li", &li_attrs, |writer| {
                            writer.write_element(
                                "label",
                                &[(
                                    "style",
                                    "position: absolute; left: -20px; top: 0; user-select: none;",
                                )],
                                |writer| {
                                    let mut input_attrs: Vec<(&str, &str)> = Vec::with_capacity(4);
                                    input_attrs.push(("type", "checkbox"));
                                    input_attrs.push(("disabled", ""));
                                    if item.checked {
                                        input_attrs.push(("checked", ""));
                                    }
                                    input_attrs.push(("aria-label", &item.aria_label));
                                    writer.write_void_element("input", &input_attrs);
                                    writer.write_element("span", &[], |_| Ok(()))
                                },
                            )?;
                            writer.write_element("div", &[], |writer| {
                                writer.write_raw_html(&item.inline_html);
                                for &nested_id in &item.nested {
                                    self.write_block(nested_id, writer)?;
                                }
                                Ok(())
                            })
                        })?;
                    } else {
                        writer.write_element("li", &[], |writer| {
                            writer.write_raw_html(&item.inline_html);
                            for &nested_id in &item.nested {
                                self.write_block(nested_id, writer)?;
                            }
                            Ok(())
                        })?;
                    }
                }
                Ok(())
            })
        })
    }
}

fn read_indent(node: &Node<'_>) -> usize {
    match node.attrs().get("indent").map(|val| val.kind()) {
        Some(Kind::Number(num)) => {
            let f = num.as_f64();
            if f.is_finite() && f >= 0.0 && f < (usize::MAX as f64) {
                f as usize
            } else {
                0
            }
        }
        _ => 0,
    }
}

/// ProseMirror `node.textContent` for an inline-content block (concatenates text nodes only,
/// skipping atom inline nodes such as `linkInline`).
fn node_plain_text(node: &Node<'_>) -> Result<String> {
    let mut out = String::new();
    for index in 0..node.child_count() {
        let child = node.child(index)?;
        if child.is_text()
            && let Some(text) = child.text()
        {
            out.push_str(&text.to_string_lossy());
        }
    }
    Ok(out)
}
