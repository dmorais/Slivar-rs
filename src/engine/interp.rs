//! Tree-walking evaluator for the IR.

use super::ir::*;
use super::value::*;
use std::cell::RefCell;
use std::rc::Rc;

/// Host objects are resolved through this trait. `get` on a strict object
/// returns an error for an unknown attribute, as upstream slivar does.
pub trait Host {
    fn get(&mut self, obj: HostObj, name: &str) -> JsResult<Value>;
    fn has(&mut self, obj: HostObj, name: &str) -> bool;
    fn debug(&mut self, message: &str);
}

enum Flow {
    Normal,
    Return(Value),
    Break,
    Continue,
}

/// Nested call limit. The binary runs evaluation on a thread with a large
/// stack (see main.rs) so this limit is reached long before the stack ends.
const MAX_DEPTH: usize = 100;

pub struct Engine {
    pub globals: Globals,
    values: Vec<Option<Value>>,
    depth: usize,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    pub fn new() -> Self {
        let mut e = Engine { globals: Globals::default(), values: Vec::new(), depth: 0 };
        for (name, native) in [
            ("debug", Native::Debug),
            ("parseFloat", Native::ParseFloat),
            ("parseInt", Native::ParseInt),
            ("isNaN", Native::IsNaN),
            ("Number", Native::Number),
            ("String", Native::String),
        ] {
            e.set_global_by_name(name, Value::Native(native));
        }
        e.set_global_by_name("Math", Value::Host(HostObj::Math));
        e
    }

    pub fn global_slot(&mut self, name: &str) -> u32 {
        self.globals.slot(name)
    }

    pub fn set_global(&mut self, slot: u32, value: Value) {
        let i = slot as usize;
        if self.values.len() <= i {
            self.values.resize(i + 1, None);
        }
        self.values[i] = Some(value);
    }

    pub fn set_global_by_name(&mut self, name: &str, value: Value) {
        let slot = self.global_slot(name);
        self.set_global(slot, value);
    }

    /// Parse JavaScript source into a program bound to this engine's globals.
    pub fn compile_js(&mut self, source: &str) -> Result<Program, String> {
        super::js::parse_program(source, &mut self.globals)
    }

    /// Run a program and return its completion value: the value of the last
    /// top-level expression statement, as JavaScript defines it.
    pub fn run(&mut self, program: &Program, host: &mut dyn Host) -> JsResult<Value> {
        self.depth = 0;
        let mut last = Value::Undefined;
        for stmt in &program.body {
            match stmt {
                Stmt::Expr(e) => last = self.eval(e, None, host)?,
                other => {
                    if let Flow::Return(v) = self.exec(other, None, host)? {
                        return Ok(v);
                    }
                }
            }
        }
        Ok(last)
    }

    /// Upstream treats an expression as passing only when it evaluates to the
    /// boolean `true`; a truthy number or string does not pass.
    pub fn check(&mut self, program: &Program, host: &mut dyn Host) -> JsResult<bool> {
        Ok(matches!(self.run(program, host)?, Value::Bool(true)))
    }

    fn read_var(&self, var: VarRef, env: Option<&Rc<Env>>) -> JsResult<Value> {
        match var {
            VarRef::Global(slot) => match self.values.get(slot as usize) {
                Some(Some(v)) => Ok(v.clone()),
                _ => err(format!("ReferenceError: identifier '{}' undefined", self.globals.name(slot))),
            },
            VarRef::Local { depth, slot } => {
                let mut e = env.expect("local variable outside a function");
                for _ in 0..depth {
                    e = e.parent.as_ref().expect("scope depth");
                }
                Ok(e.slots.borrow()[slot as usize].clone())
            }
        }
    }

    fn write_var(&mut self, var: VarRef, env: Option<&Rc<Env>>, value: Value) {
        match var {
            VarRef::Global(slot) => self.set_global(slot, value),
            VarRef::Local { depth, slot } => {
                let mut e = env.expect("local variable outside a function");
                for _ in 0..depth {
                    e = e.parent.as_ref().expect("scope depth");
                }
                e.slots.borrow_mut()[slot as usize] = value;
            }
        }
    }

    fn exec_block(&mut self, stmts: &[Stmt], env: Option<&Rc<Env>>, host: &mut dyn Host) -> JsResult<Flow> {
        for s in stmts {
            match self.exec(s, env, host)? {
                Flow::Normal => {}
                other => return Ok(other),
            }
        }
        Ok(Flow::Normal)
    }

