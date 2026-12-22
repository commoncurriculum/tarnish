//! Schema-agnostic articulated `IdList`, XML serialization, edit-to-updates generation,
//! and atomic update replay on `tarnish`.

#![forbid(unsafe_code)]

pub mod attr_schema;
pub mod edit;
pub mod find;
pub mod generate;
pub mod id_list;
pub mod object_id;
pub mod policy;
pub mod replay;
mod rewrite;
mod word_diff;
pub mod xml;
pub mod xml_parse;

pub use attr_schema::{AttrSchemas, CompiledSchema, TypeKind, ValidationError};
pub use edit::{EditOptions, EditResult, updates_from_edit};
pub use generate::{GeneratedUpdates, generate_updates};
pub use id_list::{Bias, Bind, ElementId, ElementIdGenerator, IdList};
pub use object_id::{generate_object_id, is_object_id};
pub use policy::ArticulatedPolicy;
pub use replay::{AnchorPolicy, ApplyOptions, ApplyResult, TargetsPolicy, apply_updates_atomic};
pub use xml::{XmlOptions, to_xml};
