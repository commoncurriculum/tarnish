//! Schema-agnostic articulated `IdList` and XML serialization on `tarnish`.

#![forbid(unsafe_code)]

pub mod id_list;
pub mod xml;

pub use id_list::IdList;
pub use xml::{XmlOptions, to_xml};