    fn exec(&mut self, stmt: &Stmt, env: Option<&Rc<Env>>, host: &mut dyn Host) -> JsResult<Flow> {
        match stmt {
            Stmt::Expr(e) => {
                self.eval(e, env, host)?;
                Ok(Flow::Normal)
            }
            Stmt::If(test, then, otherwise) => {
                if self.eval(test, env, host)?.truthy() {
                    self.exec_block(then, env, host)
                } else {
                    self.exec_block(otherwise, env, host)
                }
            }
            Stmt::For { init, test, update, body } => {
                self.exec_block(init, env, host)?;
                loop {
                    if let Some(t) = test {
                        if !self.eval(t, env, host)?.truthy() {
                            break;
                        }
                    }
                    match self.exec_block(body, env, host)? {
                        Flow::Break => break,
                        Flow::Return(v) => return Ok(Flow::Return(v)),
                        Flow::Normal | Flow::Continue => {}
                    }
                    if let Some(u) = update {
                        self.eval(u, env, host)?;
                    }
                }
                Ok(Flow::Normal)
            }
            Stmt::ForOf { var, iter, body } => {
                let items = match self.eval(iter, env, host)? {
                    Value::Array(a) => a.borrow().clone(),
                    Value::Str(s) => s.chars().map(|c| Value::str(&c.to_string())).collect(),
                    other => return err(format!("TypeError: {} is not iterable", other.to_js_string())),
                };
                for item in items {
                    self.write_var(*var, env, item);
                    match self.exec_block(body, env, host)? {
                        Flow::Break => break,
                        Flow::Return(v) => return Ok(Flow::Return(v)),
                        Flow::Normal | Flow::Continue => {}
                    }
                }
                Ok(Flow::Normal)
            }
            Stmt::While(test, body) => {
                while self.eval(test, env, host)?.truthy() {
                    match self.exec_block(body, env, host)? {
                        Flow::Break => break,
                        Flow::Return(v) => return Ok(Flow::Return(v)),
                        Flow::Normal | Flow::Continue => {}
                    }
                }
                Ok(Flow::Normal)
            }
            Stmt::Return(e) => {
                let v = match e {
                    Some(e) => self.eval(e, env, host)?,
                    None => Value::Undefined,
                };
                Ok(Flow::Return(v))
            }
            Stmt::Break => Ok(Flow::Break),
            Stmt::Continue => Ok(Flow::Continue),
            Stmt::Throw(e) => {
                let v = self.eval(e, env, host)?;
                err(v.to_js_string())
            }
        }
    }

    pub fn call(&mut self, callee: &Value, args: Vec<Value>, host: &mut dyn Host) -> JsResult<Value> {
        match callee {
            Value::Closure(c) => {
                if self.depth >= MAX_DEPTH {
                    return err("RangeError: call stack too deep");
                }
                let mut slots = args;
                slots.truncate(c.def.n_params);
                slots.resize(c.def.n_slots, Value::Undefined);
                let env = Rc::new(Env { slots: RefCell::new(slots), parent: c.env.clone() });
                self.depth += 1;
                let flow = self.exec_block(&c.def.body, Some(&env), host);
                self.depth -= 1;
                match flow? {
                    Flow::Return(v) => Ok(v),
                    _ => Ok(Value::Undefined),
                }
            }
            Value::Native(n) => self.call_native(*n, &args, host),
            other => err(format!("TypeError: {} not callable", other.to_js_string())),
        }
    }

    fn call_native(&mut self, native: Native, args: &[Value], host: &mut dyn Host) -> JsResult<Value> {
        let first = args.first().cloned().unwrap_or(Value::Undefined);
        Ok(match native {
            Native::Debug => {
                let parts: Vec<String> = args.iter().map(Value::to_js_string).collect();
                host.debug(&parts.join(", "));
                Value::Undefined
            }
            Native::ParseFloat => Value::Num(parse_float_prefix(&first.to_js_string())),
            Native::ParseInt => {
                let n = parse_float_prefix(&first.to_js_string());
                Value::Num(if n.is_finite() { n.trunc() } else { f64::NAN })
            }
            Native::IsNaN => Value::Bool(first.to_number().is_nan()),
            Native::Number => Value::Num(if args.is_empty() { 0.0 } else { first.to_number() }),
            Native::String => Value::str(&if args.is_empty() { String::new() } else { first.to_js_string() }),
        })
    }

