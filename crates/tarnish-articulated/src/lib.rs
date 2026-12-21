//! Schema-agnostic articulated `IdList`, XML serialization, edit-to-updates generation,
//! and atomic update replay on `tarnish`.

#![forbid(unsafe_code)]

pub mod edit;
pub mod id_list;
pub mod replay;
pub mod xml;
pub mod xml_parse;

pub use edit::{EditResult, generate_updates, updates_from_edit};
pub use id_list::{Bias, Bind, ElementId, ElementIdGenerator, IdList};
pub use replay::{ApplyResult, apply_updates_atomic};
pub use xml::{XmlOptions, to_xml};
