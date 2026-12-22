//! Typed XML edit AST parsed once at the JSON boundary.

use tarnish::{Error, Result, Value, json};

use crate::id_list;

/// Text needle target inside a block (`find` with optional 1-based `nth` occurrence).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct FindTarget {
    pub find: String,
    pub nth: Option<usize>,
}

/// Mark edit action: `Add` carries optional XML attributes; `Remove` carries none.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MarkAction {
    Add { attrs: Vec<(String, String)> },
    Remove,
}

/// Insertion position relative to the target block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum InsertAt {
    Before,
    After,
    Start,
    End,
}

/// Closed typed representation of a structured articulated XML edit.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EditOp {
    Replace {
        in_block: String,
        content: String,
        target: Option<FindTarget>,
    },
    Mark {
        in_block: String,
        target: FindTarget,
        mark: String,
        action: MarkAction,
    },
    Set {
        ids: Vec<String>,
        node_type: Option<String>,
        attrs: Vec<(String, String)>,
    },
    Insert {
        at: InsertAt,
        id: String,
        content: String,
    },
    Delete {
        ids: Vec<String>,
    },
    Split {
        before: String,
        into: String,
    },
    Join {
        first: String,
        second: String,
        separator: Option<String>,
    },
    Rewrite {
        content: String,
    },
}

impl EditOp {
    /// Parse an untrusted edit JSON object into a typed [`EditOp`], rejecting unknown keys and
    /// invalid field combinations at the boundary.
    pub fn from_json(edit: &Value) -> Result<Self> {
        let obj = edit
            .as_object()
            .ok_or_else(|| Error::Type("edit must be an object".into()))?;
        let op = obj
            .get("op")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Type("edit missing op".into()))?;

        match op {
            "replace" => {
                check_allowed_keys(obj, op, &["op", "in", "content", "find", "nth"])?;
                let in_block = require_str(obj, "in", "replace")?.to_owned();
                let content = require_str(obj, "content", "replace")?.to_owned();
                let find = optional_str(obj, "find")?;
                let nth = parse_optional_nth(obj.get("nth"))?;
                let target = match (find, nth) {
                    (Some(needle), nth) => Some(FindTarget {
                        find: needle.to_owned(),
                        nth,
                    }),
                    (None, Some(_)) => {
                        return Err(Error::Other(
                            "replace edit \"nth\" requires \"find\"".into(),
                        ));
                    }
                    (None, None) => None,
                };
                Ok(Self::Replace {
                    in_block,
                    content,
                    target,
                })
            }
            "mark" => {
                check_allowed_keys(
                    obj,
                    op,
                    &["op", "in", "find", "nth", "action", "mark", "attrs"],
                )?;
                let in_block = require_str(obj, "in", "mark")?.to_owned();
                let find = require_str(obj, "find", "mark")?.to_owned();
                let nth = parse_optional_nth(obj.get("nth"))?;
                let mark = require_str(obj, "mark", "mark")?.to_owned();
                let action_str = require_str(obj, "action", "mark")?;
                let action = match action_str {
                    "add" => MarkAction::Add {
                        attrs: parse_attr_entries(obj.get("attrs"))?,
                    },
                    "remove" => {
                        if obj.get("attrs").is_some_and(|v| !v.is_null()) {
                            return Err(Error::Other("mark remove does not take \"attrs\"".into()));
                        }
                        MarkAction::Remove
                    }
                    other => return Err(Error::Other(format!("invalid mark action \"{other}\""))),
                };
                Ok(Self::Mark {
                    in_block,
                    target: FindTarget { find, nth },
                    mark,
                    action,
                })
            }
            "set" => {
                check_allowed_keys(obj, op, &["op", "ids", "type", "attrs"])?;
                let ids = parse_string_list(obj.get("ids"), "set")?;
                if ids.is_empty() {
                    return Err(Error::Other("set names no blocks".into()));
                }
                let node_type = optional_str(obj, "type")?.map(str::to_owned);
                let attrs = parse_attr_entries(obj.get("attrs"))?;
                if node_type.is_none() && attrs.is_empty() {
                    return Err(Error::Other("set takes a type, attributes, or both".into()));
                }
                Ok(Self::Set {
                    ids,
                    node_type,
                    attrs,
                })
            }
            "insert" => {
                check_allowed_keys(obj, op, &["op", "at", "id", "content"])?;
                let at = match require_str(obj, "at", "insert")? {
                    "before" => InsertAt::Before,
                    "after" => InsertAt::After,
                    "start" => InsertAt::Start,
                    "end" => InsertAt::End,
                    other => return Err(Error::Other(format!("invalid insert at \"{other}\""))),
                };
                let id = require_str(obj, "id", "insert")?.to_owned();
                let content = require_str(obj, "content", "insert")?.to_owned();
                Ok(Self::Insert { at, id, content })
            }
            "delete" => {
                check_allowed_keys(obj, op, &["op", "ids"])?;
                let ids = parse_string_list(obj.get("ids"), "delete")?;
                if ids.is_empty() {
                    return Err(Error::Other("delete names no blocks".into()));
                }
                Ok(Self::Delete { ids })
            }
            "split" => {
                check_allowed_keys(obj, op, &["op", "before", "into"])?;
                let before = require_str(obj, "before", "split")?.to_owned();
                let into = require_str(obj, "into", "split")?.to_owned();
                Ok(Self::Split { before, into })
            }
            "join" => {
                check_allowed_keys(obj, op, &["op", "first", "second", "separator"])?;
                let first = require_str(obj, "first", "join")?.to_owned();
                let second = require_str(obj, "second", "join")?.to_owned();
                let separator = optional_str(obj, "separator")?.map(str::to_owned);
                Ok(Self::Join {
                    first,
                    second,
                    separator,
                })
            }
            "rewrite" => {
                check_allowed_keys(obj, op, &["op", "content"])?;
                let content = require_str(obj, "content", "rewrite")?.to_owned();
                Ok(Self::Rewrite { content })
            }
            other => Err(Error::Other(format!("unsupported edit op: {other}"))),
        }
    }

    /// Approximate number of target block operations and content bytes for scheduler budgeting.
    #[must_use]
    pub fn target_count_and_bytes(&self) -> (usize, usize) {
        match self {
            Self::Replace { content, .. } => (1, content.len()),
            Self::Mark { .. } | Self::Join { .. } => (1, 0),
            Self::Set { ids, attrs, .. } => (ids.len(), ids.len().saturating_mul(attrs.len() + 1)),
            Self::Insert { content, .. } => (1, content.len()),
            Self::Delete { ids } => (ids.len(), 0),
            Self::Split { into, .. } => (1, into.len()),
            Self::Rewrite { content } => {
                // Rewrites can emit many steps and inspect every kept/replaced block.
                let approx_tags = content.as_bytes().iter().filter(|&&b| b == b'<').count();
                (approx_tags.max(4), content.len().saturating_mul(4))
            }
        }
    }
}