    fn get_member(&mut self, obj: &Value, name: &str, host: &mut dyn Host) -> JsResult<Value> {
        match obj {
            Value::Host(h) => host.get(*h, name),
            Value::Object(o) => Ok(o
                .borrow()
                .iter()
                .find(|(k, _)| &**k == name)
                .map(|(_, v)| v.clone())
                .unwrap_or(Value::Undefined)),
            Value::Array(a) => Ok(match name {
                "length" => Value::Num(a.borrow().len() as f64),
                _ => match name.parse::<usize>() {
                    Ok(i) => a.borrow().get(i).cloned().unwrap_or(Value::Undefined),
                    Err(_) => Value::Undefined,
                },
            }),
            Value::Str(s) => Ok(match name {
                "length" => Value::Num(s.encode_utf16().count() as f64),
                _ => match name.parse::<usize>() {
                    Ok(i) => s.chars().nth(i).map(|c| Value::str(&c.to_string())).unwrap_or(Value::Undefined),
                    Err(_) => Value::Undefined,
                },
            }),
            Value::Undefined | Value::Null => err(format!(
                "TypeError: cannot read property '{name}' of {}",
                obj.to_js_string()
            )),
            _ => Ok(Value::Undefined),
        }
    }

    fn get_index(&mut self, obj: &Value, key: &Value, host: &mut dyn Host) -> JsResult<Value> {
        if let (Value::Array(a), Value::Num(n)) = (obj, key) {
            if *n >= 0.0 && n.fract() == 0.0 {
                return Ok(a.borrow().get(*n as usize).cloned().unwrap_or(Value::Undefined));
            }
            return Ok(Value::Undefined);
        }
        self.get_member(obj, &key.to_js_string(), host)
    }

    fn set_member(&mut self, obj: &Value, name: &str, value: Value) -> JsResult<()> {
        match obj {
            Value::Object(o) => {
                let mut props = o.borrow_mut();
                match props.iter_mut().find(|(k, _)| &**k == name) {
                    Some((_, v)) => *v = value,
                    None => props.push((Rc::from(name), value)),
                }
                Ok(())
            }
            Value::Array(a) => match name.parse::<usize>() {
                Ok(i) => {
                    let mut items = a.borrow_mut();
                    if items.len() <= i {
                        items.resize(i + 1, Value::Undefined);
                    }
                    items[i] = value;
                    Ok(())
                }
                Err(_) => err(format!("TypeError: cannot set property '{name}' on an array")),
            },
            Value::Host(_) => err(format!("TypeError: cannot assign to read-only attribute '{name}'")),
            other => err(format!("TypeError: cannot set property '{name}' of {}", other.to_js_string())),
        }
    }

    fn has_property(&mut self, obj: &Value, key: &Value, host: &mut dyn Host) -> JsResult<bool> {
        let name = key.to_js_string();
        match obj {
            Value::Host(h) => Ok(host.has(*h, &name)),
            Value::Object(o) => Ok(o.borrow().iter().any(|(k, _)| **k == *name)),
            Value::Array(a) => Ok(name == "length" || name.parse::<usize>().map(|i| i < a.borrow().len()).unwrap_or(false)),
            other => err(format!("TypeError: invalid 'in' operand {}", other.to_js_string())),
        }
    }

    fn read_target(&mut self, t: &Target, env: Option<&Rc<Env>>, host: &mut dyn Host) -> JsResult<Value> {
        match t {
            Target::Var(v) => self.read_var(*v, env),
            Target::Member(o, name) => {
                let obj = self.eval(o, env, host)?;
                self.get_member(&obj, name, host)
            }
            Target::Index(o, k) => {
                let obj = self.eval(o, env, host)?;
                let key = self.eval(k, env, host)?;
                self.get_index(&obj, &key, host)
            }
        }
    }

    fn write_target(&mut self, t: &Target, env: Option<&Rc<Env>>, host: &mut dyn Host, value: Value) -> JsResult<()> {
        match t {
            Target::Var(v) => {
                self.write_var(*v, env, value);
                Ok(())
            }
            Target::Member(o, name) => {
                let obj = self.eval(o, env, host)?;
                self.set_member(&obj, name, value)
            }
            Target::Index(o, k) => {
                let obj = self.eval(o, env, host)?;
                let key = self.eval(k, env, host)?.to_js_string();
                self.set_member(&obj, &key, value)
            }
        }
    }

    fn eval_args(&mut self, args: &[Expr], env: Option<&Rc<Env>>, host: &mut dyn Host) -> JsResult<Vec<Value>> {
        args.iter().map(|a| self.eval(a, env, host)).collect()
    }

