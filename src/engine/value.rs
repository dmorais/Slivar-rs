//! Runtime values of the expression engine. The model follows JavaScript
//! closely enough to reproduce upstream slivar's results.

use super::ir::FuncDef;
use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;

/// Objects owned by the host (the VCF evaluator). Property reads on these go
/// through the `Host` trait, so only fields an expression touches are decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostObj {
    Sample(u32),
    Info,
    Variant,
    Vcf,
    ImpactOrder,
    /// Placeholder for an empty group column. Unlike the others it is not
    /// strict: unknown attributes read as `undefined`.
    Empty,
    Math,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Native {
    Debug,
    ParseFloat,
    ParseInt,
    IsNaN,
    IsFinite,
    Number,
    String,
    Boolean,
    /// `Error(message)`, also reachable as `new Error(message)`.
    Error,
    /// The `Array` and `Object` globals, for `Array.isArray` and `Object.keys`.
    Array,
    Object,
}

/// A regular expression literal with the one flag that changes method results.
pub struct JsRegex {
    pub re: regex::Regex,
    pub global: bool,
}

pub type ObjectRef = Rc<RefCell<Vec<(Rc<str>, Value)>>>;
pub type ArrayRef = Rc<RefCell<Vec<Value>>>;

pub struct Env {
    pub slots: RefCell<Vec<Value>>,
    pub parent: Option<Rc<Env>>,
}

pub struct Closure {
    pub def: Rc<FuncDef>,
    pub env: Option<Rc<Env>>,
}

#[derive(Clone)]
pub enum Value {
    Undefined,
    Null,
    Bool(bool),
    Num(f64),
    Str(Rc<str>),
    Array(ArrayRef),
    Object(ObjectRef),
    Closure(Rc<Closure>),
    Native(Native),
    Host(HostObj),
    Regex(Rc<JsRegex>),
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_js_string())
    }
}

/// An uncaught JavaScript-level error (a `throw`, a type error, an unknown attribute).
#[derive(Debug, Clone)]
pub struct JsError {
    pub msg: String,
    /// True when the expression used a JavaScript feature this engine lacks.
    /// Such an error must stop the run: counting it as an ordinary
    /// per-variant error would silently report "no match" for every variant.
    pub unsupported: bool,
}

impl JsError {
    pub fn new(msg: impl Into<String>) -> Self {
        JsError { msg: msg.into(), unsupported: false }
    }
}

impl fmt::Display for JsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

pub type JsResult<T> = Result<T, JsError>;

pub fn err<T>(msg: impl Into<String>) -> JsResult<T> {
    Err(JsError::new(msg))
}

pub fn unsupported<T>(what: impl Into<String>) -> JsResult<T> {
    Err(JsError { msg: format!("not supported by slivar-rs: {}", what.into()), unsupported: true })
}

pub fn number_to_string(n: f64) -> String {
    if n.is_nan() {
        "NaN".into()
    } else if n.is_infinite() {
        if n > 0.0 { "Infinity".into() } else { "-Infinity".into() }
    } else if n == 0.0 {
        "0".into()
    } else if n.abs() >= 1e21 || n.abs() < 1e-6 {
        // JavaScript switches to exponent notation here, with an explicit sign.
        let text = format!("{n:e}");
        match text.split_once('e') {
            Some((mantissa, exp)) if !exp.starts_with('-') => format!("{mantissa}e+{exp}"),
            _ => text,
        }
    } else {
        format!("{n}")
    }
}

/// JavaScript `ToNumber` applied to a string.
pub fn string_to_number(s: &str) -> f64 {
    let t = s.trim();
    if t.is_empty() {
        return 0.0;
    }
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return u64::from_str_radix(hex, 16).map(|v| v as f64).unwrap_or(f64::NAN);
    }
    match t {
        "Infinity" | "+Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        // Rust accepts spellings such as "inf" and "nan" that JavaScript rejects.
        _ if t.chars().any(|c| !(c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))) => f64::NAN,
        _ => t.parse::<f64>().unwrap_or(f64::NAN),
    }
}

impl Value {
    pub fn str(s: &str) -> Value {
        Value::Str(Rc::from(s))
    }

    pub fn array(items: Vec<Value>) -> Value {
        Value::Array(Rc::new(RefCell::new(items)))
    }

    pub fn truthy(&self) -> bool {
        match self {
            Value::Undefined | Value::Null => false,
            Value::Bool(b) => *b,
            Value::Num(n) => !(*n == 0.0 || n.is_nan()),
            Value::Str(s) => !s.is_empty(),
            _ => true,
        }
    }

    pub fn is_primitive(&self) -> bool {
        matches!(
            self,
            Value::Undefined | Value::Null | Value::Bool(_) | Value::Num(_) | Value::Str(_)
        )
    }