fn require_str<'a>(obj: &'a json::Map, field: &str, op: &str) -> Result<&'a str> {
    obj.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Type(format!("{op} edit missing \"{field}\"")))
}

fn optional_str<'a>(obj: &'a json::Map, field: &str) -> Result<Option<&'a str>> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(Some)
            .ok_or_else(|| Error::Type(format!("edit \"{field}\" must be a string"))),
    }
}

fn parse_string_list(val: Option<&Value>, op: &str) -> Result<Vec<String>> {
    let arr = val
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Type(format!("{op} edit missing ids")))?;
    let mut ids = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| Error::Type(format!("{op} id must be a string")))?;
        ids.push(s.to_owned());
    }
    Ok(ids)
}

fn check_allowed_keys(obj: &json::Map, op: &str, allowed: &[&str]) -> Result<()> {
    for (key, _) in obj {
        if !allowed.contains(&key.as_str()) {
            return Err(Error::Other(format!(
                "unknown field \"{key}\" on {op} edit"
            )));
        }
    }
    Ok(())
}

fn parse_attr_entries(val: Option<&Value>) -> Result<Vec<(String, String)>> {
    let Some(val) = val else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let arr = val
        .as_array()
        .ok_or_else(|| Error::Type("attrs must be an array".into()))?;
    let mut entries = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| Error::Type("attr entry must be an object".into()))?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Type("attr entry missing name".into()))?;
        let value = obj
            .get("value")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Type("attr entry missing value".into()))?;
        entries.push((name.to_owned(), value.to_owned()));
    }
    Ok(entries)
}

fn parse_optional_nth(val: Option<&Value>) -> Result<Option<usize>> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(v) => Ok(Some(id_list::value_to_usize(v, "nth")?)),
    }
}