    pub fn eval(&mut self, e: &Expr, env: Option<&Rc<Env>>, host: &mut dyn Host) -> JsResult<Value> {
        Ok(match e {
            Expr::Undefined => Value::Undefined,
            Expr::Null => Value::Null,
            Expr::Bool(b) => Value::Bool(*b),
            Expr::Num(n) => Value::Num(*n),
            Expr::Str(s) => Value::Str(s.clone()),
            Expr::Regex(r) => Value::Regex(r.clone()),
            Expr::Var(v) => self.read_var(*v, env)?,
            Expr::Array(items) => Value::array(self.eval_args(items, env, host)?),
            Expr::Object(props) => {
                let mut out = Vec::with_capacity(props.len());
                for (k, v) in props {
                    out.push((k.clone(), self.eval(v, env, host)?));
                }
                Value::Object(Rc::new(RefCell::new(out)))
            }
            Expr::Member(o, name) => {
                let obj = self.eval(o, env, host)?;
                self.get_member(&obj, name, host)?
            }
            Expr::Index(o, k) => {
                let obj = self.eval(o, env, host)?;
                let key = self.eval(k, env, host)?;
                self.get_index(&obj, &key, host)?
            }
            Expr::Call(callee, args) => {
                let f = self.eval(callee, env, host)?;
                let args = self.eval_args(args, env, host)?;
                self.call(&f, args, host)?
            }
            Expr::MethodCall(o, name, args) => {
                let obj = self.eval(o, env, host)?;
                let args = self.eval_args(args, env, host)?;
                self.call_method(&obj, name, args, host)?
            }
            Expr::Unary(op, x) => {
                // `typeof missingGlobal` must not throw.
                if let (UnOp::Typeof, Expr::Var(v)) = (op, &**x) {
                    return Ok(Value::str(self.read_var(*v, env).map(|v| v.type_of()).unwrap_or("undefined")));
                }
                let v = self.eval(x, env, host)?;
                match op {
                    UnOp::Not => Value::Bool(!v.truthy()),
                    UnOp::Neg => Value::Num(-v.to_number()),
                    UnOp::Plus => Value::Num(v.to_number()),
                    UnOp::Typeof => Value::str(v.type_of()),
                }
            }
            Expr::Binary(op, a, b) => {
                let l = self.eval(a, env, host)?;
                let r = self.eval(b, env, host)?;
                self.binary(*op, &l, &r, host)?
            }
            Expr::And(a, b) => {
                let l = self.eval(a, env, host)?;
                if l.truthy() { self.eval(b, env, host)? } else { l }
            }
            Expr::Or(a, b) => {
                let l = self.eval(a, env, host)?;
                if l.truthy() { l } else { self.eval(b, env, host)? }
            }
            Expr::Cond(t, a, b) => {
                if self.eval(t, env, host)?.truthy() { self.eval(a, env, host)? } else { self.eval(b, env, host)? }
            }
            Expr::Assign(target, op, value) => {
                let v = match op {
                    None => self.eval(value, env, host)?,
                    Some(op) => {
                        let current = self.read_target(target, env, host)?;
                        let rhs = self.eval(value, env, host)?;
                        self.binary(*op, &current, &rhs, host)?
                    }
                };
                self.write_target(target, env, host, v.clone())?;
                v
            }
            Expr::Update(target, delta, prefix) => {
                let old = self.read_target(target, env, host)?.to_number();
                let new = old + delta;
                self.write_target(target, env, host, Value::Num(new))?;
                Value::Num(if *prefix { new } else { old })
            }
            Expr::Function(def) => Value::Closure(Rc::new(Closure { def: def.clone(), env: env.cloned() })),
            Expr::Seq(items) => {
                let mut last = Value::Undefined;
                for i in items {
                    last = self.eval(i, env, host)?;
                }
                last
            }
        })
    }

