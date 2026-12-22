//! Branded HTML and CSS string newtypes validated once at construction.
//!
//! Internal template renderers and flat-list writers accept these types rather than raw `&str`,
//! so unvalidated HTML tags, attribute names, CSS property names, and CSS style values cannot
//! reach HTML emission.

use tarnish::{Error, Result};

use crate::names::NameKind;

/// A validated HTML element local name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HtmlTagName(Box<str>);

fn is_safe_raw_html_name(raw: &str) -> bool {
    !raw.is_empty()
        && !raw.bytes().any(|b| {
            b.is_ascii_control()
                || b.is_ascii_whitespace()
                || matches!(b, b'<' | b'>' | b'"' | b'\'' | b'=' | b'/')
        })
}

impl HtmlTagName {
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        NameKind::Element.validate(raw)?;
        if !is_safe_raw_html_name(raw) {
            return Err(Error::Range(format!(
                "HTML tag \"{raw}\" contains forbidden HTML syntax characters"
            )));
        }
        Ok(Self(raw.into()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// A validated HTML attribute local name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HtmlAttrName(Box<str>);

impl HtmlAttrName {
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        NameKind::Attribute.validate(raw)?;
        if !is_safe_raw_html_name(raw) {
            return Err(Error::Range(format!(
                "HTML attribute \"{raw}\" contains forbidden HTML syntax characters"
            )));
        }
        Ok(Self(raw.into()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// A validated CSS property identifier (`[a-zA-Z0-9_-]+`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CssPropName(Box<str>);

impl CssPropName {
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        if raw.is_empty()
            || !raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(Error::Range(format!(
                "CSS property \"{raw}\" is not a valid CSS identifier"
            )));
        }
        Ok(Self(raw.into()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// A validated single inline CSS property value (rejects declaration terminators, blocks,
/// escapes, quotes, comments, and `url(` / `expression(` / `@import`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CssValue(Box<str>);

impl CssValue {
    pub(crate) fn try_parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        for ch in trimmed.chars() {
            if ch.is_control() || matches!(ch, ';' | '{' | '}' | '\\' | '"' | '\'' | '<' | '>') {
                return None;
            }
        }
        if trimmed.contains("/*") || trimmed.contains("*/") {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("url(") || lower.contains("expression(") || lower.contains("@import") {
            return None;
        }
        Some(Self(trimmed.into()))
    }

    pub(crate) fn parse(raw: &str) -> Result<Self> {
        Self::try_parse(raw).ok_or_else(|| {
            Error::Range(format!(
                "CSS value \"{raw}\" is not a valid CSS style value"
            ))
        })
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}
