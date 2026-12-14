//! Dynamic value model used by the HCL evaluator.
//!
//! This mirrors the subset of `cty` semantics that matter for evaluating
//! terragrunt configuration: objects iterate in sorted key order, and
//! collections are cheap to clone because they are shared.

use std::collections::BTreeMap;
use std::sync::Arc;

pub type Res<T> = Result<T, String>;

/// Prefix of an error that must stop the whole run. Other errors raised
/// while evaluating one config only cause that config to be skipped.
const FATAL: char = '\u{1}';

pub fn fatal(msg: impl AsRef<str>) -> String {
    format!("{FATAL}{}", msg.as_ref())
}

pub fn is_fatal(err: &str) -> bool {
    err.contains(FATAL)
}

/// The error text without the marker, for printing.
pub fn display_error(err: &str) -> String {
    err.replace(FATAL, "")
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Num(f64),
    Str(Arc<str>),
    List(Arc<Vec<Value>>),
    Map(Arc<BTreeMap<String, Value>>),
}

impl Value {
    pub fn str(s: impl AsRef<str>) -> Value {
        Value::Str(Arc::from(s.as_ref()))
    }

    pub fn list(v: Vec<Value>) -> Value {
        Value::List(Arc::new(v))
    }

    pub fn map(m: BTreeMap<String, Value>) -> Value {
        Value::Map(Arc::new(m))
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "null",
            Value::Bool(_) => "bool",
            Value::Num(_) => "number",
            Value::Str(_) => "string",
            Value::List(_) => "list",
            Value::Map(_) => "object",
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    /// Convert to a string the way HCL does for template interpolation and
    /// for function parameters declared as `string`.
    pub fn to_string_lossy(&self) -> Res<String> {
        match self {
            Value::Str(s) => Ok(s.to_string()),
            Value::Num(n) => Ok(fmt_num(*n)),
            Value::Bool(b) => Ok(b.to_string()),
            Value::Null => Err("null value cannot be converted to string".into()),
            other => Err(format!("cannot convert {} to string", other.type_name())),
        }
    }

    pub fn to_num(&self) -> Res<f64> {
        match self {
            Value::Num(n) => Ok(*n),
            Value::Str(s) => s
                .trim()
                .parse::<f64>()
                .map_err(|_| format!("a number is required, got string {:?}", s)),
            other => Err(format!("a number is required, got {}", other.type_name())),
        }
    }

    pub fn to_bool(&self) -> Res<bool> {
        match self {
            Value::Bool(b) => Ok(*b),
            Value::Str(s) if &**s == "true" => Ok(true),
            Value::Str(s) if &**s == "false" => Ok(false),
            other => Err(format!("a bool is required, got {}", other.type_name())),
        }
    }

    pub fn as_list(&self) -> Res<&[Value]> {
        match self {
            Value::List(l) => Ok(l),
            other => Err(format!("a list is required, got {}", other.type_name())),
        }
    }

    pub fn as_map(&self) -> Res<&BTreeMap<String, Value>> {
        match self {
            Value::Map(m) => Ok(m),
            other => Err(format!("an object is required, got {}", other.type_name())),
        }
    }
}

/// Format a number the way cty renders it in string conversions.
pub fn fmt_num(n: f64) -> String {
    if n.is_finite() && n.fract() == 0.0 && n.abs() < 1e18 {
        format!("{}", n as i64)
    } else {
        format!("{}", n)
    }
}
