//! Runtime-compiled [`DomParser`] and [`DomSerializer`] from declarative JSON specs.
//!
//! Instead of compiling application-specific Rust closures for every ProseMirror schema or
//! Tiptap extension, an application passes its schema, `toDOM` templates, `parseDOM` rules,
//! and optional `htmlOptions` (flat-list joining & trailing breaks) as JSON at boot and gets
//! a compiled, `Send + Sync` [`DynamicHtml`] backed by `tarnish_html::HtmlWriter` and
//! `html5ever`.

mod flat_list;
mod parse_dom;
mod safe_names;
mod to_dom;

use std::collections::HashMap;
use std::fmt;
use std::hash::BuildHasher;

use tarnish::dom::{DomParser, DomSerializer, ParseOptions, Target};
use tarnish::js::stack;
use tarnish::{Error, Fragment, Node, Result, Schema, Value, api};

use crate::{HtmlNode, HtmlWriter, parse_html};
use flat_list::{FlatListJoiner, HtmlOptions, needs_trailing_break};
use parse_dom::compile_parser;
use to_dom::{MarkTemplates, NodeTemplates, compile_serializer};

/// A runtime-compiled HTML parser and DOM-less HTML serializer for a ProseMirror schema.
pub struct DynamicHtml {
    schema: Schema,
    parser: DomParser<HtmlNode>,
    serializer: DomSerializer<HtmlNode>,
    node_templates: NodeTemplates,
    mark_templates: MarkTemplates,
    html_options: HtmlOptions,
}

impl fmt::Debug for DynamicHtml {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DynamicHtml")
            .field("node_count", &self.schema.node_types().len())
            .field("mark_count", &self.schema.mark_types().len())
            .field("html_options", &self.html_options)
            .finish()
    }
}

impl DynamicHtml {
    /// Compile a [`DynamicHtml`] from a declarative JSON specification.
    pub fn from_json(spec: &Value) -> Result<Self> {
        let obj = spec
            .as_object()
            .ok_or_else(|| Error::Type("DynamicHtml spec must be a JSON object".into()))?;

        let schema_val = obj
            .get("schema")
            .ok_or_else(|| Error::Range("DynamicHtml spec requires a \"schema\" field".into()))?;
        let schema = api::schema(schema_val)?;

        let (serializer, node_templates, mark_templates) =
            compile_serializer(&schema, obj.get("toDOM"))?;
        let parser = compile_parser(&schema, obj.get("parseDOM"))?;
        let html_options = HtmlOptions::from_json(obj.get("htmlOptions"))?;

        Ok(Self {
            schema,
            parser,
            serializer,
            node_templates,
            mark_templates,
            html_options,
        })
    }

    #[must_use]
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    #[must_use]
    pub fn parser(&self) -> &DomParser<HtmlNode> {
        &self.parser
    }

    #[must_use]
    pub fn serializer(&self) -> &DomSerializer<HtmlNode> {
        &self.serializer
    }