    pub fn to_number(&self) -> f64 {
        match self {
            Value::Undefined => f64::NAN,
            Value::Null => 0.0,
            Value::Bool(b) => f64::from(u8::from(*b)),
            Value::Num(n) => *n,
            Value::Str(s) => string_to_number(s),
            // Arrays convert through their string form: [] -> 0, [5] -> 5.
            Value::Array(_) => string_to_number(&self.to_js_string()),
            _ => f64::NAN,
        }
    }

    pub fn to_js_string(&self) -> String {
        match self {
            Value::Undefined => "undefined".into(),
            Value::Null => "null".into(),
            Value::Bool(b) => b.to_string(),
            Value::Num(n) => number_to_string(*n),
            Value::Str(s) => s.to_string(),
            Value::Array(a) => a
                .borrow()
                .iter()
                .map(|v| match v {
                    Value::Undefined | Value::Null => String::new(),
                    other => other.to_js_string(),
                })
                .collect::<Vec<_>>()
                .join(","),
            Value::Object(_) | Value::Host(_) => "[object Object]".into(),
            Value::Closure(_) | Value::Native(_) => "function".into(),
            Value::Regex(r) => format!("/{}/", r.re.as_str()),
        }
    }

    pub fn type_of(&self) -> &'static str {
        match self {
            Value::Undefined => "undefined",
            Value::Null | Value::Array(_) | Value::Object(_) | Value::Host(_) | Value::Regex(_) => "object",
            Value::Bool(_) => "boolean",
            Value::Num(_) => "number",
            Value::Str(_) => "string",
            Value::Closure(_) | Value::Native(_) => "function",
        }
    }

    pub fn strict_equals(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::Undefined, Value::Undefined) | (Value::Null, Value::Null) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Num(a), Value::Num(b)) => a == b,
            (Value::Str(a), Value::Str(b)) => a == b,
            (Value::Array(a), Value::Array(b)) => Rc::ptr_eq(a, b),
            (Value::Object(a), Value::Object(b)) => Rc::ptr_eq(a, b),
            (Value::Closure(a), Value::Closure(b)) => Rc::ptr_eq(a, b),
            (Value::Native(a), Value::Native(b)) => a == b,
            (Value::Host(a), Value::Host(b)) => a == b,
            (Value::Regex(a), Value::Regex(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }

    /// JavaScript `==` (abstract equality).
    pub fn loose_equals(&self, other: &Value) -> bool {
        use Value::*;
        match (self, other) {
            (Undefined | Null, Undefined | Null) => true,
            (Undefined | Null, _) | (_, Undefined | Null) => false,
            (Num(_), Num(_)) | (Str(_), Str(_)) | (Bool(_), Bool(_)) => self.strict_equals(other),
            (Bool(_), _) => Num(self.to_number()).loose_equals(other),
            (_, Bool(_)) => self.loose_equals(&Num(other.to_number())),
            (Num(a), Str(_)) => *a == other.to_number(),
            (Str(_), Num(b)) => self.to_number() == *b,
            (a, b) if a.is_primitive() && !b.is_primitive() => {
                if matches!(b, Array(_)) { a.loose_equals(&Value::str(&b.to_js_string())) } else { false }
            }
            (a, b) if !a.is_primitive() && b.is_primitive() => b.loose_equals(a),
            _ => self.strict_equals(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truthiness_follows_javascript() {
        assert!(!Value::Undefined.truthy());
        assert!(!Value::Num(f64::NAN).truthy());
        assert!(!Value::str("").truthy());
        assert!(Value::str("0").truthy());
        assert!(Value::array(vec![]).truthy());
    }

    #[test]
    fn loose_equality_coerces_like_javascript() {
        assert!(Value::Bool(true).loose_equals(&Value::Num(1.0)));
        assert!(Value::str("2").loose_equals(&Value::Num(2.0)));
        assert!(Value::Null.loose_equals(&Value::Undefined));
        assert!(!Value::Null.loose_equals(&Value::Num(0.0)));
        assert!(!Value::Num(f64::NAN).loose_equals(&Value::Num(f64::NAN)));
        assert!(!Value::Bool(true).loose_equals(&Value::Bool(false)));
    }

    #[test]
    fn numbers_convert_to_strings_like_javascript() {
        assert_eq!(number_to_string(3.0), "3");
        assert_eq!(number_to_string(0.25), "0.25");
        assert_eq!(number_to_string(-0.0), "0");
        assert_eq!(number_to_string(1e21), "1e+21");
        assert_eq!(number_to_string(1e-7), "1e-7");
        assert_eq!(number_to_string(123456789.0), "123456789");
        assert_eq!(string_to_number(" 12.5 "), 12.5);
        assert_eq!(string_to_number(""), 0.0);
        assert!(string_to_number("abc").is_nan());
        assert!(string_to_number("nan").is_nan());
    }
}
