//! Python semantics for the shared engine: the operations the Python front
//! end lowers to. Values are the engine's own (numbers are 64-bit floats,
//! tuples are lists, dictionaries have string keys); everything else follows
//! CPython, including the errors it raises.

use super::interp::{Engine, Host};
use super::ir::{PyBuiltin, PyMath, PyOp};
use super::value::*;
use std::cmp::Ordering;
use std::rc::Rc;

/// Lists longer than this are refused (`range(10**9)` would exhaust memory).
const MAX_LIST: f64 = 10_000_000.0;
/// Strings longer than this many bytes are refused.
const MAX_STR: f64 = 100_000_000.0;
/// Nesting beyond this in a comparison or a printout is an error (a list
/// that contains itself, or data nested absurdly deep). CPython's own limit
/// is of the same order.
const MAX_NESTING: usize = 50_000;
/// Dictionaries are association lists; this keeps their cost bounded.
const MAX_DICT: usize = 50_000;

fn memory_error<T>(what: &str) -> JsResult<T> {
    err(format!("MemoryError: {what} too large"))
}

/// Whitespace as `str.split()` and `str.strip()` see it.
fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Undefined | Value::Null => false,
        Value::Bool(b) => *b,
        // Unlike JavaScript, NaN is true.
        Value::Num(n) => *n != 0.0,
        Value::Str(s) => !s.is_empty(),
        Value::Array(a) => !a.borrow().is_empty(),
        Value::Object(o) => !o.borrow().is_empty(),
        _ => true,
    }
}

pub fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Undefined | Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Num(n) if n.fract() == 0.0 && n.is_finite() => "int",
        Value::Num(_) => "float",
        Value::Str(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
        Value::Closure(_) | Value::Native(_) => "function",
        Value::Host(_) => "object",
        Value::Regex(_) => "regex",
    }
}

fn type_error<T>(msg: String) -> JsResult<T> {
    err(format!("TypeError: {msg}"))
}

/// A number, with booleans counting as 0 and 1.
fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Num(n) => Some(*n),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    }
}

fn is_none(v: &Value) -> bool {
    matches!(v, Value::Undefined | Value::Null)
}

/// Equality; an error when the values nest too deep to compare.
fn eq_checked(a: &Value, b: &Value) -> JsResult<bool> {
    eq_at(a, b, 0)
}

fn too_deep<T>() -> JsResult<T> {
    err("RecursionError: maximum recursion depth exceeded in comparison")
}

fn eq_at(a: &Value, b: &Value, depth: usize) -> JsResult<bool> {
    if let (Some(x), Some(y)) = (num(a), num(b)) {
        return Ok(x == y);
    }
    Ok(match (a, b) {
        (a, b) if is_none(a) || is_none(b) => is_none(a) && is_none(b),
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            if Rc::ptr_eq(x, y) {
                return Ok(true);
            }
            if depth > MAX_NESTING {
                return too_deep();
            }
            let (x, y) = (x.borrow(), y.borrow());
            if x.len() != y.len() {
                return Ok(false);
            }
            for (p, q) in x.iter().zip(y.iter()) {
                if !eq_at(p, q, depth + 1)? {
                    return Ok(false);
                }
            }
            true
        }
        (Value::Object(x), Value::Object(y)) => {
            if Rc::ptr_eq(x, y) {
                return Ok(true);
            }
            if depth > MAX_NESTING {
                return too_deep();
            }
            let (x, y) = (x.borrow(), y.borrow());
            if x.len() != y.len() {
                return Ok(false);
            }
            for (k, v) in x.iter() {
                match y.iter().find(|(k2, _)| k == k2) {
                    Some((_, v2)) if eq_at(v, v2, depth + 1)? => {}
                    _ => return Ok(false),
                }
            }
            true
        }
        _ => a.strict_equals(b),
    })
}

/// Ordering for `<`, `sorted`, `min` and `max`. `None` for an unordered pair
/// (a NaN); an error for types Python does not compare.
fn py_cmp(a: &Value, b: &Value, op: &str) -> JsResult<Option<Ordering>> {
    cmp_at(a, b, op, 0)
}

fn cmp_at(a: &Value, b: &Value, op: &str, depth: usize) -> JsResult<Option<Ordering>> {
    if let (Some(x), Some(y)) = (num(a), num(b)) {
        return Ok(x.partial_cmp(&y));
    }
    match (a, b) {
        (Value::Str(x), Value::Str(y)) => Ok(Some(x.chars().cmp(y.chars()))),
        (Value::Array(x), Value::Array(y)) => {
            if depth > MAX_NESTING {
                return too_deep();
            }
            let (x, y) = (x.borrow(), y.borrow());
            for (p, q) in x.iter().zip(y.iter()) {
                if !eq_at(p, q, depth + 1)? {
                    return cmp_at(p, q, op, depth + 1);
                }
            }
            Ok(Some(x.len().cmp(&y.len())))
        }
        _ => type_error(format!("'{op}' not supported between instances of '{}' and '{}'", type_name(a), type_name(b))),
    }
}