    /// Parse an HTML fragment string into a ProseMirror document.
    pub fn parse_html(&self, html: &str) -> Result<Node<'static>> {
        parse_html(&self.parser, html, ParseOptions::default())
    }

    /// Serialize a ProseMirror document's content directly to HTML without building a DOM,
    /// applying configured `htmlOptions` (flat-list joining and trailing breaks) when present.
    pub fn to_html(&self, doc: &Node<'static>) -> Result<String> {
        self.to_html_fragment_from(doc.content(), 0)
    }

    /// Serialize a ProseMirror fragment directly to HTML without building a DOM, applying
    /// configured `htmlOptions` when present.
    pub fn to_html_fragment(&self, fragment: &Fragment<'static>) -> Result<String> {
        self.to_html_fragment_from(fragment, 0)
    }

    /// Serialize a ProseMirror fragment starting at child index `skip` without copying a new
    /// fragment, applying configured `htmlOptions` (flat-list joining and trailing breaks) when
    /// present.
    pub fn to_html_fragment_from(
        &self,
        fragment: &Fragment<'static>,
        skip: usize,
    ) -> Result<String> {
        if !self.html_options.is_active() {
            return crate::to_html_from(&self.serializer, fragment, skip);
        }
        let mut writer = HtmlWriter::new();
        self.render_fragment_into(fragment, skip, true, &mut writer)?;
        Ok(writer.finish())
    }

    fn render_fragment_into(
        &self,
        fragment: &Fragment<'static>,
        skip: usize,
        allow_empty_fallback: bool,
        writer: &mut HtmlWriter,
    ) -> Result<()> {
        stack::grow(|| {
            self.render_fragment_into_inner(fragment, skip, allow_empty_fallback, writer)
        })
    }

    fn render_fragment_into_inner(
        &self,
        fragment: &Fragment<'static>,
        skip: usize,
        allow_empty_fallback: bool,
        writer: &mut HtmlWriter,
    ) -> Result<()> {
        let count = fragment.child_count();
        if skip >= count {
            if allow_empty_fallback
                && let Some(tb) = &self.html_options.trailing_break
                && let Some(fallback) = &tb.empty_fallback_html
            {
                writer.write_raw_html(fallback);
            }
            return Ok(());
        }

        let mut joiner = FlatListJoiner::new();
        let mut plain_start: Option<usize> = None;

        for index in skip..count {
            let child = fragment.child(index)?;
            let node_type = child.node_type();
            let name = node_type.name();
            if let Some(list_spec) = self.html_options.flat_lists.get(name) {
                if let Some(start) = plain_start.take() {
                    self.serializer
                        .write_fragment_range(fragment, start, index, writer)?;
                }
                let mut inline_writer = HtmlWriter::new();
                let child_marks: Vec<_> = child.marks().iter().collect();
                if child_marks.is_empty() {
                    self.serializer
                        .write_fragment(child.content(), &mut inline_writer)?;
                } else {
                    self.write_with_marks(&child_marks, &mut inline_writer, |w| {
                        self.serializer.write_fragment(child.content(), w)
                    })?;
                }
                let mut inline_html = inline_writer.finish();
                if let Some(tb) = &self.html_options.trailing_break
                    && needs_trailing_break(&child)?
                {
                    inline_html.push_str(&tb.html);
                }
                joiner.push_item(&child, list_spec, inline_html)?;
                continue;
            }

            if !joiner.is_empty() {
                joiner.flush_into(writer)?;
            }

            let is_special = (!node_type.is_leaf() && !node_type.inline_content())
                || (self.html_options.trailing_break.is_some() && needs_trailing_break(&child)?);

            if !is_special {
                plain_start.get_or_insert(index);
                continue;
            }

            if let Some(start) = plain_start.take() {
                self.serializer
                    .write_fragment_range(fragment, start, index, writer)?;
            }

            if !node_type.is_leaf() && !node_type.inline_content() {
                self.write_container_with_options(&child, writer)?;
            } else if let Some(tb) = &self.html_options.trailing_break {
                self.write_node_with_trailing_break(&child, &tb.html, writer)?;
            }
        }

        if let Some(start) = plain_start.take() {
            self.serializer
                .write_fragment_range(fragment, start, count, writer)?;
        }

        if !joiner.is_empty() {
            joiner.flush_into(writer)?;
        }

        Ok(())
    }

    /// Render each top-level child of `doc` to HTML. Leaf children return `None`; non-leaf
    /// children return `Some(html)` after applying optional per-type leading child skips
    /// (`skip_first`) and wrapper prefix/suffix.
    pub fn to_html_children<S: BuildHasher>(
        &self,
        doc: &Node<'static>,
        skip_first: &HashMap<String, usize, S>,
        wrapper_prefix: &str,
        wrapper_suffix: &str,
    ) -> Result<Vec<Option<String>>> {
        let count = doc.child_count();
        let mut out = Vec::with_capacity(count);
        for index in 0..count {
            let child = doc.child(index)?;
            let node_type = child.node_type();
            if node_type.is_leaf() {
                out.push(None);
                continue;
            }
            let skip = skip_first.get(node_type.name()).copied().unwrap_or(0);
            let mut writer = HtmlWriter::new();
            if !wrapper_prefix.is_empty() {
                writer.write_raw_html(wrapper_prefix);
            }
            if !self.html_options.is_active() {
                self.serializer
                    .write_fragment_from(child.content(), skip, &mut writer)?;
            } else {
                self.render_fragment_into(child.content(), skip, true, &mut writer)?;
            }
            if !wrapper_suffix.is_empty() {
                writer.write_raw_html(wrapper_suffix);
            }
            out.push(Some(writer.finish()));
        }
        Ok(out)
    }

    fn write_with_marks(
        &self,
        marks: &[tarnish::Mark<'static>],
        writer: &mut HtmlWriter,
        inner: impl FnOnce(&mut HtmlWriter) -> Result<()>,
    ) -> Result<()> {
        let Some((first, rest)) = marks.split_first() else {
            return inner(writer);
        };
        let Some(tmpl) = self.mark_templates.get(first.mark_type().name()) else {
            return stack::grow(|| self.write_with_marks(rest, writer, inner));
        };
        let attrs = first.attrs();
        let spec = tmpl.render(&attrs)?;
        let parent = Target::open_mark(writer, spec, first.attrs_view())?;
        stack::grow(|| self.write_with_marks(rest, writer, inner))?;
        Target::close_mark(writer, parent)
    }

    fn write_container_with_options(
        &self,
        node: &Node<'static>,
        writer: &mut HtmlWriter,
    ) -> Result<()> {
        let Some(tmpl) = self.node_templates.get(node.node_type().name()) else {
            return self
                .serializer
                .write_fragment(&Fragment::from_node(node.clone()), writer);
        };
        let marks: Vec<tarnish::Mark<'static>> = node.marks().iter().collect();
        self.write_with_marks(&marks, writer, |writer| {
            let attrs = node.attrs();
            let spec = tmpl.render(&attrs)?;
            Target::node(writer, spec, node.attrs_view(), |writer| {
                self.render_fragment_into(node.content(), 0, false, writer)
            })
        })
    }

    fn write_node_with_trailing_break(
        &self,
        node: &Node<'static>,
        trailing_break_html: &str,
        writer: &mut HtmlWriter,
    ) -> Result<()> {
        let Some(tmpl) = self.node_templates.get(node.node_type().name()) else {
            return self
                .serializer
                .write_fragment(&Fragment::from_node(node.clone()), writer);
        };
        let marks: Vec<tarnish::Mark<'static>> = node.marks().iter().collect();
        self.write_with_marks(&marks, writer, |writer| {
            let attrs = node.attrs();
            let spec = tmpl.render(&attrs)?;
            Target::node(writer, spec, node.attrs_view(), |writer| {
                self.serializer.write_fragment(node.content(), writer)?;
                writer.write_raw_html(trailing_break_html);
                Ok(())
            })
        })
    }
}
