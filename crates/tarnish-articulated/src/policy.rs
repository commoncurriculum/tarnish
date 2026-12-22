//! Schema-level articulated editing & HTML projection policy compiled once from schema JSON.

use rustc_hash::FxHashMap;
use tarnish::{Error, Result, Value};

use crate::attr_schema::AttrSchemas;
use crate::xml::XmlOptions;

/// Compiled per-schema policy governing managed block attributes, JSON Schema attribute
/// validation, automatic new-block ObjectId generation, unique ObjectId checks, and child HTML
/// projection defaults.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct ArticulatedPolicy {
    xml_opts: XmlOptions,
    attr_schemas: AttrSchemas,
    new_block_id_types: Box<[String]>,
    unique_object_id_attr: Option<Box<str>>,
    children_skip_first: FxHashMap<String, usize>,
    children_wrapper_prefix: Box<str>,
    children_wrapper_suffix: Box<str>,
}

impl ArticulatedPolicy {
    /// Parse and compile an [`ArticulatedPolicy`] from a schema specification JSON object.
    pub fn from_spec(spec: &Value) -> Result<Self> {
        let Some(obj) = spec.as_object() else {
            return Ok(Self::default());
        };
        let xml_opts = XmlOptions::try_from_json(obj.get("managedBlockAttrs"))?;
        let attr_schemas = AttrSchemas::from_json(obj.get("attrSchemas"))?;
        let new_block_id_types = match obj.get("newBlockIdTypes") {
            None => Box::new([]) as Box<[String]>,
            Some(val) => {
                let arr = val.as_array().ok_or_else(|| {
                    Error::Type("newBlockIdTypes must be an array of strings".into())
                })?;
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let name = item.as_str().ok_or_else(|| {
                        Error::Type("newBlockIdTypes entries must be strings".into())
                    })?;
                    out.push(name.to_owned());
                }
                out.into_boxed_slice()
            }
        };
        let unique_object_id_attr = match obj.get("uniqueObjectIdAttr") {
            None | Some(Value::Null) => None,
            Some(val) => Some(
                val.as_str()
                    .ok_or_else(|| Error::Type("uniqueObjectIdAttr must be a string".into()))?
                    .into(),
            ),
        };

        let mut children_skip_first = FxHashMap::default();
        let mut children_wrapper_prefix: Box<str> = "".into();
        let mut children_wrapper_suffix: Box<str> = "".into();

        if let Some(html_opts) = obj.get("htmlOptions") {
            let html_obj = html_opts
                .as_object()
                .ok_or_else(|| Error::Type("htmlOptions must be an object".into()))?;
            if let Some(skip_val) = html_obj.get("childrenSkipFirst") {
                let skip_map = skip_val.as_object().ok_or_else(|| {
                    Error::Type("htmlOptions.childrenSkipFirst must be an object".into())
                })?;
                children_skip_first.reserve(skip_map.len());
                for (name, val) in skip_map {
                    let n = val.as_f64().ok_or_else(|| {
                        Error::Type(
                            "htmlOptions.childrenSkipFirst values must be non-negative integers"
                                .into(),
                        )
                    })?;
                    if !n.is_finite() || n < 0.0 || n.fract() != 0.0 || n >= (usize::MAX as f64) {
                        return Err(Error::Range(format!(
                            "htmlOptions.childrenSkipFirst.{name} must be a non-negative integer"
                        )));
                    }
                    children_skip_first.insert(name.to_string(), n as usize);
                }
            }
            if let Some(wrapper_val) = html_obj.get("childrenWrapper") {
                let wrapper = wrapper_val.as_object().ok_or_else(|| {
                    Error::Type("htmlOptions.childrenWrapper must be an object".into())
                })?;
                if let Some(prefix) = wrapper.get("prefix") {
                    children_wrapper_prefix = prefix
                        .as_str()
                        .ok_or_else(|| {
                            Error::Type(
                                "htmlOptions.childrenWrapper.prefix must be a string".into(),
                            )
                        })?
                        .into();
                }
                if let Some(suffix) = wrapper.get("suffix") {
                    children_wrapper_suffix = suffix
                        .as_str()
                        .ok_or_else(|| {
                            Error::Type(
                                "htmlOptions.childrenWrapper.suffix must be a string".into(),
                            )
                        })?
                        .into();
                }
            }
        }

        Ok(Self {
            xml_opts,
            attr_schemas,
            new_block_id_types,
            unique_object_id_attr,
            children_skip_first,
            children_wrapper_prefix,
            children_wrapper_suffix,
        })
    }

    /// Managed block attributes policy.
    #[must_use]
    pub fn xml_opts(&self) -> &XmlOptions {
        &self.xml_opts
    }

    /// Compiled JSON Schema attribute validators.
    #[must_use]
    pub fn attr_schemas(&self) -> &AttrSchemas {
        &self.attr_schemas
    }

    /// Block node types that receive auto-generated ObjectIds on insert/split/rewrite.
    #[must_use]
    pub fn new_block_id_types(&self) -> &[String] {
        &self.new_block_id_types
    }

    /// Attribute name enforced as a unique lowercase ObjectId on managed blocks, if configured.
    #[must_use]
    pub fn unique_object_id_attr(&self) -> Option<&str> {
        self.unique_object_id_attr.as_deref()
    }

    /// Default per-block-type child skip counts for child HTML projection.
    #[must_use]
    pub fn children_skip_first(&self) -> &FxHashMap<String, usize> {
        &self.children_skip_first
    }

    /// Wrapper HTML prefix for child HTML projection.
    #[must_use]
    pub fn children_wrapper_prefix(&self) -> &str {
        &self.children_wrapper_prefix
    }

    /// Wrapper HTML suffix for child HTML projection.
    #[must_use]
    pub fn children_wrapper_suffix(&self) -> &str {
        &self.children_wrapper_suffix
    }
}
