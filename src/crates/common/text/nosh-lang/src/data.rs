//! Typed inputs supplied by an embedding application. A list can describe
//! one sample row so a zero-iteration loop still has a checkable body.
use super::*;
use alloc::{boxed::Box, collections::BTreeMap};

pub type Object = BTreeMap<String, Value>;

pub enum Value {
    String(String),
    Integer(i64),
    Boolean(bool),
    Object(Object),
    List(Collection),
}

#[derive(Default)]
pub struct Collection {
    pub rows: Vec<Value>,
    pub sample: Option<Box<Value>>,
    /// Views of the same source can share a group to prevent reentry.
    pub group: Option<String>,
}

impl Collection {
    pub fn new(rows: Vec<Value>) -> Self {
        Self { rows, ..Self::default() }
    }

    pub(crate) fn row(&self, index: usize) -> Outcome<&Value> {
        if self.rows.is_empty() {
            return self.sample.as_deref().ok_or_else(|| "missing sample for empty collection".into());
        }
        self.rows.get(index).ok_or_else(|| "collection changed during compilation".into())
    }
}

impl Value {
    pub fn object<const N: usize>(fields: [(&str, Value); N]) -> Self {
        Self::Object(fields.into_iter().map(|(key, value)| (String::from(key), value)).collect())
    }

    pub(crate) fn field(&self, field: &str) -> Option<&Self> {
        match self {
            Self::Object(fields) => fields.get(field),
            _ if field.is_empty() => Some(self),
            _ => None,
        }
    }

    pub(crate) fn list(&self) -> Option<&Collection> {
        match self { Self::List(list) => Some(list), _ => None }
    }

    /// The empty field is the optional shorthand for a record. Data
    /// cannot inject whitespace or the interpreter's slot delimiters.
    pub(crate) fn word(&self) -> Outcome<String> {
        match self {
            Self::String(s) if s.len() <= 1023 && !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic()) => Ok(s.clone()),
            Self::Integer(n) => Ok(n.to_string()),
            Self::Boolean(b) => Ok(b.to_string()),
            _ => Err("expected a single printable word".into()),
        }
    }
}