    fn binary(&mut self, op: BinOp, l: &Value, r: &Value, host: &mut dyn Host) -> JsResult<Value> {
        Ok(match op {
            BinOp::Add => {
                // String concatenation when either side is (or converts to) a string.
                let stringy = |v: &Value| matches!(v, Value::Str(_) | Value::Array(_) | Value::Object(_) | Value::Host(_));
                if stringy(l) || stringy(r) {
                    Value::str(&(l.to_js_string() + &r.to_js_string()))
                } else {
                    Value::Num(l.to_number() + r.to_number())
                }
            }
            BinOp::Sub => Value::Num(l.to_number() - r.to_number()),
            BinOp::Mul => Value::Num(l.to_number() * r.to_number()),
            BinOp::Div => Value::Num(l.to_number() / r.to_number()),
            BinOp::Rem => Value::Num(l.to_number() % r.to_number()),
            BinOp::Pow => Value::Num(l.to_number().powf(r.to_number())),
            BinOp::Eq => Value::Bool(l.loose_equals(r)),
            BinOp::Ne => Value::Bool(!l.loose_equals(r)),
            BinOp::StrictEq => Value::Bool(l.strict_equals(r)),
            BinOp::StrictNe => Value::Bool(!l.strict_equals(r)),
            BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                let result = if let (Value::Str(a), Value::Str(b)) = (l, r) {
                    // JavaScript compares strings by UTF-16 code unit.
                    let ord = a.encode_utf16().cmp(b.encode_utf16());
                    match op {
                        BinOp::Lt => ord.is_lt(),
                        BinOp::Le => ord.is_le(),
                        BinOp::Gt => ord.is_gt(),
                        _ => ord.is_ge(),
                    }
                } else {
                    // Any comparison involving NaN (including undefined) is false.
                    let (a, b) = (l.to_number(), r.to_number());
                    match op {
                        BinOp::Lt => a < b,
                        BinOp::Le => a <= b,
                        BinOp::Gt => a > b,
                        _ => a >= b,
                    }
                };
                Value::Bool(result)
            }
            BinOp::In => Value::Bool(self.has_property(r, l, host)?),
        })
    }

    fn call_method(&mut self, obj: &Value, name: &str, args: Vec<Value>, host: &mut dyn Host) -> JsResult<Value> {
        let arg = |i: usize| args.get(i).cloned().unwrap_or(Value::Undefined);
        match obj {
            Value::Array(a) => {
                // Snapshot the items so callbacks may touch the array safely.
                let items: Vec<Value> = a.borrow().clone();
                let callback = arg(0);
                Ok(match name {
                    "every" | "some" | "filter" | "map" | "forEach" | "find" | "findIndex" => {
                        let mut kept = Vec::new();
                        let mut mapped = Vec::new();
                        for (i, item) in items.iter().enumerate() {
                            let r = self.call(&callback, vec![item.clone(), Value::Num(i as f64)], host)?;
                            match name {
                                "every" if !r.truthy() => return Ok(Value::Bool(false)),
                                "some" if r.truthy() => return Ok(Value::Bool(true)),
                                "find" if r.truthy() => return Ok(item.clone()),
                                "findIndex" if r.truthy() => return Ok(Value::Num(i as f64)),
                                "filter" if r.truthy() => kept.push(item.clone()),
                                "map" => mapped.push(r),
                                _ => {}
                            }
                        }
                        match name {
                            "every" => Value::Bool(true),
                            "some" => Value::Bool(false),
                            "filter" => Value::array(kept),
                            "map" => Value::array(mapped),
                            "findIndex" => Value::Num(-1.0),
                            _ => Value::Undefined,
                        }
                    }
                    "reduce" => {
                        let mut iter = items.into_iter().enumerate();
                        let mut acc = match args.get(1) {
                            Some(v) => v.clone(),
                            None => match iter.next() {
                                Some((_, v)) => v,
                                None => return err("TypeError: reduce of empty array with no initial value"),
                            },
                        };
                        for (i, item) in iter {
                            acc = self.call(&callback, vec![acc, item, Value::Num(i as f64)], host)?;
                        }
                        acc
                    }
                    "indexOf" => Value::Num(items.iter().position(|v| v.strict_equals(&callback)).map(|i| i as f64).unwrap_or(-1.0)),
                    "includes" => Value::Bool(items.iter().any(|v| v.strict_equals(&callback))),
                    "join" => {
                        let sep = if args.is_empty() { ",".to_string() } else { callback.to_js_string() };
                        Value::str(&items.iter().map(Value::to_js_string).collect::<Vec<_>>().join(&sep))
                    }
                    "slice" => {
                        let (s, e) = slice_bounds(items.len(), &arg(0), &arg(1));
                        Value::array(items[s..e].to_vec())
                    }
                    "concat" => {
                        let mut out = items;
                        for extra in &args {
                            match extra {
                                Value::Array(b) => out.extend(b.borrow().iter().cloned()),
                                other => out.push(other.clone()),
                            }
                        }
                        Value::array(out)
                    }
                    "push" => {
                        let mut target = a.borrow_mut();
                        target.extend(args.iter().cloned());
                        Value::Num(target.len() as f64)
                    }
                    _ => return err(format!("TypeError: array method '{name}' is not supported")),
                })
            }
            Value::Str(s) => {
                let needle = arg(0).to_js_string();
                Ok(match name {
                    "indexOf" => Value::Num(s.find(&needle).map(|b| s[..b].encode_utf16().count() as f64).unwrap_or(-1.0)),
                    "includes" => Value::Bool(s.contains(&needle)),
                    "startsWith" => Value::Bool(s.starts_with(&needle)),
                    "endsWith" => Value::Bool(s.ends_with(&needle)),
                    "toLowerCase" => Value::str(&s.to_lowercase()),
                    "toUpperCase" => Value::str(&s.to_uppercase()),
                    "trim" => Value::str(s.trim()),
                    "split" => match args.first() {
                        None | Some(Value::Undefined) => Value::array(vec![Value::Str(s.clone())]),
                        Some(Value::Regex(re)) => Value::array(re.split(s).map(Value::str).collect()),
                        Some(_) if needle.is_empty() => Value::array(s.chars().map(|c| Value::str(&c.to_string())).collect()),
                        Some(_) => Value::array(s.split(&*needle).map(Value::str).collect()),
                    },
                    "slice" | "substring" => {
                        let chars: Vec<char> = s.chars().collect();
                        let (st, en) = slice_bounds(chars.len(), &arg(0), &arg(1));
                        Value::str(&chars[st..en].iter().collect::<String>())
                    }
                    "charAt" => {
                        let i = arg(0).to_number();
                        let c = if i >= 0.0 { s.chars().nth(i as usize) } else { None };
                        Value::str(&c.map(|c| c.to_string()).unwrap_or_default())
                    }
                    "match" => match args.first() {
                        Some(Value::Regex(re)) => match re.captures(s) {
                            Some(caps) => Value::array(
                                caps.iter().map(|m| m.map(|m| Value::str(m.as_str())).unwrap_or(Value::Undefined)).collect(),
                            ),
                            None => Value::Null,
                        },
                        _ => return err("TypeError: String.match needs a regular expression literal"),
                    },
                    "replace" => match args.first() {
                        Some(Value::Regex(re)) => Value::str(&re.replace(s, regex::NoExpand(&arg(1).to_js_string()))),
                        _ => Value::str(&s.replacen(&needle, &arg(1).to_js_string(), 1)),
                    },
                    "toString" => Value::Str(s.clone()),
                    _ => return err(format!("TypeError: string method '{name}' is not supported")),
                })
            }
            Value::Regex(re) => match name {
                "test" => Ok(Value::Bool(re.is_match(&arg(0).to_js_string()))),
                _ => err(format!("TypeError: regular expression method '{name}' is not supported")),
            },
            Value::Num(n) => match name {
                "toFixed" => {
                    let digits = arg(0).to_number().max(0.0) as usize;
                    Ok(Value::str(&format!("{n:.digits$}")))
                }
                "toString" => Ok(Value::str(&number_to_string(*n))),
                _ => err(format!("TypeError: number method '{name}' is not supported")),
            },
            Value::Host(HostObj::Math) => {
                let x = arg(0).to_number();
                Ok(Value::Num(match name {
                    "abs" => x.abs(),
                    "floor" => x.floor(),
                    "ceil" => x.ceil(),
                    "round" => (x + 0.5).floor(),
                    "sqrt" => x.sqrt(),
                    "log" => x.ln(),
                    "log10" => x.log10(),
                    "log2" => x.log2(),
                    "exp" => x.exp(),
                    "pow" => x.powf(arg(1).to_number()),
                    "min" => args.iter().map(Value::to_number).fold(f64::INFINITY, |a, b| if a.is_nan() || b.is_nan() { f64::NAN } else { a.min(b) }),
                    "max" => args.iter().map(Value::to_number).fold(f64::NEG_INFINITY, |a, b| if a.is_nan() || b.is_nan() { f64::NAN } else { a.max(b) }),
                    _ => return err(format!("TypeError: Math.{name} is not supported")),
                }))
            }
            _ => {
                // A function stored as a property (user object or host attribute).
                let f = self.get_member(obj, name, host)?;
                if matches!(f, Value::Undefined) {
                    return err(format!("TypeError: undefined not callable (property '{name}')"));
                }
                self.call(&f, args, host)
            }
        }
    }
}

