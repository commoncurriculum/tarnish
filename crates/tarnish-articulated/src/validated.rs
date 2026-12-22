//! Validated ProseMirror document + articulated [`IdList`] pair.
//!
//! Constructing a [`ValidatedDoc`] enforces the $O(1)$ structural invariants at the boundary:
//! 1. The root node's type matches `schema.top_node_type()`.
//! 2. `id_list.len() == doc.content().size()`.
//!
//! Full ProseMirror content/mark validation (`doc.check()`) runs post-apply inside atomic replay,
//! matching ProseMirror JS and `articulated-ops` (which do not run `doc.check()` on reads/edits).

use tarnish::{Error, Node, Result, Schema};

use crate::edit::{EditOp, EditOptions, EditResult, updates_from_edit_op};
use crate::id_list::IdList;
use crate::replay::{
    ApplyOptions, ApplyResult, Update, ValidatedApplyResult, apply_typed_updates_atomic,
    apply_validated_updates,
};
use crate::xml::{self, XmlOptions};

/// A ProseMirror document paired with an [`IdList`] whose invariants have been verified at
/// construction.
#[derive(Clone, Debug)]
pub struct ValidatedDoc<'a> {
    doc: Node<'a>,
    id_list: IdList,
}

impl<'a> ValidatedDoc<'a> {
    /// Validate and bundle `(doc, id_list)` against `schema`.
    pub fn new(schema: &Schema, doc: Node<'a>, id_list: IdList) -> Result<Self> {
        if doc.node_type() != schema.top_node_type() {
            return Err(Error::Range(format!(
                "document root must be <{}>, got <{}>",
                schema.top_node_type().name(),
                doc.node_type().name()
            )));
        }
        if id_list.len() != doc.content().size() {
            return Err(Error::Range(format!(
                "the document has {} character ids for {} positions",
                id_list.len(),
                doc.content().size()
            )));
        }
        Ok(Self { doc, id_list })
    }

    pub(crate) fn from_checked(doc: Node<'a>, id_list: IdList) -> Self {
        Self { doc, id_list }
    }

    #[must_use]
    pub fn doc(&self) -> &Node<'a> {
        &self.doc
    }

    #[must_use]
    pub fn id_list(&self) -> &IdList {
        &self.id_list
    }

    #[must_use]
    pub fn schema(&self) -> &Schema {
        self.doc.schema()
    }

    #[must_use]
    pub fn into_parts(self) -> (Node<'a>, IdList) {
        (self.doc, self.id_list)
    }

    /// Ensure this document belongs to `expected_schema`.
    pub fn verify_schema(&self, expected_schema: &Schema) -> Result<()> {
        if self.doc.schema() != expected_schema {
            return Err(Error::Other(
                "document handle belongs to a different schema".into(),
            ));
        }
        Ok(())
    }

    /// Serialize this validated document to articulated XML.
    pub fn to_xml(&self, opts: &XmlOptions) -> Result<String> {
        xml::to_xml(&self.doc, &self.id_list, opts)
    }

    /// Prepare articulated updates from a parsed [`EditOp`].
    #[must_use]
    pub fn updates_from_edit(
        &self,
        op: &EditOp,
        bunch_prefix: &str,
        opts: &EditOptions<'_>,
    ) -> EditResult {
        updates_from_edit_op(&self.doc, &self.id_list, op, bunch_prefix, opts)
    }

    /// Atomically replay parsed [`Update`]s onto this validated document.
    #[must_use]
    pub fn apply_updates(&self, updates: &[Update], opts: &ApplyOptions<'_>) -> ApplyResult<'a> {
        apply_typed_updates_atomic(updates, &self.doc, &self.id_list, opts)
    }

    /// Atomically replay parsed [`Update`]s onto this validated document, returning the
    /// already-checked [`ValidatedDoc`] directly without repeating `doc.check()`.
    #[must_use]
    pub fn apply_updates_validated(
        &self,
        updates: &[Update],
        opts: &ApplyOptions<'_>,
    ) -> ValidatedApplyResult<'a> {
        apply_validated_updates(updates, self, opts)
    }
}