/// The shortest digits that read back as `n`, and its decimal exponent.
/// Where two shortest candidates are equally near, the even one is taken, as
/// CPython does (Rust's own formatting takes the upper one).
fn shortest_digits(n: f64) -> (String, i32) {
    let sci = format!("{:e}", n.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let mut digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let k = digits.len();
    // A tie shows as an exact expansion that continues with 5 and then zeros.
    let exact = format!("{:.*e}", k + 25, n.abs());
    let exact_digits: String = exact.split('e').next().unwrap_or("").chars().filter(char::is_ascii_digit).collect();
    if exact_digits.as_bytes().get(k) == Some(&b'5') && exact_digits[k + 1..].bytes().all(|b| b == b'0') {
        let full = format!("{:.800e}", n.abs());
        let full_digits: String = full.split('e').next().unwrap_or("").chars().filter(char::is_ascii_digit).collect();
        if full_digits[k + 1..].bytes().all(|b| b == b'0') {
            let truncated = &full_digits[..k];
            let last = truncated.as_bytes()[k - 1] - b'0';
            // The lower candidate is only valid if it reads back as `n`
            // (at a power of two the interval below is half as wide).
            let reads_back = format!("{}e{}", truncated, exp - (k as i32 - 1)).parse::<f64>().is_ok_and(|v| v == n.abs());
            if last.is_multiple_of(2) && reads_back {
                digits = truncated.to_string();
            }
        }
    }
    (digits, exp)
}

fn fmt_float(n: f64) -> String {
    if n.is_nan() {
        return "nan".into();
    }
    if n.is_infinite() {
        return if n > 0.0 { "inf".into() } else { "-inf".into() };
    }
    let (digits, exp) = shortest_digits(n);
    let sign = if n.is_sign_negative() { "-" } else { "" };
    if (-4..16).contains(&exp) {
        let body = if exp < 0 {
            format!("0.{}{digits}", "0".repeat((-exp - 1) as usize))
        } else {
            let point = exp as usize + 1;
            if digits.len() <= point {
                format!("{digits}{}.0", "0".repeat(point - digits.len()))
            } else {
                format!("{}.{}", &digits[..point], &digits[point..])
            }
        };
        format!("{sign}{body}")
    } else {
        let mantissa = if digits.len() > 1 { format!("{}.{}", &digits[..1], &digits[1..]) } else { digits };
        format!("{sign}{mantissa}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
    }
}

/// Numbers have one type here, so a whole number prints as an integer
/// (`str(3.0)` is `3`, where Python prints `3.0`).
pub fn fmt_num(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e16 {
        format!("{}", n as i64)
    } else {
        fmt_float(n)
    }
}

/// True for characters Python's repr writes as an escape.
fn needs_escape(c: char) -> bool {
    c.is_control() || (c.is_whitespace() && c != ' ') || matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{feff}')
}

fn repr_str(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if needs_escape(c) => {
                let code = c as u32;
                out.push_str(&if code < 0x100 { format!("\\x{code:02x}") } else if code < 0x10000 { format!("\\u{code:04x}") } else { format!("\\U{code:08x}") });
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

pub fn py_repr(v: &Value) -> String {
    let mut out = String::new();
    let _ = write_value(v, true, &mut std::collections::HashSet::new(), &mut out);
    out
}

/// The repr of a result, for display; too long or too deep is an error.
pub fn repr_checked(v: &Value) -> JsResult<String> {
    text_of(v, true)
}

/// `str()` or `repr()` as a value: too long or too deep is an error.
fn text_of(v: &Value, quoted: bool) -> JsResult<String> {
    if let Value::Str(s) = v {
        if !quoted {
            return Ok(s.to_string());
        }
    }
    let mut out = String::new();
    write_value(v, quoted, &mut std::collections::HashSet::new(), &mut out)?;
    if out.len() as f64 > MAX_STR {
        return memory_error("string");
    }
    Ok(out)
}

/// Write `v` as Python prints it. `open` holds the containers being
/// written, so one that contains itself prints as `[...]`. Writing stops
/// with an error once the text or the nesting passes its limit.
fn write_value(v: &Value, quoted: bool, open: &mut std::collections::HashSet<*const ()>, out: &mut String) -> JsResult<()> {
    if out.len() as f64 > MAX_STR {
        return memory_error("string");
    }
    match v {
        Value::Undefined | Value::Null => out.push_str("None"),
        Value::Bool(true) => out.push_str("True"),
        Value::Bool(false) => out.push_str("False"),
        Value::Num(n) => out.push_str(&fmt_num(*n)),
        Value::Str(s) if quoted => out.push_str(&repr_str(s)),
        Value::Str(s) => out.push_str(s),
        Value::Array(a) => {
            let id = Rc::as_ptr(a) as *const ();
            if open.contains(&id) {
                out.push_str("[...]");
                return Ok(());
            }
            if open.len() > MAX_NESTING {
                return err("RecursionError: maximum recursion depth exceeded while getting the repr of an object");
            }
            open.insert(id);
            out.push('[');
            for (i, item) in a.borrow().iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_value(item, true, open, out)?;
            }
            out.push(']');
            open.remove(&id);
        }
        Value::Object(o) => {
            let id = Rc::as_ptr(o) as *const ();
            if open.contains(&id) {
                out.push_str("{...}");
                return Ok(());
            }
            if open.len() > MAX_NESTING {
                return err("RecursionError: maximum recursion depth exceeded while getting the repr of an object");
            }
            open.insert(id);
            out.push('{');
            for (i, (k, item)) in o.borrow().iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&repr_str(k));
                out.push_str(": ");
                write_value(item, true, open, out)?;
            }
            out.push('}');
            open.remove(&id);
        }
        Value::Closure(_) | Value::Native(_) => out.push_str("<function>"),
        Value::Host(_) => out.push_str("<object>"),
        Value::Regex(_) => out.push_str("<regex>"),
    }
    Ok(())
}

fn chars(s: &str) -> Vec<Value> {
    s.chars().map(|c| Value::str(c.encode_utf8(&mut [0; 4]))).collect()
}

/// The items of an iterable: a list, the characters of a string, or the keys
/// of a dictionary.
pub fn iterate(v: &Value) -> JsResult<Vec<Value>> {
    match v {
        Value::Array(a) => Ok(a.borrow().clone()),
        Value::Str(s) => {
            // One list item per character: the list limit applies.
            if s.len() as f64 > MAX_LIST && s.chars().count() as f64 > MAX_LIST {
                return memory_error("list");
            }
            Ok(chars(s))
        }
        Value::Object(o) => Ok(o.borrow().iter().map(|(k, _)| Value::Str(k.clone())).collect()),
        other => type_error(format!("'{}' object is not iterable", type_name(other))),
    }
}

fn operands<T>(sym: &str, a: &Value, b: &Value) -> JsResult<T> {
    type_error(format!("unsupported operand type(s) for {sym}: '{}' and '{}'", type_name(a), type_name(b)))
}

/// How often a sequence of `len` items is repeated by `* n`, within `limit`
/// items in total.
fn repeat_count(n: f64, len: usize, limit: f64, what: &str) -> JsResult<usize> {
    if n.fract() != 0.0 {
        return type_error("can't multiply sequence by non-int of type 'float'".into());
    }
    if len == 0 || n <= 0.0 {
        return Ok(0);
    }
    if n * len as f64 > limit {
        return memory_error(what);
    }
    Ok(n as usize)
}

fn repeat_list(items: &[Value], n: f64) -> JsResult<Vec<Value>> {
    let count = repeat_count(n, items.len(), MAX_LIST, "list")?;
    let mut out = Vec::with_capacity(items.len() * count);
    for _ in 0..count {
        out.extend(items.iter().cloned());
    }
    Ok(out)
}

/// CPython's float divmod: the remainder takes the sign of the divisor and
/// the quotient is floored. Exact for whole numbers below 2^53.
fn divmod(a: f64, b: f64) -> (f64, f64) {
    let mut m = a % b;
    let mut div = (a - m) / b;
    if m != 0.0 {
        if (b < 0.0) != (m < 0.0) {
            m += b;
            div -= 1.0;
        }
    } else {
        m = 0.0f64.copysign(b);
    }
    let floor = if div != 0.0 {
        let f = div.floor();
        if div - f > 0.5 { f + 1.0 } else { f }
    } else {
        0.0f64.copysign(a / b)
    };
    (floor, m)
}

fn pow(a: f64, b: f64) -> JsResult<Value> {
    if a == 0.0 && b < 0.0 && b.is_finite() {
        return err("ZeroDivisionError: 0.0 cannot be raised to a negative power");
    }
    if a < 0.0 && a.is_finite() && b.fract() != 0.0 && b.is_finite() {
        return err("ValueError: a negative number raised to a fractional power is a complex number, which is not supported");
    }
    let r = a.powf(b);
    if r.is_infinite() && a.is_finite() && b.is_finite() {
        return err("OverflowError: result too large");
    }
    Ok(Value::Num(r))
}

pub fn binary(op: PyOp, a: &Value, b: &Value, host: &mut dyn Host) -> JsResult<Value> {
    use PyOp::*;
    // Numbers first: by far the most common case.
    if let (Value::Num(x), Value::Num(y)) = (a, b) {
        match op {
            Lt => return Ok(Value::Bool(x < y)),
            Le => return Ok(Value::Bool(x <= y)),
            Gt => return Ok(Value::Bool(x > y)),
            Ge => return Ok(Value::Bool(x >= y)),
            Eq => return Ok(Value::Bool(x == y)),
            Ne => return Ok(Value::Bool(x != y)),
            Add | IAdd => return Ok(Value::Num(x + y)),
            Sub => return Ok(Value::Num(x - y)),
            Mul | IMul => return Ok(Value::Num(x * y)),
            _ => {}
        }
    }
    Ok(match op {
        Eq => Value::Bool(eq_checked(a, b)?),
        Ne => Value::Bool(!eq_checked(a, b)?),
        Lt => Value::Bool(py_cmp(a, b, "<")? == Some(Ordering::Less)),
        Le => Value::Bool(matches!(py_cmp(a, b, "<=")?, Some(Ordering::Less | Ordering::Equal))),
        Gt => Value::Bool(py_cmp(a, b, ">")? == Some(Ordering::Greater)),
        Ge => Value::Bool(matches!(py_cmp(a, b, ">=")?, Some(Ordering::Greater | Ordering::Equal))),
        Add | IAdd => match (a, b) {
            (Value::Str(x), Value::Str(y)) => {
                if (x.len() + y.len()) as f64 > MAX_STR {
                    return memory_error("string");
                }
                Value::str(&format!("{x}{y}"))
            }
            (Value::Array(x), Value::Array(y)) => {
                if (x.borrow().len() + y.borrow().len()) as f64 > MAX_LIST {
                    return memory_error("list");
                }
                if op == IAdd {
                    let extra = y.borrow().clone();
                    x.borrow_mut().extend(extra);
                    a.clone()
                } else {
                    let mut out = x.borrow().clone();
                    out.extend(y.borrow().iter().cloned());
                    Value::array(out)
                }
            }
            _ => match (num(a), num(b)) {
                (Some(x), Some(y)) => Value::Num(x + y),
                _ => return operands("+", a, b),
            },
        },
        Mul | IMul => match (a, b) {
            (Value::Str(t), n) | (n, Value::Str(t)) if num(n).is_some() => Value::str(&t.repeat(repeat_count(num(n).unwrap_or(0.0), t.len(), MAX_STR, "string")?)),
            (Value::Array(l), n) | (n, Value::Array(l)) if num(n).is_some() => {
                let out = repeat_list(&l.borrow(), num(n).unwrap_or(0.0))?;
                // `xs *= n` changes the list itself.
                if op == IMul && matches!(a, Value::Array(_)) {
                    *l.borrow_mut() = out;
                    a.clone()
                } else {
                    Value::array(out)
                }
            }
            _ => match (num(a), num(b)) {
                (Some(x), Some(y)) => Value::Num(x * y),
                _ => return operands("*", a, b),
            },
        },
        Sub | Div | FloorDiv | Mod | Pow => {
            let sym = match op {
                Sub => "-",
                Div => "/",
                FloorDiv => "//",
                Mod => "%",
                _ => "** or pow()",
            };
            if op == Mod && matches!(a, Value::Str(_)) {
                return unsupported("Python '%' string formatting; use an f-string");
            }
            let (Some(x), Some(y)) = (num(a), num(b)) else { return operands(sym, a, b) };
            match op {
                Sub => Value::Num(x - y),
                Pow => return pow(x, y),
                _ if y == 0.0 => {
                    return err(match op {
                        Div => "ZeroDivisionError: division by zero",
                        FloorDiv => "ZeroDivisionError: integer division or modulo by zero",
                        _ => "ZeroDivisionError: integer modulo by zero",
                    })
                }
                Div => Value::Num(x / y),
                FloorDiv => Value::Num(divmod(x, y).0),
                _ => Value::Num(divmod(x, y).1),
            }
        }
        In => Value::Bool(contains(b, a, host)?),
        NotIn => Value::Bool(!contains(b, a, host)?),
        Index => index(a, b, host)?,
        _ => return err(format!("internal error: {op:?} is not a binary operation")),
    })
}

fn contains(container: &Value, item: &Value, host: &mut dyn Host) -> JsResult<bool> {
    match container {
        Value::Array(a) => {
            for v in a.borrow().iter() {
                if eq_checked(v, item)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        Value::Str(s) => match item {
            Value::Str(needle) => Ok(s.contains(&**needle)),
            other => type_error(format!("'in <string>' requires string as left operand, not {}", type_name(other))),
        },
        Value::Object(o) => match item {
            Value::Str(k) => Ok(o.borrow().iter().any(|(key, _)| key == k)),
            // Keys are strings; anything else is simply not there (a tuple
            // is a list here, so CPython's "unhashable" cannot be told apart).
            _ => Ok(false),
        },
        Value::Host(h) => match item {
            Value::Str(k) => Ok(host.has(*h, k)),
            other => type_error(format!("a field name must be a string, not {}", type_name(other))),
        },
        other => type_error(format!("argument of type '{}' is not iterable", type_name(other))),
    }
}

/// A list or string position from a Python index (negative counts from the end).
fn position(i: &Value, len: usize, what: &str) -> JsResult<usize> {
    let Some(n) = num(i).filter(|n| n.fract() == 0.0) else {
        return type_error(format!("{what} indices must be integers, not {}", type_name(i)));
    };
    let at = if n < 0.0 { n + len as f64 } else { n };
    if at < 0.0 || at >= len as f64 {
        return err(format!("IndexError: {what} index out of range"));
    }
    Ok(at as usize)
}

fn index(obj: &Value, key: &Value, host: &mut dyn Host) -> JsResult<Value> {
    match obj {
        Value::Array(a) => {
            let items = a.borrow();
            Ok(items[position(key, items.len(), "list")?].clone())
        }
        Value::Str(s) => {
            if s.is_ascii() {
                let at = position(key, s.len(), "string")?;
                return Ok(Value::str(&s[at..=at]));
            }
            let cs: Vec<char> = s.chars().collect();
            Ok(Value::str(cs[position(key, cs.len(), "string")?].encode_utf8(&mut [0; 4])))
        }
        Value::Object(o) => match key {
            Value::Str(k) => match o.borrow().iter().find(|(name, _)| name == k) {
                Some((_, v)) => Ok(v.clone()),
                None => err(format!("KeyError: {}", repr_str(k))),
            },
            other => err(format!("KeyError: {} (dictionary keys are strings here)", py_repr(other))),
        },
        Value::Host(h) => match key {
            Value::Str(k) => host.get(*h, k),
            other => type_error(format!("a field name must be a string, not {}", type_name(other))),
        },
        other => type_error(format!("'{}' object is not subscriptable", type_name(other))),
    }
}

/// `object[key] = value`.
pub fn set_index(obj: &Value, key: &Value, value: Value) -> JsResult<()> {
    match obj {
        Value::Array(a) => {
            let len = a.borrow().len();
            let at = position(key, len, "list").map_err(|e| if e.msg.starts_with("IndexError") { JsError::new("IndexError: list assignment index out of range") } else { e })?;
            a.borrow_mut()[at] = value;
            Ok(())
        }
        Value::Object(o) => match key {
            Value::Str(k) => {
                let mut map = o.borrow_mut();
                let full = map.len() >= MAX_DICT;
                match map.iter_mut().find(|(name, _)| name == k) {
                    Some(entry) => entry.1 = value,
                    None if full => return err(format!("MemoryError: dictionary too large (more than {MAX_DICT} keys)")),
                    None => map.push((k.clone(), value)),
                }
                Ok(())
            }
            other => type_error(format!("dictionary keys must be strings here, not {}", type_name(other))),
        },
        other => type_error(format!("'{}' object does not support item assignment", type_name(other))),
    }
}

fn slice_bound(v: &Value, len: usize, default: usize) -> JsResult<usize> {
    if is_none(v) {
        return Ok(default);
    }
    let Some(n) = num(v).filter(|n| n.fract() == 0.0) else {
        return type_error("slice indices must be integers or None".into());
    };
    let at = if n < 0.0 { n + len as f64 } else { n };
    Ok(at.clamp(0.0, len as f64) as usize)
}

fn slice(obj: &Value, start: &Value, stop: &Value) -> JsResult<Value> {
    let take = |len: usize| -> JsResult<(usize, usize)> {
        let (a, b) = (slice_bound(start, len, 0)?, slice_bound(stop, len, len)?);
        Ok((a, b.max(a)))
    };
    match obj {
        Value::Array(l) => {
            let items = l.borrow();
            let (a, b) = take(items.len())?;
            Ok(Value::array(items[a..b].to_vec()))
        }
        Value::Str(s) => {
            let cs: Vec<char> = s.chars().collect();
            let (a, b) = take(cs.len())?;
            Ok(Value::str(&cs[a..b].iter().collect::<String>()))
        }
        other => type_error(format!("'{}' object is not subscriptable", type_name(other))),
    }
}

pub fn unary(op: PyOp, v: &Value) -> JsResult<Value> {
    Ok(match op {
        PyOp::Truth => Value::Bool(truthy(v)),
        PyOp::Not => Value::Bool(!truthy(v)),
        PyOp::IsNone => Value::Bool(is_none(v)),
        PyOp::IsNotNone => Value::Bool(!is_none(v)),
        PyOp::Neg | PyOp::Pos => match num(v) {
            Some(n) => Value::Num(if op == PyOp::Neg { -n } else { n }),
            None => return type_error(format!("bad operand type for unary {}: '{}'", if op == PyOp::Neg { '-' } else { '+' }, type_name(v))),
        },
        PyOp::Iter => Value::array(iterate(v)?),
        PyOp::Unpack(n) => {
            let items = match v {
                Value::Array(_) | Value::Str(_) | Value::Object(_) => iterate(v)?,
                other => return type_error(format!("cannot unpack non-iterable {} object", type_name(other))),
            };
            match items.len().cmp(&usize::from(n)) {
                Ordering::Equal => Value::array(items),
                Ordering::Less => return err(format!("ValueError: not enough values to unpack (expected {n}, got {})", items.len())),
                Ordering::Greater => return err(format!("ValueError: too many values to unpack (expected {n})")),
            }
        }
        PyOp::Str => Value::str(&text_of(v, false)?),
        PyOp::Repr => Value::str(&text_of(v, true)?),
        _ => return err(format!("internal error: {op:?} is not a unary operation")),
    })
}

fn arity<T>(name: &str, expected: &str, got: usize) -> JsResult<T> {
    type_error(format!("{name}() takes {expected} ({got} given)"))
}

fn int_arg(v: &Value, name: &str) -> JsResult<f64> {
    match num(v).filter(|n| n.fract() == 0.0) {
        Some(n) => Ok(n),
        None => type_error(format!("{name}: '{}' object cannot be interpreted as an integer", type_name(v))),
    }
}

/// Round half to even at `digits` decimals, on the number's exact value, as
/// CPython does.
fn round(n: f64, digits: f64) -> f64 {
    if !n.is_finite() {
        return n;
    }
    if digits >= 0.0 {
        // Rust rounds the exact binary value half to even, as CPython does.
        let digits = digits.min(400.0) as usize;
        return format!("{n:.digits$}").parse().unwrap_or(n);
    }
    // Round the exact decimal expansion at a position left of the point.
    let k = (-digits).min(400.0) as usize;
    let exact = format!("{:.1100}", n.abs());
    let (whole, fraction) = exact.split_once('.').unwrap_or((&exact, ""));
    let padded = format!("{}{whole}", "0".repeat((k + 1).saturating_sub(whole.len())));
    let (head, tail) = padded.split_at(padded.len() - k);
    let rest_is_zero = tail[1..].bytes().all(|b| b == b'0') && fraction.bytes().all(|b| b == b'0');
    let last_even = (head.as_bytes()[head.len() - 1] - b'0').is_multiple_of(2);
    let up = match tail.as_bytes()[0] {
        b'0'..=b'4' => false,
        b'5' if rest_is_zero => !last_even,
        _ => true,
    };
    let mut digits: Vec<u8> = head.bytes().collect();
    if up {
        let mut i = digits.len();
        loop {
            if i == 0 {
                digits.insert(0, b'1');
                break;
            }
            i -= 1;
            if digits[i] == b'9' {
                digits[i] = b'0';
            } else {
                digits[i] += 1;
                break;
            }
        }
    }
    let text = format!("{}{}", String::from_utf8_lossy(&digits), "0".repeat(k));
    let magnitude: f64 = text.parse().unwrap_or(0.0);
    if n < 0.0 { -magnitude } else { magnitude }
}

/// Underscores are allowed only between two digits.
fn underscores_ok(t: &str) -> bool {
    let b = t.as_bytes();
    (0..b.len()).all(|i| b[i] != b'_' || (i > 0 && i + 1 < b.len() && b[i - 1].is_ascii_digit() && b[i + 1].is_ascii_digit()))
}

fn parse_int(text: &str) -> Option<f64> {
    let t = text.trim();
    let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit() || b == b'_') || !underscores_ok(digits) {
        return None;
    }
    t.replace('_', "").parse::<f64>().ok()
}

fn parse_float(text: &str) -> Option<f64> {
    let t = text.trim();
    match t.to_ascii_lowercase().as_str() {
        "nan" | "+nan" | "-nan" => return Some(f64::NAN),
        "inf" | "+inf" | "infinity" | "+infinity" => return Some(f64::INFINITY),
        "-inf" | "-infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-' | b'_')) || !underscores_ok(t) {
        return None;
    }
    t.replace('_', "").parse::<f64>().ok()
}

/// Smallest or largest of the items, keeping the first of equals as Python does.
fn extreme(items: &[Value], want: Ordering, name: &str) -> JsResult<Value> {
    let Some(mut best) = items.first() else {
        return err(format!("ValueError: {name}() arg is an empty sequence"));
    };
    let op = if want == Ordering::Less { "<" } else { ">" };
    for item in &items[1..] {
        if py_cmp(item, best, op)? == Some(want) {
            best = item;
        }
    }
    Ok(best.clone())
}

/// Stable sort with Python's ordering; `keys` are compared, `items` returned.
fn sort_values(engine: &mut Engine, items: Vec<Value>, key: &Value, reverse: bool, host: &mut dyn Host) -> JsResult<Vec<Value>> {
    let mut keyed: Vec<(Value, Value)> = Vec::with_capacity(items.len());
    for item in items {
        let k = if is_none(key) { item.clone() } else { engine.call(key, vec![item.clone()], host)? };
        keyed.push((k, item));
    }
    let mut failure: Option<JsError> = None;
    keyed.sort_by(|a, b| {
        let (x, y) = if reverse { (&b.0, &a.0) } else { (&a.0, &b.0) };
        match py_cmp(x, y, "<") {
            Ok(o) => o.unwrap_or(Ordering::Equal),
            Err(e) => {
                failure.get_or_insert(e);
                Ordering::Equal
            }
        }
    });
    match failure {
        Some(e) => Err(e),
        None => Ok(keyed.into_iter().map(|(_, v)| v).collect()),
    }
}

pub fn builtin(engine: &mut Engine, f: PyBuiltin, args: &[Value], host: &mut dyn Host) -> JsResult<Value> {
    use PyBuiltin::*;
    let none = Value::Null;
    let arg = |i: usize| args.get(i).unwrap_or(&none);
    let one = |name: &str| -> JsResult<&Value> {
        if args.len() == 1 { Ok(&args[0]) } else { arity(name, "exactly one argument", args.len()) }
    };
    Ok(match f {
        Len => match one("len")? {
            Value::Array(a) => Value::Num(a.borrow().len() as f64),
            Value::Str(s) => Value::Num(if s.is_ascii() { s.len() } else { s.chars().count() } as f64),
            Value::Object(o) => Value::Num(o.borrow().len() as f64),
            other => return type_error(format!("object of type '{}' has no len()", type_name(other))),
        },
        Min | Max => {
            let (name, want) = if f == Min { ("min", Ordering::Less) } else { ("max", Ordering::Greater) };
            match args.len() {
                0 => return arity(name, "at least 1 argument", 0),
                1 => extreme(&iterate(&args[0])?, want, name)?,
                _ => extreme(args, want, name)?,
            }
        }
        Abs => match num(one("abs")?) {
            Some(n) => Value::Num(n.abs()),
            None => return type_error(format!("bad operand type for abs(): '{}'", type_name(&args[0]))),
        },
        Round => {
            if args.is_empty() || args.len() > 2 {
                return arity("round", "1 or 2 arguments", args.len());
            }
            let Some(n) = num(&args[0]) else { return type_error(format!("type {} doesn't define __round__ method", type_name(&args[0]))) };
            let digits = if is_none(arg(1)) { 0.0 } else { int_arg(arg(1), "round")? };
            if is_none(arg(1)) && !n.is_finite() {
                return err(if n.is_nan() { "ValueError: cannot convert float NaN to integer" } else { "OverflowError: cannot convert float infinity to integer" });
            }
            let r = round(n, digits);
            if r.is_infinite() && n.is_finite() {
                return err("OverflowError: rounded value too large to represent");
            }
            Value::Num(if is_none(arg(1)) { r + 0.0 } else { r })
        }
        Sum => {
            if args.is_empty() || args.len() > 2 {
                return arity("sum", "1 or 2 arguments", args.len());
            }
            let mut total = if args.len() == 2 { args[1].clone() } else { Value::Num(0.0) };
            if matches!(total, Value::Str(_)) {
                return type_error("sum() can't sum strings [use ''.join(seq) instead]".into());
            }
            for item in iterate(&args[0])? {
                total = binary(PyOp::Add, &total, &item, host)?;
            }
            total
        }
        Any => Value::Bool(iterate(one("any")?)?.iter().any(truthy)),
        All => Value::Bool(iterate(one("all")?)?.iter().all(truthy)),
        Range => {
            let (start, stop, step) = match args.len() {
                1 => (0.0, int_arg(&args[0], "range")?, 1.0),
                2 => (int_arg(&args[0], "range")?, int_arg(&args[1], "range")?, 1.0),
                3 => (int_arg(&args[0], "range")?, int_arg(&args[1], "range")?, int_arg(&args[2], "range")?),
                n => return arity("range", "1 to 3 arguments", n),
            };
            if step == 0.0 {
                return err("ValueError: range() arg 3 must not be zero");
            }
            let count = ((stop - start) / step).ceil().max(0.0);
            if count > MAX_LIST {
                return memory_error("range");
            }
            Value::array((0..count as usize).map(|i| Value::Num(start + step * i as f64)).collect())
        }
        Enumerate => {
            if args.is_empty() || args.len() > 2 {
                return arity("enumerate", "1 or 2 arguments", args.len());
            }
            let start = if args.len() == 2 { int_arg(&args[1], "enumerate")? } else { 0.0 };
            Value::array(iterate(&args[0])?.into_iter().enumerate().map(|(i, v)| Value::array(vec![Value::Num(start + i as f64), v])).collect())
        }
        Zip => {
            let lists: Vec<Vec<Value>> = args.iter().map(iterate).collect::<JsResult<_>>()?;
            let shortest = lists.iter().map(Vec::len).min().unwrap_or(0);
            Value::array((0..shortest).map(|i| Value::array(lists.iter().map(|l| l[i].clone()).collect())).collect())
        }
        Sorted => Value::array(sort_values(engine, iterate(arg(0))?, arg(1), truthy(arg(2)), host)?),
        Reversed => {
            let mut items = iterate(one("reversed")?)?;
            items.reverse();
            Value::array(items)
        }
        Int | Float if args.is_empty() => Value::Num(0.0),
        Int => match one("int")? {
            Value::Str(s) => match parse_int(s) {
                Some(n) => Value::Num(n),
                None => return err(format!("ValueError: invalid literal for int() with base 10: {}", repr_str(s))),
            },
            v => match num(v) {
                Some(n) if n.is_nan() => return err("ValueError: cannot convert float NaN to integer"),
                Some(n) if n.is_infinite() => return err("OverflowError: cannot convert float infinity to integer"),
                // Whole numbers have no negative zero.
                Some(n) => Value::Num(n.trunc() + 0.0),
                None => return type_error(format!("int() argument must be a string or a number, not '{}'", type_name(v))),
            },
        },
        Float => match one("float")? {
            Value::Str(s) => match parse_float(s) {
                Some(n) => Value::Num(n),
                None => return err(format!("ValueError: could not convert string to float: {}", repr_str(s))),
            },
            v => match num(v) {
                Some(n) => Value::Num(n),
                None => return type_error(format!("float() argument must be a string or a number, not '{}'", type_name(v))),
            },
        },
        Str => Value::str(&if args.is_empty() { String::new() } else { text_of(one("str")?, false)? }),
        Bool => Value::Bool(args.first().is_some_and(truthy)),
        List => Value::array(if args.is_empty() { Vec::new() } else { iterate(one("list")?)? }),
        Print => {
            let parts = args.iter().map(|a| text_of(a, false)).collect::<JsResult<Vec<_>>>()?;
            host.debug(&parts.join(" "));
            Value::Null
        }
    })
}

pub fn math(f: PyMath, args: &[Value]) -> JsResult<Value> {
    use PyMath::*;
    let name = format!("{f:?}").to_lowercase();
    let want = if f == Pow { 2 } else if f == Log { args.len().clamp(1, 2) } else { 1 };
    if args.len() != want {
        return type_error(format!("math.{name}() takes {want} argument(s) ({} given)", args.len()));
    }
    let mut xs = [0.0f64; 2];
    for (i, a) in args.iter().enumerate() {
        xs[i] = match num(a) {
            Some(n) => n,
            None => return type_error(format!("math.{name}(): must be real number, not {}", type_name(a))),
        };
    }
    let x = xs[0];
    let domain = || err::<Value>("ValueError: math domain error");
    Ok(match f {
        Log | Log10 | Log2 if x <= 0.0 => return domain(),
        Log if args.len() == 2 => {
            if xs[1] <= 0.0 {
                return domain();
            }
            if xs[1] == 1.0 {
                return err("ZeroDivisionError: float division by zero");
            }
            Value::Num(x.ln() / xs[1].ln())
        }
        Log => Value::Num(x.ln()),
        Log10 => Value::Num(x.log10()),
        Log2 => Value::Num(x.log2()),
        Sqrt if x < 0.0 => return domain(),
        Sqrt => Value::Num(x.sqrt()),
        Exp => {
            let r = x.exp();
            if r.is_infinite() && x.is_finite() {
                return err("OverflowError: math range error");
            }
            Value::Num(r)
        }
        Floor | Ceil | Trunc if x.is_nan() => return err("ValueError: cannot convert float NaN to integer"),
        Floor | Ceil | Trunc if x.is_infinite() => return err("OverflowError: cannot convert float infinity to integer"),
        Floor => Value::Num(x.floor()),
        Ceil => Value::Num(x.ceil()),
        Trunc => Value::Num(x.trunc()),
        Fabs => Value::Num(x.abs()),
        Isnan => Value::Bool(x.is_nan()),
        Isinf => Value::Bool(x.is_infinite()),
        Pow => {
            if x == 0.0 && xs[1] < 0.0 && xs[1].is_finite() || (x < 0.0 && x.is_finite() && xs[1].fract() != 0.0 && xs[1].is_finite()) {
                return domain();
            }
            let r = x.powf(xs[1]);
            if r.is_infinite() && x.is_finite() && xs[1].is_finite() {
                return err("OverflowError: math range error");
            }
            Value::Num(r)
        }
    })
}

/// Operations with any number of operands.
pub fn nary(engine: &mut Engine, op: PyOp, args: &[Value], host: &mut dyn Host) -> JsResult<Value> {
    match op {
        PyOp::Slice => slice(&args[0], &args[1], &args[2]),
        PyOp::Concat => {
            let mut out = String::new();
            for a in args {
                match a {
                    Value::Str(s) => out.push_str(s),
                    other => out.push_str(&text_of(other, false)?),
                }
                if out.len() as f64 > MAX_STR {
                    return memory_error("string");
                }
            }
            Ok(Value::str(&out))
        }
        PyOp::Call(f) => builtin(engine, f, args, host),
        PyOp::Math(f) => math(f, args),
        _ if args.len() == 1 => unary(op, &args[0]),
        _ if args.len() == 2 => binary(op, &args[0], &args[1], host),
        _ => err(format!("internal error: {op:?} with {} operands", args.len())),
    }
}

fn group_thousands(digits: &str) -> String {
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A parsed f-string format specification:
/// `[[fill]align][sign][0][width][,][.precision][type]`.
pub struct Spec {
    fill: Option<char>,
    align: Option<char>,
    sign: char,
    sign_given: bool,
    zero: bool,
    width: usize,
    comma: bool,
    precision: Option<usize>,
    ty: Option<char>,
}

/// Parse a format specification. The front end calls this when a file is
/// loaded, so an unsupported one is refused before any variant is read.
pub fn parse_spec(spec: &str) -> Result<Spec, String> {
    let cs: Vec<char> = spec.chars().collect();
    let is_align = |c: &char| matches!(c, '<' | '>' | '^' | '=');
    let mut i = 0;
    let (mut fill, mut align) = (None, None);
    if cs.len() >= 2 && is_align(&cs[1]) {
        (fill, align) = (Some(cs[0]), Some(cs[1]));
        i = 2;
    } else if cs.first().is_some_and(is_align) {
        align = Some(cs[0]);
        i = 1;
    }
    let mut sign = '-';
    let sign_given = cs.get(i).is_some_and(|c| matches!(c, '+' | '-' | ' '));
    if sign_given {
        sign = cs[i];
        i += 1;
    }
    if cs.get(i).is_some_and(|c| matches!(c, '#' | 'z')) {
        return Err(format!("the '{}' option of a format specification", cs[i]));
    }
    let zero = cs.get(i) == Some(&'0');
    if zero {
        i += 1;
    }
    let mut width = 0usize;
    while let Some(d) = cs.get(i).and_then(|c| c.to_digit(10)) {
        width = width.saturating_mul(10).saturating_add(d as usize);
        i += 1;
    }
    let comma = cs.get(i) == Some(&',');
    if comma {
        i += 1;
    } else if cs.get(i) == Some(&'_') {
        return Err("the '_' grouping option (use ',')".to_string());
    }
    let mut precision = None;
    if cs.get(i) == Some(&'.') {
        i += 1;
        let (mut p, from) = (0usize, i);
        while let Some(d) = cs.get(i).and_then(|c| c.to_digit(10)) {
            p = p.saturating_mul(10).saturating_add(d as usize);
            i += 1;
        }
        if i == from {
            return Err(format!("the format specification '{spec}'"));
        }
        precision = Some(p);
    }
    let ty = cs.get(i).copied();
    if ty.is_some() {
        i += 1;
    }
    if i != cs.len() {
        return Err(format!("the format specification '{spec}'"));
    }
    if let Some(t) = ty {
        if !matches!(t, 'd' | 'f' | 'F' | 'e' | 'E' | 'g' | 'G' | '%' | 's') {
            return Err(format!("the format type '{t}' (available: d, f, e, g, %, s)"));
        }
    }
    if width > 10_000 || precision.is_some_and(|p| p > 300) {
        return Err(format!("a width or precision as large as in '{spec}'"));
    }
    Ok(Spec { fill, align, sign, sign_given, zero, width, comma, precision, ty })
}

/// A float with `precision` significant digits and no format type, as
/// Python writes it: like `g`, but a fixed-point result keeps a digit after
/// the point, and the exponent form starts one power of ten earlier.
fn general(x: f64, precision: usize) -> String {
    let p = precision.max(1);
    let sci = format!("{:.*e}", p - 1, x);
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    if exp < -4 || exp >= p as i32 - 1 {
        let m = if digits.len() > 1 { format!("{}.{}", &digits[..1], &digits[1..]) } else { digits.to_string() };
        return format!("{m}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    if exp < 0 {
        return format!("0.{}{digits}", "0".repeat((-exp - 1) as usize));
    }
    let point = exp as usize + 1;
    if digits.len() <= point {
        format!("{digits}{}.0", "0".repeat(point - digits.len()))
    } else {
        format!("{}.{}", &digits[..point], &digits[point..])
    }
}

/// Insert thousands separators into the digits before the point, exponent
/// or percent sign.
fn group_integer_part(text: &str) -> String {
    let end = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    format!("{}{}", group_thousands(&text[..end]), &text[end..])
}

fn pad(text: String, width: usize, fill: char, align: char) -> String {
    let len = text.chars().count();
    if len >= width {
        return text;
    }
    let total = width - len;
    let (left, right) = match align {
        '<' => (0, total),
        '^' => (total / 2, total - total / 2),
        _ => (total, 0),
    };
    format!("{}{text}{}", fill.to_string().repeat(left), fill.to_string().repeat(right))
}

/// Format `v` with an f-string specification.
pub fn format_spec(v: &Value, spec: &str) -> JsResult<String> {
    let sp = parse_spec(spec).map_err(|what| JsError::new(format!("ValueError: {what} is not supported")))?;
    let Some(n) = num(v) else {
        // Strings; anything else has no format specification in Python.
        let Value::Str(text) = v else {
            return type_error(format!("unsupported format string passed to {}.__format__", type_name(v)));
        };
        if !matches!(sp.ty, None | Some('s')) {
            return err(format!("ValueError: Unknown format code '{}' for object of type 'str'", sp.ty.unwrap_or('?')));
        }
        if sp.sign_given || sp.comma || sp.align == Some('=') {
            return err("ValueError: sign, ',' and '=' are not allowed in a string format specifier");
        }
        let text: String = match sp.precision {
            Some(p) => text.chars().take(p).collect(),
            None => text.to_string(),
        };
        return Ok(pad(text, sp.width, sp.fill.unwrap_or(if sp.zero { '0' } else { ' ' }), sp.align.unwrap_or('<')));
    };

    let magnitude = n.abs();
    let special = if magnitude.is_nan() { Some("nan") } else if magnitude.is_infinite() { Some("inf") } else { None };
    let p = sp.precision.unwrap_or(6);
    let (mut body, float_like) = match sp.ty {
        Some('s') => return err(format!("ValueError: Unknown format code 's' for object of type '{}'", type_name(v))),
        Some('d') => {
            if n.fract() != 0.0 || !n.is_finite() {
                return err("ValueError: Unknown format code 'd' for object of type 'float'");
            }
            if sp.precision.is_some() {
                return err("ValueError: Precision not allowed in integer format specifier");
            }
            (format!("{magnitude:.0}"), false)
        }
        Some(t @ ('f' | 'F')) => {
            let text = special.map_or_else(|| format!("{magnitude:.p$}"), String::from);
            (if t == 'F' { text.to_uppercase() } else { text }, true)
        }
        Some(t @ ('e' | 'E')) => {
            let text = match special {
                Some(name) => name.to_string(),
                None => {
                    let text = format!("{magnitude:.p$e}");
                    let (m, e) = text.split_once('e').unwrap_or((&text, "0"));
                    let e: i32 = e.parse().unwrap_or(0);
                    format!("{m}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs())
                }
            };
            (if t == 'E' { text.to_uppercase() } else { text }, true)
        }
        Some(t @ ('g' | 'G')) => {
            let text = special.map_or_else(|| crate::numfmt::c_g(magnitude, p.max(1)), String::from);
            (if t == 'G' { text.to_uppercase() } else { text }, true)
        }
        Some('%') => (special.map_or_else(|| format!("{:.p$}%", magnitude * 100.0), |name| format!("{name}%")), true),
        _ => match (sp.precision, special) {
            (_, Some(name)) => (name.to_string(), true),
            (Some(p), None) => (general(magnitude, p), true),
            (None, None) => (fmt_num(magnitude), n.fract() != 0.0),
        },
    };
    if sp.comma && special.is_none() {
        body = group_integer_part(&body);
    }
    // A whole number has no negative zero; a float keeps its sign.
    let negative = n < 0.0 || (n == 0.0 && n.is_sign_negative() && float_like);
    let sign = match (negative, sp.sign) {
        (true, _) => "-",
        (false, '+') => "+",
        (false, ' ') => " ",
        _ => "",
    };
    let fill = sp.fill.unwrap_or(if sp.zero { '0' } else { ' ' });
    match sp.align.unwrap_or(if sp.zero { '=' } else { '>' }) {
        '=' => {
            let used = sign.len() + body.chars().count();
            if fill == '0' && sp.comma && special.is_none() {
                // Zeros are part of the number, so they are grouped too.
                let end = body.find(|c: char| !(c.is_ascii_digit() || c == ',')).unwrap_or(body.len());
                let (mut whole, rest) = (body[..end].replace(',', ""), body[end..].to_string());
                while sign.len() + group_thousands(&whole).len() + rest.len() < sp.width {
                    whole.insert(0, '0');
                }
                Ok(format!("{sign}{}{rest}", group_thousands(&whole)))
            } else {
                Ok(format!("{sign}{}{body}", fill.to_string().repeat(sp.width.saturating_sub(used))))
            }
        }
        align => Ok(pad(format!("{sign}{body}"), sp.width, fill, align)),
    }
}

/// Every method name the front end accepts, so that a misspelt method is
/// reported when the file is loaded.
/// The number of arguments a method takes here, over every type that has
/// it. `None` for a name that is not a method. More arguments than this
/// (`find(x, start)`) are refused when the file is loaded.
pub fn method_arguments(name: &str) -> Option<(usize, usize)> {
    Some(match name {
        "lower" | "upper" | "isdigit" | "isalpha" | "isalnum" | "isupper" | "islower" | "isspace" | "capitalize" | "title" | "splitlines" => (0, 0),
        "keys" | "values" | "items" | "reverse" | "copy" | "clear" => (0, 0),
        "strip" | "lstrip" | "rstrip" => (0, 1),
        "startswith" | "endswith" | "join" | "find" | "rfind" | "index" | "count" | "zfill" | "removeprefix" | "removesuffix" => (1, 1),
        "append" | "extend" | "remove" | "update" => (1, 1),
        "split" | "rsplit" | "pop" => (0, 2),
        "replace" => (2, 3),
        "insert" => (2, 2),
        "get" | "setdefault" => (1, 2),
        // key and reverse, filled in by the front end
        "sort" => (2, 2),
        _ => return None,
    })
}

pub const METHODS: &[&str] = &[
    // str
    "lower", "upper", "strip", "lstrip", "rstrip", "startswith", "endswith", "split", "rsplit", "join", "replace", "find", "rfind", "index", "count",
    "isdigit", "isalpha", "isalnum", "isupper", "islower", "isspace", "capitalize", "title", "zfill", "removeprefix", "removesuffix", "splitlines",
    // list
    "append", "extend", "insert", "pop", "remove", "reverse", "sort", "copy", "clear",
    // dict
    "get", "keys", "values", "items", "setdefault", "update",
];

fn str_arg<'a>(v: &'a Value, method: &str) -> JsResult<&'a str> {
    match v {
        Value::Str(s) => Ok(s),
        other => type_error(format!("{method}() argument must be str, not {}", type_name(other))),
    }
}

fn strip_set(args: &[Value], method: &str) -> JsResult<Option<Vec<char>>> {
    match args.first() {
        None => Ok(None),
        Some(v) if is_none(v) => Ok(None),
        Some(v) => Ok(Some(str_arg(v, method)?.chars().collect())),
    }
}

fn affix(s: &str, arg: &Value, method: &str, test: impl Fn(&str, &str) -> bool) -> JsResult<bool> {
    match arg {
        Value::Str(p) => Ok(test(s, p)),
        Value::Array(options) => {
            for o in options.borrow().iter() {
                if test(s, str_arg(o, method)?) {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        other => type_error(format!("{method} first arg must be str or a tuple of str, not {}", type_name(other))),
    }
}

fn char_index(s: &str, byte: usize) -> f64 {
    s[..byte].chars().count() as f64
}

fn string_method(s: &Rc<str>, name: &str, args: &[Value]) -> JsResult<Value> {
    let n_args = |min: usize, max: usize| -> JsResult<()> {
        if (min..=max).contains(&args.len()) { Ok(()) } else { type_error(format!("{name}() takes {min} to {max} arguments ({} given)", args.len())) }
    };
    let all = |test: fn(char) -> bool| Value::Bool(!s.is_empty() && s.chars().all(test));
    Ok(match name {
        "lower" => Value::str(&s.to_lowercase()),
        "upper" => Value::str(&s.to_uppercase()),
        "strip" | "lstrip" | "rstrip" => {
            n_args(0, 1)?;
            let set = strip_set(args, name)?;
            let drop = |c: char| match &set {
                Some(cs) => cs.contains(&c),
                None => is_space(c),
            };
            Value::str(match name {
                "strip" => s.trim_matches(drop),
                "lstrip" => s.trim_start_matches(drop),
                _ => s.trim_end_matches(drop),
            })
        }
        "startswith" => {
            n_args(1, 1)?;
            Value::Bool(affix(s, &args[0], name, |s, p| s.starts_with(p))?)
        }
        "endswith" => {
            n_args(1, 1)?;
            Value::Bool(affix(s, &args[0], name, |s, p| s.ends_with(p))?)
        }
        "split" | "rsplit" => {
            n_args(0, 2)?;
            // A negative limit means no limit.
            let limit = match args.get(1) {
                Some(v) => Some(int_arg(v, name)?).filter(|n| *n >= 0.0).map(|n| n as usize),
                None => None,
            };
            let parts: Vec<String> = match args.first().filter(|v| !is_none(v)) {
                // Runs of whitespace separate; leading and trailing ones are dropped.
                None if name == "split" => {
                    let mut rest = s.trim_start_matches(is_space);
                    let mut out = Vec::new();
                    while !rest.is_empty() {
                        if limit.is_some_and(|l| out.len() >= l) {
                            out.push(rest.to_string());
                            break;
                        }
                        let end = rest.find(is_space).unwrap_or(rest.len());
                        out.push(rest[..end].to_string());
                        if out.len() as f64 > MAX_LIST {
                            return memory_error("list");
                        }
                        rest = rest[end..].trim_start_matches(is_space);
                    }
                    out
                }
                None => {
                    let mut rest = s.trim_end_matches(is_space);
                    let mut out = Vec::new();
                    while !rest.is_empty() {
                        if limit.is_some_and(|l| out.len() >= l) {
                            out.push(rest.to_string());
                            break;
                        }
                        let start = rest.char_indices().rev().find(|(_, c)| is_space(*c)).map_or(0, |(i, c)| i + c.len_utf8());
                        out.push(rest[start..].to_string());
                        if out.len() as f64 > MAX_LIST {
                            return memory_error("list");
                        }
                        rest = rest[..start].trim_end_matches(is_space);
                    }
                    out.reverse();
                    out
                }
                Some(sep) => {
                    let sep = str_arg(sep, name)?;
                    if sep.is_empty() {
                        return err("ValueError: empty separator");
                    }
                    if limit.is_none() && s.len() as f64 > MAX_LIST && s.matches(sep).count() as f64 >= MAX_LIST {
                        return memory_error("list");
                    }
                    match (limit, name) {
                        (None, "split") => s.split(sep).map(String::from).collect(),
                        // From the right, so overlapping separators match as in Python.
                        (None, _) => {
                            let mut v: Vec<String> = s.rsplit(sep).map(String::from).collect();
                            v.reverse();
                            v
                        }
                        (Some(l), "split") => s.splitn(l + 1, sep).map(String::from).collect(),
                        (Some(l), _) => {
                            let mut v: Vec<String> = s.rsplitn(l + 1, sep).map(String::from).collect();
                            v.reverse();
                            v
                        }
                    }
                }
            };
            if parts.len() as f64 > MAX_LIST {
                return memory_error("list");
            }
            Value::array(parts.iter().map(|p| Value::str(p)).collect())
        }
        "splitlines" => {
            n_args(0, 0)?;
            // Python's line boundaries; \r\n counts as one.
            let boundary = |c: char| matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}');
            let mut lines = Vec::new();
            let mut line = String::new();
            let mut ended = true;
            let mut cs = s.chars().peekable();
            while let Some(c) = cs.next() {
                if boundary(c) {
                    if c == '\r' && cs.peek() == Some(&'\n') {
                        cs.next();
                    }
                    lines.push(Value::str(&line));
                    if lines.len() as f64 > MAX_LIST {
                        return memory_error("list");
                    }
                    line.clear();
                    ended = true;
                } else {
                    line.push(c);
                    ended = false;
                }
            }
            if !ended {
                lines.push(Value::str(&line));
            }
            Value::array(lines)
        }
        "join" => {
            n_args(1, 1)?;
            let items = iterate(&args[0])?;
            let mut out = String::new();
            for (i, item) in items.iter().enumerate() {
                let Value::Str(piece) = item else {
                    return type_error(format!("sequence item {i}: expected str instance, {} found", type_name(item)));
                };
                if i > 0 {
                    out.push_str(s);
                }
                out.push_str(piece);
                if out.len() as f64 > MAX_STR {
                    return memory_error("string");
                }
            }
            Value::str(&out)
        }
        "replace" => {
            n_args(2, 3)?;
            let (old, new) = (str_arg(&args[0], name)?, str_arg(&args[1], name)?);
            let limit = match args.get(2) {
                Some(count) => Some(int_arg(count, name)?).filter(|c| *c >= 0.0).map(|c| c as usize),
                None => None,
            };
            let matches = if old.is_empty() { s.chars().count() + 1 } else { s.matches(old).count() };
            let replaced = limit.map_or(matches, |l| l.min(matches));
            if (s.len() + replaced * new.len()) as f64 > MAX_STR {
                return memory_error("string");
            }
            Value::str(&match limit {
                Some(l) => s.replacen(old, new, l),
                None => s.replace(old, new),
            })
        }
        "find" | "rfind" | "index" => {
            n_args(1, 1)?;
            let needle = str_arg(&args[0], name)?;
            let at = if name == "rfind" { s.rfind(needle) } else { s.find(needle) };
            match at {
                Some(byte) => Value::Num(char_index(s, byte)),
                None if name == "index" => return err("ValueError: substring not found"),
                None => Value::Num(-1.0),
            }
        }
        "count" => {
            n_args(1, 1)?;
            let needle = str_arg(&args[0], name)?;
            Value::Num(if needle.is_empty() { s.chars().count() + 1 } else { s.matches(needle).count() } as f64)
        }
        "isdigit" => all(|c| c.is_ascii_digit()),
        "isalpha" => all(char::is_alphabetic),
        "isalnum" => all(char::is_alphanumeric),
        "isspace" => all(is_space),
        "isupper" => Value::Bool(s.chars().any(char::is_uppercase) && !s.chars().any(char::is_lowercase)),
        "islower" => Value::Bool(s.chars().any(char::is_lowercase) && !s.chars().any(char::is_uppercase)),
        "capitalize" => {
            let mut cs = s.chars();
            Value::str(&match cs.next() {
                Some(first) => first.to_uppercase().chain(cs.flat_map(char::to_lowercase)).collect::<String>(),
                None => String::new(),
            })
        }
        "title" => {
            let mut out = String::new();
            let mut start = true;
            for c in s.chars() {
                if c.is_alphabetic() {
                    if start { out.extend(c.to_uppercase()) } else { out.extend(c.to_lowercase()) }
                    start = false;
                } else {
                    out.push(c);
                    start = true;
                }
            }
            Value::str(&out)
        }
        "zfill" => {
            n_args(1, 1)?;
            let width = int_arg(&args[0], name)?.max(0.0);
            if width > MAX_STR {
                return memory_error("string");
            }
            let width = width as usize;
            let len = s.chars().count();
            if len >= width {
                Value::Str(s.clone())
            } else {
                let (sign, digits) = match s.strip_prefix(['+', '-']) {
                    Some(rest) => (&s[..1], rest),
                    None => ("", &**s),
                };
                Value::str(&format!("{sign}{}{digits}", "0".repeat(width - len)))
            }
        }
        "removeprefix" => {
            n_args(1, 1)?;
            Value::str(s.strip_prefix(str_arg(&args[0], name)?).unwrap_or(s))
        }
        "removesuffix" => {
            n_args(1, 1)?;
            Value::str(s.strip_suffix(str_arg(&args[0], name)?).unwrap_or(s))
        }
        _ => return err(format!("AttributeError: 'str' object has no attribute '{name}'")),
    })
}

fn list_method(engine: &mut Engine, list: &ArrayRef, name: &str, args: &[Value], host: &mut dyn Host) -> JsResult<Value> {
    let n_args = |min: usize, max: usize| -> JsResult<()> {
        if (min..=max).contains(&args.len()) { Ok(()) } else { type_error(format!("{name}() takes {min} to {max} arguments ({} given)", args.len())) }
    };
    Ok(match name {
        "append" => {
            n_args(1, 1)?;
            if list.borrow().len() as f64 >= MAX_LIST {
                return memory_error("list");
            }
            list.borrow_mut().push(args[0].clone());
            Value::Null
        }
        "extend" => {
            n_args(1, 1)?;
            let extra = iterate(&args[0])?;
            if (list.borrow().len() + extra.len()) as f64 > MAX_LIST {
                return memory_error("list");
            }
            list.borrow_mut().extend(extra);
            Value::Null
        }
        "insert" => {
            n_args(2, 2)?;
            let len = list.borrow().len() as f64;
            let at = int_arg(&args[0], name)?;
            let at = if at < 0.0 { (at + len).max(0.0) } else { at.min(len) };
            if len >= MAX_LIST {
                return memory_error("list");
            }
            list.borrow_mut().insert(at as usize, args[1].clone());
            Value::Null
        }
        "pop" => {
            n_args(0, 1)?;
            let len = list.borrow().len();
            if len == 0 {
                return err("IndexError: pop from empty list");
            }
            let at = match args.first() {
                Some(i) => position(i, len, "pop").map_err(|e| if e.msg.starts_with("IndexError") { JsError::new("IndexError: pop index out of range") } else { e })?,
                None => len - 1,
            };
            list.borrow_mut().remove(at)
        }
        "remove" | "index" => {
            n_args(1, 1)?;
            let mut found = None;
            for (i, v) in list.borrow().iter().enumerate() {
                if eq_checked(v, &args[0])? {
                    found = Some(i);
                    break;
                }
            }
            match (found, name) {
                (Some(i), "remove") => {
                    list.borrow_mut().remove(i);
                    Value::Null
                }
                (Some(i), _) => Value::Num(i as f64),
                (None, "remove") => return err("ValueError: list.remove(x): x not in list"),
                (None, _) => return err(format!("ValueError: {} is not in list", py_repr(&args[0]))),
            }
        }
        "count" => {
            n_args(1, 1)?;
            let mut count = 0usize;
            for v in list.borrow().iter() {
                count += usize::from(eq_checked(v, &args[0])?);
            }
            Value::Num(count as f64)
        }
        "reverse" => {
            n_args(0, 0)?;
            list.borrow_mut().reverse();
            Value::Null
        }
        "sort" => {
            // The front end passes (key or None, reverse).
            let items = list.borrow().clone();
            let none = Value::Null;
            let sorted = sort_values(engine, items, args.first().unwrap_or(&none), args.get(1).is_some_and(truthy), host)?;
            *list.borrow_mut() = sorted;
            Value::Null
        }
        "copy" => {
            n_args(0, 0)?;
            Value::array(list.borrow().clone())
        }
        "clear" => {
            n_args(0, 0)?;
            list.borrow_mut().clear();
            Value::Null
        }
        _ => return err(format!("AttributeError: 'list' object has no attribute '{name}'")),
    })
}

fn dict_method(dict: &ObjectRef, name: &str, args: &[Value]) -> JsResult<Value> {
    let n_args = |min: usize, max: usize| -> JsResult<()> {
        if (min..=max).contains(&args.len()) { Ok(()) } else { type_error(format!("{name}() takes {min} to {max} arguments ({} given)", args.len())) }
    };
    let key = |v: &Value| -> JsResult<Rc<str>> {
        match v {
            Value::Str(k) => Ok(k.clone()),
            other => type_error(format!("dictionary keys must be strings here, not {}", type_name(other))),
        }
    };
    let lookup = |k: &Rc<str>| dict.borrow().iter().find(|(name, _)| name == k).map(|(_, v)| v.clone());
    Ok(match name {
        "get" => {
            n_args(1, 2)?;
            match &args[0] {
                Value::Str(k) => lookup(k).unwrap_or_else(|| args.get(1).cloned().unwrap_or(Value::Null)),
                _ => args.get(1).cloned().unwrap_or(Value::Null),
            }
        }
        "keys" => {
            n_args(0, 0)?;
            Value::array(dict.borrow().iter().map(|(k, _)| Value::Str(k.clone())).collect())
        }
        "values" => {
            n_args(0, 0)?;
            Value::array(dict.borrow().iter().map(|(_, v)| v.clone()).collect())
        }
        "items" => {
            n_args(0, 0)?;
            Value::array(dict.borrow().iter().map(|(k, v)| Value::array(vec![Value::Str(k.clone()), v.clone()])).collect())
        }
        "pop" => {
            n_args(1, 2)?;
            let k = key(&args[0])?;
            let found = dict.borrow().iter().position(|(name, _)| *name == k);
            match (found, args.get(1)) {
                (Some(i), _) => dict.borrow_mut().remove(i).1,
                (None, Some(default)) => default.clone(),
                (None, None) => return err(format!("KeyError: {}", repr_str(&k))),
            }
        }
        "setdefault" => {
            n_args(1, 2)?;
            let k = key(&args[0])?;
            match lookup(&k) {
                Some(v) => v,
                None => {
                    let v = args.get(1).cloned().unwrap_or(Value::Null);
                    set_index(&Value::Object(dict.clone()), &Value::Str(k), v.clone())?;
                    v
                }
            }
        }
        "update" => {
            n_args(1, 1)?;
            let Value::Object(other) = &args[0] else {
                return type_error(format!("update() needs a dictionary, not {}", type_name(&args[0])));
            };
            let entries = other.borrow().clone();
            for (k, v) in entries {
                set_index(&Value::Object(dict.clone()), &Value::Str(k), v)?;
            }
            Value::Null
        }
        "copy" => {
            n_args(0, 0)?;
            Value::Object(Rc::new(std::cell::RefCell::new(dict.borrow().clone())))
        }
        "clear" => {
            n_args(0, 0)?;
            dict.borrow_mut().clear();
            Value::Null
        }
        _ => return err(format!("AttributeError: 'dict' object has no attribute '{name}'")),
    })
}

pub fn method(engine: &mut Engine, obj: &Value, name: &str, args: &[Value], host: &mut dyn Host) -> JsResult<Value> {
    match obj {
        Value::Str(s) => string_method(s, name, args),
        Value::Array(a) => list_method(engine, a, name, args, host),
        Value::Object(o) => dict_method(o, name, args),
        other => err(format!("AttributeError: '{}' object has no attribute '{name}'", type_name(other))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floor_division_and_modulo_follow_the_divisor() {
        assert_eq!(divmod(7.0, 2.0), (3.0, 1.0));
        assert_eq!(divmod(-7.0, 2.0), (-4.0, 1.0));
        assert_eq!(divmod(7.0, -2.0), (-4.0, -1.0));
        assert_eq!(divmod(-7.0, -2.0), (3.0, -1.0));
        assert_eq!(divmod(7.5, 2.0), (3.0, 1.5));
        assert_eq!(divmod(6.0, 3.0).0, 2.0);
    }

    #[test]
    fn numbers_print_as_python_prints_them() {
        assert_eq!(fmt_num(3.0), "3");
        assert_eq!(fmt_num(-0.5), "-0.5");
        assert_eq!(fmt_num(0.1 + 0.2), "0.30000000000000004");
        assert_eq!(fmt_num(1e-7), "1e-07");
        assert_eq!(fmt_num(1.5e-5), "1.5e-05");
        assert_eq!(fmt_num(0.0001), "0.0001");
        assert_eq!(fmt_num(1e16), "1e+16");
        assert_eq!(fmt_num(1.5e300), "1.5e+300");
        assert_eq!(fmt_num(f64::NAN), "nan");
        assert_eq!(fmt_num(f64::NEG_INFINITY), "-inf");
    }

    #[test]
    fn rounding_is_half_to_even_on_the_exact_value() {
        assert_eq!(round(0.5, 0.0), 0.0);
        assert_eq!(round(1.5, 0.0), 2.0);
        assert_eq!(round(2.5, 0.0), 2.0);
        assert_eq!(round(-2.5, 0.0), -2.0);
        // 2.675 is stored slightly below 2.675.
        assert_eq!(round(2.675, 2.0), 2.67);
        assert_eq!(round(1234.0, -2.0), 1200.0);
        assert_eq!(round(1250.0, -2.0), 1200.0);
        assert_eq!(round(1350.0, -2.0), 1400.0);
    }

    #[test]
    fn format_specifications() {
        let f = |v: Value, spec: &str| format_spec(&v, spec).unwrap();
        assert_eq!(f(Value::Num(1.23456), ".2f"), "1.23");
        assert_eq!(f(Value::Num(0.25), ".1%"), "25.0%");
        assert_eq!(f(Value::Num(1234567.0), ","), "1,234,567");
        assert_eq!(f(Value::Num(42.0), "5d"), "   42");
        assert_eq!(f(Value::Num(42.0), "05d"), "00042");
        assert_eq!(f(Value::Num(-1.5), "+.1f"), "-1.5");
        assert_eq!(f(Value::Num(1.5), "+.1f"), "+1.5");
        assert_eq!(f(Value::str("ab"), ">4"), "  ab");
        assert_eq!(f(Value::str("ab"), "*^6"), "**ab**");
        assert_eq!(f(Value::Num(12345.678), ".2e"), "1.23e+04");
        assert!(format_spec(&Value::Num(1.0), "x").is_err());
    }
}