/// `parseFloat`: the longest numeric prefix, NaN if there is none.
fn parse_float_prefix(s: &str) -> f64 {
    let t = s.trim_start();
    let mut end = 0;
    let (mut seen_dot, mut seen_exp, mut seen_digit) = (false, false, false);
    let bytes = t.as_bytes();
    while end < bytes.len() {
        let c = bytes[end] as char;
        let ok = match c {
            '0'..='9' => {
                seen_digit = true;
                true
            }
            '+' | '-' => end == 0 || matches!(bytes[end - 1] as char, 'e' | 'E'),
            '.' if !seen_dot && !seen_exp => {
                seen_dot = true;
                true
            }
            'e' | 'E' if seen_digit && !seen_exp => {
                seen_exp = true;
                true
            }
            _ => false,
        };
        if !ok {
            break;
        }
        end += 1;
    }
    let mut candidate = &t[..end];
    // Drop a dangling exponent or sign, e.g. "1e" or "2e+".
    while !candidate.is_empty() && candidate.parse::<f64>().is_err() {
        candidate = &candidate[..candidate.len() - 1];
    }
    if !seen_digit || candidate.is_empty() {
        return f64::NAN;
    }
    candidate.parse().unwrap_or(f64::NAN)
}

fn slice_bounds(len: usize, start: &Value, end: &Value) -> (usize, usize) {
    let resolve = |v: &Value, default: usize| -> usize {
        if matches!(v, Value::Undefined) {
            return default;
        }
        let n = v.to_number();
        if n.is_nan() {
            0
        } else if n < 0.0 {
            (len as f64 + n).max(0.0) as usize
        } else {
            (n as usize).min(len)
        }
    };
    let s = resolve(start, 0);
    let e = resolve(end, len);
    (s, e.max(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host with one strict object carrying a few attributes.
    struct TestHost {
        debug: Vec<String>,
    }

    impl Host for TestHost {
        fn get(&mut self, obj: HostObj, name: &str) -> JsResult<Value> {
            match (obj, name) {
                (HostObj::Info, "AF") => Ok(Value::Num(0.25)),
                (HostObj::Info, "csq") => Ok(Value::str("missense|GENE1")),
                (HostObj::Sample(0), "DP") => Ok(Value::Num(12.0)),
                (HostObj::Sample(0), "AD") => Ok(Value::array(vec![Value::Num(7.0), Value::Num(5.0)])),
                (HostObj::Empty, _) => Ok(Value::Undefined),
                _ => err(format!("unknown attribute:{name}")),
            }
        }
        fn has(&mut self, obj: HostObj, name: &str) -> bool {
            self.get(obj, name).is_ok() && obj != HostObj::Empty
        }
        fn debug(&mut self, message: &str) {
            self.debug.push(message.to_string());
        }
    }

    fn engine() -> (Engine, TestHost) {
        let mut e = Engine::new();
        e.set_global_by_name("INFO", Value::Host(HostObj::Info));
        e.set_global_by_name("kid", Value::Host(HostObj::Sample(0)));
        e.set_global_by_name("empty", Value::Host(HostObj::Empty));
        (e, TestHost { debug: Vec::new() })
    }

    fn run(src: &str) -> JsResult<Value> {
        let (mut e, mut h) = engine();
        let p = e.compile_js(src).map_err(JsError)?;
        e.run(&p, &mut h)
    }

    fn js(src: &str) -> String {
        match run(src) {
            Ok(v) => v.to_js_string(),
            Err(e) => format!("ERR {e}"),
        }
    }

    #[test]
    fn arithmetic_and_comparison() {
        assert_eq!(js("1 + 2 * 3"), "7");
        assert_eq!(js("(1 + 2) * 3"), "9");
        assert_eq!(js("7 % 4"), "3");
        assert_eq!(js("'a' + 1"), "a1");
        assert_eq!(js("1 < 2 && 2 <= 2 && 3 > 2 && 3 >= 3"), "true");
        assert_eq!(js("'abc' < 'abd'"), "true");
        assert_eq!(js("undefined < 1"), "false");
        assert_eq!(js("undefined >= 1"), "false");
    }

    #[test]
    fn logical_operators_return_operands() {
        assert_eq!(js("0 || 'x'"), "x");
        assert_eq!(js("1 && 2"), "2");
        assert_eq!(js("null && 2"), "null");
        assert_eq!(js("!0"), "true");
        assert_eq!(js("true ? 'y' : 'n'"), "y");
    }

    #[test]
    fn host_attributes_are_strict() {
        assert_eq!(js("INFO.AF < 0.5"), "true");
        assert_eq!(js("INFO.missing < 0.5"), "ERR unknown attribute:missing");
        assert_eq!(js("'AF' in INFO"), "true");
        assert_eq!(js("'missing' in INFO"), "false");
        assert_eq!(js("('missing' in INFO) && INFO.missing > 1"), "false");
        assert_eq!(js("INFO['AF']"), "0.25");
        assert_eq!(js("kid.AD[0] + kid.AD[1]"), "12");
        assert_eq!(js("kid.AD.length"), "2");
        // The empty placeholder is not strict.
        assert_eq!(js("empty.DP > 3"), "false");
    }

    #[test]
    fn functions_closures_and_optional_arguments() {
        assert_eq!(js("function f(a, b) { return b ? a : -a } f(2)"), "-2");
        assert_eq!(js("function f(a, b) { return b ? a : -a } f(2, true)"), "2");
        assert_eq!(js("function fact(n) { return n < 2 ? 1 : n * fact(n - 1) } fact(5)"), "120");
        assert_eq!(js("var k = 3; function add(x) { return x + k } add(4)"), "7");
        assert_eq!(js("function mk(n) { return function(x) { return x + n } } mk(10)(5)"), "15");
        assert_eq!(js("[1,2,3].map(x => x * 2).join('-')"), "2-4-6");
        assert_eq!(js("function f() { return g() } function g() { return 4 } f()"), "4");
    }

    #[test]
    fn runaway_recursion_is_an_error_not_a_crash() {
        let t = std::thread::Builder::new()
            .stack_size(crate::EVAL_STACK_BYTES)
            .spawn(|| js("function loop() { return loop() } loop()"))
            .unwrap();
        assert_eq!(t.join().unwrap(), "ERR RangeError: call stack too deep");
    }

    #[test]
    fn statements() {
        assert_eq!(js("var s = 0; for (var i = 0; i < 4; i++) { s += i } s"), "6");
        assert_eq!(js("var s = 0; for (var x of [1,2,3]) { if (x == 2) continue; s += x } s"), "4");
        assert_eq!(js("var i = 0; while (true) { i++; if (i > 4) break } i"), "5");
        assert_eq!(js("function f(x) { if (x > 1) { return 'big' } else { return 'small' } } f(2)"), "big");
        assert_eq!(js("var c = {min: 2, max: 5}; c.min + c.max"), "7");
        assert_eq!(js("var c = {}; c.a = 1; c['b'] = 2; ('a' in c) && c.a + c.b"), "3");
        assert_eq!(js("throw 'boom'"), "ERR boom");
    }

    #[test]
    fn array_and_string_methods() {
        assert_eq!(js("[1,2,3].every(function(x) { return x > 0 })"), "true");
        assert_eq!(js("[1,2,3].some(function(x) { return x > 2 })"), "true");
        assert_eq!(js("[1,2,3].filter(function(x) { return x != 2 }).length"), "2");
        assert_eq!(js("[1,2,3].indexOf(3)"), "2");
        assert_eq!(js("[1,2,3].reduce(function(a, b) { return a + b }, 0)"), "6");
        assert_eq!(js("INFO.csq.split('|')[1]"), "GENE1");
        assert_eq!(js("INFO.csq.indexOf('GENE')"), "9");
        assert_eq!(js("/^mis/.test(INFO.csq)"), "true");
        assert_eq!(js("/GENE\\d/i.test('gene7')"), "true");
        assert_eq!(js("parseFloat('3.5abc') + parseInt('42px')"), "45.5");
        assert_eq!(js("isNaN(parseFloat(''))"), "true");
        assert_eq!(js("Math.max(1, 5, 3) + Math.abs(-2)"), "7");
    }

    #[test]
    fn check_requires_a_real_boolean() {
        let (mut e, mut h) = engine();
        let truthy = e.compile_js("5").unwrap();
        let yes = e.compile_js("INFO.AF > 0.1").unwrap();
        assert!(!e.check(&truthy, &mut h).unwrap());
        assert!(e.check(&yes, &mut h).unwrap());
    }

    #[test]
    fn unsupported_syntax_is_rejected_at_load_time() {
        let (mut e, _) = engine();
        for src in ["new Proxy({}, {})", "class A {}", "try { x } catch (e) {}", "a?.b", "this.x"] {
            let r = e.compile_js(src);
            assert!(r.is_err(), "{src} should be rejected");
            assert!(r.unwrap_err().contains("unsupported"), "{src}");
        }
        assert!(e.compile_js("1 +").unwrap_err().contains("syntax error"));
    }

    #[test]
    fn debug_reaches_the_host() {
        let (mut e, mut h) = engine();
        let p = e.compile_js("debug('a', 1)").unwrap();
        e.run(&p, &mut h).unwrap();
        assert_eq!(h.debug, vec!["a, 1"]);
    }

    #[test]
    fn upstream_prelude_and_shipped_functions_load() {
        let (mut e, mut h) = engine();
        let prelude = e.compile_js(include_str!("prelude.js")).unwrap();
        e.run(&prelude, &mut h).unwrap();
        let funcs = e
            .compile_js(include_str!("../../js/slivar-functions.js"))
            .expect("shipped functions must be inside the supported subset");
        e.run(&funcs, &mut h).unwrap();
        let p = e.compile_js("var o = {dn: 'a,kid1,b'}; hasSample(o, 'dn', 'kid1') && !hasSample(o, 'dn', 'kid')").unwrap();
        assert!(e.check(&p, &mut h).unwrap());
    }
}
