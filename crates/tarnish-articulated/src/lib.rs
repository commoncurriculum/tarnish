//! Schema-agnostic articulated `IdList`, XML serialization, edit-to-updates generation,
//! and atomic update replay on `tarnish`.

#![forbid(unsafe_code)]

pub mod edit;
pub mod find;
pub mod generate;
pub mod id_list;
pub mod replay;
pub mod rewrite;
pub mod word_diff;
pub mod xml;
pub mod xml_parse;

pub use edit::{EditResult, updates_from_edit};
pub use generate::generate_updates;
pub use id_list::{Bias, Bind, ElementId, ElementIdGenerator, IdList};
pub use replay::{ApplyResult, apply_updates_atomic};
pub use xml::{XmlOptions, to_xml};
