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
const MAX_DEPTH: usize = 1000;

pub struct Engine {
    pub globals: Globals,
    values: Vec<Option<Value>>,
    depth: usize,
    /// Completion value of the running program: the value of the last
    /// statement that produced one. Upstream's engine (duktape) follows
    /// ECMAScript 5 here: an `if` or loop whose body produces no value leaves
    /// the previous value in place.
    completion: Value,
    /// True while executing top-level statements (not inside a call).
    track: bool,
    /// The fallback JavaScript engine, when this run uses it.
    quick: Option<super::quick::Quick>,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    pub fn new() -> Self {
        let mut e = Engine { globals: Globals::default(), values: Vec::new(), depth: 0, completion: Value::Undefined, track: false, quick: None };
        for (name, native) in [
            ("debug", Native::Debug),
            ("parseFloat", Native::ParseFloat),
            ("parseInt", Native::ParseInt),
            ("isNaN", Native::IsNaN),
            ("isFinite", Native::IsFinite),
            ("Number", Native::Number),
            ("String", Native::String),
            ("Boolean", Native::Boolean),
            ("Error", Native::Error),
            ("Array", Native::Array),
            ("Object", Native::Object),
        ] {
            e.set_global_by_name(name, Value::Native(native));
        }
        e.set_global_by_name("Math", Value::Host(HostObj::Math));
        e
    }

    pub fn global_slot(&mut self, name: &str) -> u32 {
        self.globals.slot(name)
    }

    /// An engine whose JavaScript runs in QuickJS instead of natively.
    pub fn with_quickjs() -> Result<Self, String> {
        let mut e = Engine::new();
        e.quick = Some(super::quick::Quick::new()?);
        Ok(e)
    }

    /// Tell the engine that the host now holds another variant.
    pub fn begin_variant(&mut self) {
        if let Some(q) = &mut self.quick {
            q.begin_variant();
        }
    }

    pub fn set_global(&mut self, slot: u32, value: Value) {
        if let Some(q) = &mut self.quick {
            q.set_global(self.globals.name(slot), &value);
        }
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

    fn global_defined(&self, slot: u32) -> bool {
        matches!(self.values.get(slot as usize), Some(Some(_)))
    }

    /// Parse a command-line expression (strict mode, as upstream compiles them).
    pub fn compile_js(&mut self, source: &str) -> Result<Program, String> {
        if let Some(q) = &mut self.quick {
            let id = q.compile_expression(source)?;
            return Ok(Program { body: vec![Stmt::Foreign(id)], source: source.to_string() });
        }
        super::js::parse_program(source, &mut self.globals, true)
    }

    /// Parse a Python expression.
    pub fn compile_py(&mut self, source: &str) -> Result<Program, String> {
        if self.quick.is_some() {
            return Err("Python cannot be combined with the QuickJS engine".to_string());
        }
        super::py::parse_expression(source, &mut self.globals)
    }

    /// Parse a Python functions file.
    pub fn compile_py_file(&mut self, source: &str) -> Result<Program, String> {
        if self.quick.is_some() {
            return Err("Python cannot be combined with the QuickJS engine".to_string());
        }
        super::py::parse_module(source, &mut self.globals)
    }

    /// Parse a functions file (sloppy mode, as upstream loads them).
    pub fn compile_js_file(&mut self, source: &str) -> Result<Program, String> {
        if let Some(q) = &mut self.quick {
            let id = q.compile_script(source);
            return Ok(Program { body: vec![Stmt::Foreign(id)], source: source.to_string() });
        }
        super::js::parse_program(source, &mut self.globals, false)
    }

    /// Run a program and return its completion value.
    pub fn run(&mut self, program: &Program, host: &mut dyn Host) -> JsResult<Value> {
        if let ([Stmt::Foreign(id)], Some(q)) = (program.body.as_slice(), &mut self.quick) {
            return q.run(*id, host);
        }
        self.depth = 0;
        self.completion = Value::Undefined;
        self.track = true;
        let flow = self.exec_block(&program.body, None, host);
        self.track = false;
        flow?;
        Ok(std::mem::replace(&mut self.completion, Value::Undefined))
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
                let v = self.eval(e, env, host)?;
                if self.track {
                    self.completion = v;
                }
                Ok(Flow::Normal)
            }
            Stmt::Declare(var, init) => {
                match init {
                    Some(e) => {
                        let v = self.eval(e, env, host)?;
                        self.write_var(*var, env, v);
                    }
                    None => {
                        if let VarRef::Global(slot) = var {
                            if !self.global_defined(*slot) {
                                self.set_global(*slot, Value::Undefined);
                            }
                        }
                    }
                }
                Ok(Flow::Normal)
            }
            Stmt::If(test, then, otherwise) => {
                let branch = if self.eval(test, env, host)?.truthy() { then } else { otherwise };
                self.exec_block(branch, env, host)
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
            Stmt::DoWhile(body, test) => {
                loop {
                    match self.exec_block(body, env, host)? {
                        Flow::Break => break,
                        Flow::Return(v) => return Ok(Flow::Return(v)),
                        Flow::Normal | Flow::Continue => {}
                    }
                    if !self.eval(test, env, host)?.truthy() {
                        break;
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
            Stmt::Foreign(_) => err("internal error: a QuickJS program reached the native engine"),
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
                    // Python functions carry an arity; they get Python's name for the error.
                    return err(if c.def.arity.is_some() { "RecursionError: maximum recursion depth exceeded" } else { "RangeError: call stack too deep" });
                }
                if let Some((required, total)) = c.def.arity {
                    if args.len() < required || args.len() > total {
                        let expected = if required == total { format!("{total}") } else { format!("from {required} to {total}") };
                        return err(format!("TypeError: {}() takes {expected} positional arguments but {} were given", c.def.name, args.len()));
                    }
                }
                let mut slots = args;
                slots.truncate(c.def.n_params);
                slots.resize(c.def.n_slots, Value::Undefined);
                if let Some(slot) = c.def.self_slot {
                    // A named function expression sees itself under its name.
                    slots[usize::from(slot)] = callee.clone();
                }
                let env = Rc::new(Env { slots: RefCell::new(slots), parent: c.env.clone() });
                self.depth += 1;
                let was_tracking = std::mem::replace(&mut self.track, false);
                let flow = self.exec_block(&c.def.body, Some(&env), host);
                self.track = was_tracking;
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
        if matches!(native, Native::ParseFloat | Native::ParseInt | Native::IsNaN | Native::IsFinite | Native::Number | Native::String | Native::Error) {
            coercible(&first)?;
        }
        if let (Native::ParseInt, Some(radix)) = (native, args.get(1)) {
            coercible(radix)?;
        }
        Ok(match native {
            // Upstream's debug prints the error when its one argument cannot
            // be turned into text (a sample, INFO), and the expression goes on.
            Native::Debug if args.len() == 1 && coercible(&first).is_err() => {
                host.debug("TypeError: cannot string coerce Symbol");
                Value::Undefined
            }
            Native::Debug => {
                for a in args {
                    coercible(a)?;
                }
                let parts: Vec<String> = args.iter().map(Value::to_js_string).collect();
                host.debug(&parts.join(", "));
                Value::Undefined
            }
            Native::ParseFloat => Value::Num(parse_float_prefix(&first.to_js_string())),
            Native::ParseInt => Value::Num(parse_int(&first.to_js_string(), args.get(1))),
            Native::IsNaN => Value::Bool(first.to_number().is_nan()),
            Native::IsFinite => Value::Bool(first.to_number().is_finite()),
            Native::Number => Value::Num(if args.is_empty() { 0.0 } else { first.to_number() }),
            Native::String => Value::str(&if args.is_empty() { String::new() } else { first.to_js_string() }),
            Native::Boolean => Value::Bool(first.truthy()),
            Native::Error => Value::str(&if args.is_empty() { "Error".to_string() } else { format!("Error: {}", first.to_js_string()) }),
            Native::Array | Native::Object => return unsupported("calling Array() or Object() as a function"),
        })
    }

    fn get_member(&mut self, obj: &Value, name: &str, host: &mut dyn Host) -> JsResult<Value> {
        match obj {
            Value::Host(HostObj::Math) => Ok(match name {
                "PI" => Value::Num(std::f64::consts::PI),
                "E" => Value::Num(std::f64::consts::E),
                "LN2" => Value::Num(std::f64::consts::LN_2),
                "LN10" => Value::Num(std::f64::consts::LN_10),
                "LOG2E" => Value::Num(std::f64::consts::LOG2_E),
                "LOG10E" => Value::Num(std::f64::consts::LOG10_E),
                "SQRT2" => Value::Num(std::f64::consts::SQRT_2),
                "SQRT1_2" => Value::Num(std::f64::consts::FRAC_1_SQRT_2),
                // Math functions can be called but not passed around as values.
                _ => return unsupported(format!("Math.{name} used as a value")),
            }),
            Value::Host(h) => host.get(*h, name),
            Value::Native(Native::Number) => Ok(match name {
                "MAX_VALUE" => Value::Num(f64::MAX),
                "MIN_VALUE" => Value::Num(5e-324),
                "MAX_SAFE_INTEGER" => Value::Num(9007199254740991.0),
                "MIN_SAFE_INTEGER" => Value::Num(-9007199254740991.0),
                "EPSILON" => Value::Num(f64::EPSILON),
                "POSITIVE_INFINITY" => Value::Num(f64::INFINITY),
                "NEGATIVE_INFINITY" => Value::Num(f64::NEG_INFINITY),
                "NaN" => Value::Num(f64::NAN),
                _ => Value::Undefined,
            }),
            Value::Object(o) => Ok(o.borrow().iter().find(|(k, _)| &**k == name).map(|(_, v)| v.clone()).unwrap_or(Value::Undefined)),
            // The result of String.match is a plain array here, without the
            // extra properties JavaScript attaches to it.
            Value::Array(_) if matches!(name, "index" | "input" | "groups") => unsupported(format!("the '{name}' property of a match result")),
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
            Value::Undefined | Value::Null => err(format!("TypeError: cannot read property '{name}' of {}", obj.to_js_string())),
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
            Value::Array(a) if name == "length" => {
                let n = value.to_number();
                if n < 0.0 || n.fract() != 0.0 {
                    return err("RangeError: invalid array length");
                }
                a.borrow_mut().resize(n as usize, Value::Undefined);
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
                Err(_) => unsupported(format!("setting property '{name}' on an array")),
            },
            Value::Host(_) => unsupported(format!("assigning to attribute '{name}' of a variant, INFO or sample object")),
            other => err(format!("TypeError: cannot set property '{name}' of {}", other.to_js_string())),
        }
    }

    fn has_property(&mut self, obj: &Value, key: &Value, host: &mut dyn Host) -> JsResult<bool> {
        coercible(key)?;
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
            Target::StrictGlobal(slot) => self.read_var(VarRef::Global(*slot), env),
            Target::Member(o, name) => {
                let obj = self.eval(o, env, host)?;
                self.get_member(&obj, name, host)
            }
            Target::Index(o, k) => {
                let obj = self.eval(o, env, host)?;
                let key = self.eval(k, env, host)?;
                coercible(&key)?;
                self.get_index(&obj, &key, host)
            }
            Target::PyIndex(o, k) => {
                let obj = self.eval(o, env, host)?;
                let key = self.eval(k, env, host)?;
                super::pyrt::binary(PyOp::Index, &obj, &key, host)
            }
        }
    }

    fn write_target(&mut self, t: &Target, env: Option<&Rc<Env>>, host: &mut dyn Host, value: Value) -> JsResult<()> {
        match t {
            Target::Var(v) => {
                self.write_var(*v, env, value);
                Ok(())
            }
            Target::StrictGlobal(slot) => {
                if !self.global_defined(*slot) {
                    return err(format!("ReferenceError: identifier '{}' undefined", self.globals.name(*slot)));
                }
                self.set_global(*slot, value);
                Ok(())
            }
            Target::Member(o, name) => {
                let obj = self.eval(o, env, host)?;
                self.set_member(&obj, name, value)
            }
            Target::Index(o, k) => {
                let obj = self.eval(o, env, host)?;
                let key = self.eval(k, env, host)?;
                coercible(&key)?;
                self.set_member(&obj, &key.to_js_string(), value)
            }
            Target::PyIndex(o, k) => {
                let obj = self.eval(o, env, host)?;
                let key = self.eval(k, env, host)?;
                super::pyrt::set_index(&obj, &key, value)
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
                coercible(&key)?;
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
                if matches!(op, UnOp::Neg | UnOp::Plus | UnOp::BitNot) {
                    coercible(&v)?;
                }
                match op {
                    UnOp::Not => Value::Bool(!v.truthy()),
                    UnOp::Neg => Value::Num(-v.to_number()),
                    UnOp::Plus => Value::Num(v.to_number()),
                    UnOp::Typeof => Value::str(v.type_of()),
                    UnOp::Void => Value::Undefined,
                    UnOp::BitNot => Value::Num(f64::from(!to_int32(v.to_number()))),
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
                let old = self.read_target(target, env, host)?;
                coercible(&old)?;
                let old = old.to_number();
                let new = old + delta;
                self.write_target(target, env, host, Value::Num(new))?;
                Value::Num(if *prefix { new } else { old })
            }
            Expr::Delete(o, name) => {
                match self.eval(o, env, host)? {
                    Value::Object(obj) => obj.borrow_mut().retain(|(k, _)| k != name),
                    _ => return unsupported("delete on anything but a plain object"),
                }
                Value::Bool(true)
            }
            Expr::Function(def) => Value::Closure(Rc::new(Closure { def: def.clone(), env: env.cloned() })),
            Expr::Seq(items) => {
                let mut last = Value::Undefined;
                for i in items {
                    last = self.eval(i, env, host)?;
                }
                last
            }
            Expr::PyGlobal(slot) => match self.values.get(*slot as usize) {
                Some(Some(v)) => v.clone(),
                _ => return err(format!("NameError: name '{}' is not defined", self.globals.name(*slot))),
            },
            Expr::Py(op, operands) => match operands.as_slice() {
                [a, b] if !matches!(op, PyOp::Call(_) | PyOp::Math(_) | PyOp::Concat) => {
                    let x = self.eval(a, env, host)?;
                    let y = self.eval(b, env, host)?;
                    super::pyrt::binary(*op, &x, &y, host)?
                }
                [a] if !matches!(op, PyOp::Call(_) | PyOp::Math(_) | PyOp::Concat) => {
                    let x = self.eval(a, env, host)?;
                    super::pyrt::unary(*op, &x)?
                }
                _ => {
                    let values = self.eval_args(operands, env, host)?;
                    super::pyrt::nary(self, *op, &values, host)?
                }
            },
            Expr::PyAnd(l, r) => {
                let left = self.eval(l, env, host)?;
                if super::pyrt::truthy(&left) { self.eval(r, env, host)? } else { left }
            }
            Expr::PyOr(l, r) => {
                let left = self.eval(l, env, host)?;
                if super::pyrt::truthy(&left) { left } else { self.eval(r, env, host)? }
            }
            Expr::PyAttr(o, name) => match self.eval(o, env, host)? {
                Value::Host(HostObj::Math) => return err(format!("AttributeError: no attribute '{name}'")),
                Value::Host(h) => host.get(h, name)?,
                other => return err(format!("AttributeError: '{}' object has no attribute '{name}'", super::pyrt::type_name(&other))),
            },
            Expr::PyMethod(o, name, args) => {
                let obj = self.eval(o, env, host)?;
                let values = self.eval_args(args, env, host)?;
                super::pyrt::method(self, &obj, name, &values, host)?
            }
            Expr::PyFormat(value, spec) => {
                let v = self.eval(value, env, host)?;
                Value::str(&super::pyrt::format_spec(&v, spec)?)
            }
        })
    }

    fn binary(&mut self, op: BinOp, l: &Value, r: &Value, host: &mut dyn Host) -> JsResult<Value> {
        match op {
            BinOp::StrictEq | BinOp::StrictNe | BinOp::In => {}
            // Two objects compare by identity, and an object is never equal
            // to null or undefined: nothing is converted.
            BinOp::Eq | BinOp::Ne
                if matches!(l, Value::Null | Value::Undefined)
                    || matches!(r, Value::Null | Value::Undefined)
                    || (matches!(l, Value::Host(_) | Value::Array(_) | Value::Object(_) | Value::Closure(_) | Value::Native(_) | Value::Regex(_))
                        && matches!(r, Value::Host(_) | Value::Array(_) | Value::Object(_) | Value::Closure(_) | Value::Native(_) | Value::Regex(_))) => {}
            _ => {
                coercible(l)?;
                coercible(r)?;
            }
        }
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
                // Arrays and objects compare through their string form.
                let primitive = |v: &Value| match v {
                    Value::Array(_) | Value::Object(_) | Value::Host(_) => Value::str(&v.to_js_string()),
                    other => other.clone(),
                };
                let (l, r) = (&primitive(l), &primitive(r));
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
            BinOp::BitAnd => Value::Num(f64::from(to_int32(l.to_number()) & to_int32(r.to_number()))),
            BinOp::BitOr => Value::Num(f64::from(to_int32(l.to_number()) | to_int32(r.to_number()))),
            BinOp::BitXor => Value::Num(f64::from(to_int32(l.to_number()) ^ to_int32(r.to_number()))),
            BinOp::Shl => Value::Num(f64::from(to_int32(l.to_number()).wrapping_shl(to_int32(r.to_number()) as u32 & 31))),
            BinOp::Shr => Value::Num(f64::from(to_int32(l.to_number()) >> (to_int32(r.to_number()) as u32 & 31))),
            BinOp::UShr => Value::Num(f64::from((to_int32(l.to_number()) as u32) >> (to_int32(r.to_number()) as u32 & 31))),
        })
    }

    fn array_method(&mut self, a: &ArrayRef, name: &str, args: &[Value], host: &mut dyn Host) -> JsResult<Value> {
        let arg = |i: usize| args.get(i).cloned().unwrap_or(Value::Undefined);
        // Snapshot the items so callbacks may touch the array safely.
        let items: Vec<Value> = a.borrow().clone();
        let callback = arg(0);
        let this = Value::Array(a.clone());
        Ok(match name {
            "every" | "some" | "filter" | "map" | "forEach" | "find" | "findIndex" => {
                let mut kept = Vec::new();
                let mut mapped = Vec::new();
                for (i, item) in items.iter().enumerate() {
                    let r = self.call(&callback, vec![item.clone(), Value::Num(i as f64), this.clone()], host)?;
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
            "reduce" | "reduceRight" => {
                let ordered: Vec<(usize, Value)> =
                    if name == "reduce" { items.into_iter().enumerate().collect() } else { items.into_iter().enumerate().rev().collect() };
                let mut iter = ordered.into_iter();
                let mut acc = match args.get(1) {
                    Some(v) => v.clone(),
                    None => match iter.next() {
                        Some((_, v)) => v,
                        None => return err("TypeError: reduce of empty array with no initial value"),
                    },
                };
                for (i, item) in iter {
                    acc = self.call(&callback, vec![acc, item, Value::Num(i as f64), this.clone()], host)?;
                }
                acc
            }
            "indexOf" => Value::Num(items.iter().position(|v| v.strict_equals(&callback)).map(|i| i as f64).unwrap_or(-1.0)),
            "lastIndexOf" => Value::Num(items.iter().rposition(|v| v.strict_equals(&callback)).map(|i| i as f64).unwrap_or(-1.0)),
            "includes" => Value::Bool(items.iter().any(|v| v.strict_equals(&callback))),
            "join" | "toString" if items.iter().any(|i| coercible(i).is_err()) => return err("TypeError: cannot string coerce Symbol"),
            "join" => {
                let sep = if matches!(callback, Value::Undefined) { ",".to_string() } else { callback.to_js_string() };
                Value::str(&join_values(&items, &sep))
            }
            "toString" => Value::str(&join_values(&items, ",")),
            "slice" => {
                let (s, e) = slice_bounds(items.len(), &arg(0), &arg(1));
                Value::array(items[s..e].to_vec())
            }
            "concat" => {
                let mut out = items;
                for extra in args {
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
            "pop" => a.borrow_mut().pop().unwrap_or(Value::Undefined),
            "shift" => {
                let mut target = a.borrow_mut();
                if target.is_empty() { Value::Undefined } else { target.remove(0) }
            }
            "unshift" => {
                let mut target = a.borrow_mut();
                for (i, v) in args.iter().enumerate() {
                    target.insert(i, v.clone());
                }
                Value::Num(target.len() as f64)
            }
            "reverse" => {
                a.borrow_mut().reverse();
                this
            }
            "splice" => {
                let len = items.len();
                let (start, _) = slice_bounds(len, &arg(0), &Value::Undefined);
                let count = match args.get(1) {
                    Some(v) => (v.to_number().max(0.0) as usize).min(len - start),
                    None => len - start,
                };
                let removed: Vec<Value> = a.borrow_mut().splice(start..start + count, args.iter().skip(2).cloned()).collect();
                Value::array(removed)
            }
            "sort" if matches!(callback, Value::Undefined) && items.len() > 1 && items.iter().any(|i| coercible(i).is_err()) => return err("TypeError: cannot string coerce Symbol"),
            "sort" => {
                let mut sorted = items;
                let mut failure = None;
                if matches!(callback, Value::Undefined) {
                    // Default order: by string form, undefined last.
                    sorted.sort_by(|x, y| match (matches!(x, Value::Undefined), matches!(y, Value::Undefined)) {
                        (true, true) => std::cmp::Ordering::Equal,
                        (true, false) => std::cmp::Ordering::Greater,
                        (false, true) => std::cmp::Ordering::Less,
                        _ => x.to_js_string().encode_utf16().cmp(y.to_js_string().encode_utf16()),
                    });
                } else {
                    sorted.sort_by(|x, y| {
                        if failure.is_some() {
                            return std::cmp::Ordering::Equal;
                        }
                        match self.call(&callback, vec![x.clone(), y.clone()], host) {
                            Ok(v) => v.to_number().partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal),
                            Err(e) => {
                                failure = Some(e);
                                std::cmp::Ordering::Equal
                            }
                        }
                    });
                }
                if let Some(e) = failure {
                    return Err(e);
                }
                *a.borrow_mut() = sorted;
                this
            }
            _ => return unsupported(format!("array method '{name}'")),
        })
    }

    fn string_method(&mut self, s: &Rc<str>, name: &str, args: &[Value], host: &mut dyn Host) -> JsResult<Value> {
        let arg = |i: usize| args.get(i).cloned().unwrap_or(Value::Undefined);
        let needle = arg(0).to_js_string();
        let chars: Vec<char> = s.chars().collect();
        // Positions are in characters; identical to UTF-16 units for the
        // ASCII text found in VCF fields.
        let char_pos = |byte: usize| s[..byte].chars().count() as f64;
        Ok(match name {
            "indexOf" => {
                let from = (arg(1).to_number().max(0.0) as usize).min(chars.len());
                let offset: usize = chars[..from].iter().map(|c| c.len_utf8()).sum();
                Value::Num(s[offset..].find(&needle).map(|b| char_pos(offset + b)).unwrap_or(-1.0))
            }
            "lastIndexOf" => Value::Num(s.rfind(&needle).map(char_pos).unwrap_or(-1.0)),
            "includes" => Value::Bool(s.contains(&needle)),
            "startsWith" => Value::Bool(s.starts_with(&needle)),
            "endsWith" => Value::Bool(s.ends_with(&needle)),
            "toLowerCase" => Value::str(&s.to_lowercase()),
            "toUpperCase" => Value::str(&s.to_uppercase()),
            "trim" => Value::str(s.trim()),
            "split" => {
                let mut parts: Vec<Value> = match args.first() {
                    None | Some(Value::Undefined) => vec![Value::Str(s.clone())],
                    Some(Value::Regex(re)) => re.re.split(s).map(Value::str).collect(),
                    Some(_) if needle.is_empty() => chars.iter().map(|c| Value::str(&c.to_string())).collect(),
                    Some(_) => s.split(&*needle).map(Value::str).collect(),
                };
                if let Some(limit) = args.get(1).filter(|v| !matches!(v, Value::Undefined)) {
                    parts.truncate(limit.to_number().max(0.0) as usize);
                }
                Value::array(parts)
            }
            "slice" => {
                let (st, en) = slice_bounds(chars.len(), &arg(0), &arg(1));
                Value::str(&chars[st..en].iter().collect::<String>())
            }
            "substring" => {
                // Unlike slice: negatives clamp to 0 and the bounds are swapped if reversed.
                let clamp = |v: &Value, default: usize| -> usize {
                    if matches!(v, Value::Undefined) {
                        return default;
                    }
                    let n = v.to_number();
                    if n.is_nan() || n < 0.0 { 0 } else { (n as usize).min(chars.len()) }
                };
                let (x, y) = (clamp(&arg(0), 0), clamp(&arg(1), chars.len()));
                Value::str(&chars[x.min(y)..x.max(y)].iter().collect::<String>())
            }
            "substr" => {
                let (start, _) = slice_bounds(chars.len(), &arg(0), &Value::Undefined);
                let len = match args.get(1) {
                    Some(v) if !matches!(v, Value::Undefined) => (v.to_number().max(0.0) as usize).min(chars.len() - start),
                    _ => chars.len() - start,
                };
                Value::str(&chars[start..start + len].iter().collect::<String>())
            }
            "charAt" => {
                let i = arg(0).to_number();
                let c = if i >= 0.0 { chars.get(i as usize) } else { None };
                Value::str(&c.map(|c| c.to_string()).unwrap_or_default())
            }
            "charCodeAt" => {
                let i = arg(0).to_number();
                let i = if i.is_nan() { 0.0 } else { i };
                let units: Vec<u16> = s.encode_utf16().collect();
                Value::Num(if i >= 0.0 { units.get(i as usize).map(|&u| f64::from(u)).unwrap_or(f64::NAN) } else { f64::NAN })
            }
            "concat" => Value::str(&(s.to_string() + &args.iter().map(Value::to_js_string).collect::<String>())),
            "repeat" => {
                let n = arg(0).to_number();
                if n < 0.0 || !n.is_finite() {
                    return err("RangeError: invalid repeat count");
                }
                Value::str(&s.repeat(n as usize))
            }
            "search" => match args.first() {
                Some(Value::Regex(re)) => Value::Num(re.re.find(s).map(|m| char_pos(m.start())).unwrap_or(-1.0)),
                _ => Value::Num(s.find(&needle).map(char_pos).unwrap_or(-1.0)),
            },
            "match" => match args.first() {
                Some(Value::Regex(re)) if re.global => {
                    let all: Vec<Value> = re.re.find_iter(s).map(|m| Value::str(m.as_str())).collect();
                    if all.is_empty() { Value::Null } else { Value::array(all) }
                }
                Some(Value::Regex(re)) => match re.re.captures(s) {
                    Some(caps) => Value::array(caps.iter().map(|m| m.map(|m| Value::str(m.as_str())).unwrap_or(Value::Undefined)).collect()),
                    None => Value::Null,
                },
                _ => return unsupported("String.match with a non-literal pattern"),
            },
            "replace" => {
                let replacement = arg(1);
                match args.first() {
                    Some(Value::Regex(re)) => {
                        let mut out = String::new();
                        let mut last = 0;
                        for caps in re.re.captures_iter(s) {
                            let whole = caps.get(0).expect("group 0");
                            out.push_str(&s[last..whole.start()]);
                            let groups: Vec<Option<&str>> = caps.iter().skip(1).map(|g| g.map(|m| m.as_str())).collect();
                            out.push_str(&self.replacement_text(&replacement, whole.as_str(), &groups, host)?);
                            last = whole.end();
                            if !re.global {
                                break;
                            }
                        }
                        out.push_str(&s[last..]);
                        Value::str(&out)
                    }
                    _ => match s.find(&needle) {
                        Some(at) => {
                            let text = self.replacement_text(&replacement, &needle, &[], host)?;
                            Value::str(&format!("{}{}{}", &s[..at], text, &s[at + needle.len()..]))
                        }
                        None => Value::Str(s.clone()),
                    },
                }
            }
            "toString" => Value::Str(s.clone()),
            _ => return unsupported(format!("string method '{name}'")),
        })
    }

    /// The text that replaces one match: a function's result, or a template
    /// with `$&`, `$1`..`$99` and `$$` expanded.
    fn replacement_text(&mut self, replacement: &Value, whole: &str, groups: &[Option<&str>], host: &mut dyn Host) -> JsResult<String> {
        if matches!(replacement, Value::Closure(_) | Value::Native(_)) {
            let mut args = vec![Value::str(whole)];
            args.extend(groups.iter().map(|g| g.map(Value::str).unwrap_or(Value::Undefined)));
            return Ok(self.call(replacement, args, host)?.to_js_string());
        }
        let template: Vec<char> = replacement.to_js_string().chars().collect();
        let mut out = String::new();
        let mut i = 0;
        while i < template.len() {
            if template[i] == '$' && i + 1 < template.len() {
                match template[i + 1] {
                    '$' => {
                        out.push('$');
                        i += 2;
                        continue;
                    }
                    '&' => {
                        out.push_str(whole);
                        i += 2;
                        continue;
                    }
                    d if d.is_ascii_digit() => {
                        let one = d.to_digit(10).expect("digit") as usize;
                        let two = template.get(i + 2).and_then(|c| c.to_digit(10)).map(|x| one * 10 + x as usize);
                        if let Some(n) = two.filter(|&n| n >= 1 && n <= groups.len()) {
                            out.push_str(groups[n - 1].unwrap_or(""));
                            i += 3;
                            continue;
                        }
                        if one >= 1 && one <= groups.len() {
                            out.push_str(groups[one - 1].unwrap_or(""));
                            i += 2;
                            continue;
                        }
                    }
                    _ => {}
                }
            }
            out.push(template[i]);
            i += 1;
        }
        Ok(out)
    }

    fn call_method(&mut self, obj: &Value, name: &str, args: Vec<Value>, host: &mut dyn Host) -> JsResult<Value> {
        let arg = |i: usize| args.get(i).cloned().unwrap_or(Value::Undefined);
        // String, number and Math methods convert their arguments.
        if matches!(obj, Value::Str(_) | Value::Num(_) | Value::Host(HostObj::Math)) {
            for a in &args {
                coercible(a)?;
            }
        }
        match obj {
            Value::Array(a) => self.array_method(a, name, &args, host),
            Value::Str(s) => self.string_method(s, name, &args, host),
            Value::Regex(re) => match name {
                "test" => {
                    coercible(&arg(0))?;
                    Ok(Value::Bool(re.re.is_match(&arg(0).to_js_string())))
                }
                _ => unsupported(format!("regular expression method '{name}'")),
            },
            Value::Num(n) => match name {
                "toFixed" => {
                    // Upstream's engine accepts 0 to 20 digits.
                    let digits = arg(0).to_number();
                    let digits = if digits.is_nan() { 0.0 } else { digits.trunc() };
                    if !(0.0..=20.0).contains(&digits) {
                        return err("RangeError: toFixed() digits must be between 0 and 20");
                    }
                    Ok(Value::str(&to_fixed(*n, digits as usize)))
                }
                "toString" => match args.first() {
                    None | Some(Value::Undefined) => Ok(Value::str(&number_to_string(*n))),
                    Some(radix) => match (radix.to_number() as u32, n.fract() == 0.0 && n.abs() < 9e15) {
                        (10, _) => Ok(Value::str(&number_to_string(*n))),
                        (r @ 2..=36, true) => Ok(Value::str(&integer_to_radix(*n as i64, r))),
                        _ => unsupported("Number.toString(radix) for non-integers"),
                    },
                },
                _ => unsupported(format!("number method '{name}'")),
            },
            Value::Bool(b) if name == "toString" => Ok(Value::str(&b.to_string())),
            Value::Native(Native::Array) if name == "isArray" => Ok(Value::Bool(matches!(arg(0), Value::Array(_)))),
            Value::Native(Native::Object) if name == "keys" => match arg(0) {
                Value::Object(o) => Ok(Value::array(o.borrow().iter().map(|(k, _)| Value::Str(k.clone())).collect())),
                Value::Array(a) => Ok(Value::array((0..a.borrow().len()).map(|i| Value::str(&i.to_string())).collect())),
                _ => unsupported("Object.keys on a variant, INFO or sample object"),
            },
            Value::Native(Native::Number) => {
                let x = arg(0);
                if matches!(name, "parseFloat" | "parseInt") {
                    for a in &args {
                        coercible(a)?;
                    }
                }
                match (name, &x) {
                    ("isInteger", Value::Num(n)) => Ok(Value::Bool(n.is_finite() && n.fract() == 0.0)),
                    ("isFinite", Value::Num(n)) => Ok(Value::Bool(n.is_finite())),
                    ("isNaN", Value::Num(n)) => Ok(Value::Bool(n.is_nan())),
                    ("isInteger" | "isFinite" | "isNaN", _) => Ok(Value::Bool(false)),
                    ("parseFloat", _) => Ok(Value::Num(parse_float_prefix(&x.to_js_string()))),
                    ("parseInt", _) => Ok(Value::Num(parse_int(&x.to_js_string(), args.get(1)))),
                    _ => unsupported(format!("Number.{name}")),
                }
            }
            Value::Host(HostObj::Math) => {
                let x = arg(0).to_number();
                let fold = |init: f64, pick: fn(f64, f64) -> f64| {
                    args.iter().map(Value::to_number).fold(init, |a, b| if a.is_nan() || b.is_nan() { f64::NAN } else { pick(a, b) })
                };
                Ok(Value::Num(match name {
                    "abs" => x.abs(),
                    "floor" => x.floor(),
                    "ceil" => x.ceil(),
                    "round" => (x + 0.5).floor(),
                    "trunc" => x.trunc(),
                    "sign" => if x.is_nan() || x == 0.0 { x } else { x.signum() },
                    "sqrt" => x.sqrt(),
                    // libm crate: the C library's cbrt differs between builds (27 gave 3.0000000000000004 when linked statically).
                    "cbrt" => libm::cbrt(x),
                    "log" => x.ln(),
                    "log10" => x.log10(),
                    "log2" => x.log2(),
                    "exp" => x.exp(),
                    "sin" => x.sin(),
                    "cos" => x.cos(),
                    "tan" => x.tan(),
                    "asin" => x.asin(),
                    "acos" => x.acos(),
                    "atan" => x.atan(),
                    "atan2" => x.atan2(arg(1).to_number()),
                    "pow" => x.powf(arg(1).to_number()),
                    "hypot" => args.iter().map(|v| v.to_number().powi(2)).sum::<f64>().sqrt(),
                    "min" => fold(f64::INFINITY, f64::min),
                    "max" => fold(f64::NEG_INFINITY, f64::max),
                    _ => return unsupported(format!("Math.{name}")),
                }))
            }
            _ => {
                // Methods every JavaScript object inherits, which this engine lacks.
                let inherited = matches!(name, "hasOwnProperty" | "toString" | "valueOf" | "apply" | "call" | "bind" | "propertyIsEnumerable" | "isPrototypeOf" | "toLocaleString");
                if inherited && !matches!(obj, Value::Object(o) if o.borrow().iter().any(|(k, _)| &**k == name)) {
                    return unsupported(format!("method '{name}' on this kind of value"));
                }
                // A function stored as a property (user object or host attribute).
                let f = self.get_member(obj, name, host)?;
                if matches!(f, Value::Undefined) {
                    return match obj {
                        Value::Object(_) => err(format!("TypeError: undefined not callable (property '{name}')")),
                        _ => unsupported(format!("method '{name}' on this kind of value")),
                    };
                }
                self.call(&f, args, host)
            }
        }
    }
}

/// ECMAScript ToInt32: truncate, wrap modulo 2^32, reinterpret as signed.
fn to_int32(n: f64) -> i32 {
    if !n.is_finite() {
        return 0;
    }
    (n.trunc().rem_euclid(4294967296.0) as u32) as i32
}

fn join_values(items: &[Value], sep: &str) -> String {
    items
        .iter()
        .map(|v| match v {
            Value::Undefined | Value::Null => String::new(),
            other => other.to_js_string(),
        })
        .collect::<Vec<_>>()
        .join(sep)
}

/// `Number.prototype.toFixed`: the exact value of the number is rounded, and
/// an exact tie goes away from zero (Rust's formatter sends it to even).
/// `1.45` is slightly below the tie and gives "1.4"; `2.5` is one and gives "3".
fn to_fixed(n: f64, digits: usize) -> String {
    if !n.is_finite() || n.abs() >= 1e21 {
        return number_to_string(n);
    }
    if n == 0.0 {
        // No sign for negative zero.
        return format!("{:.digits$}", 0.0);
    }
    // n * 10^digits ends in exactly .5 only if n * 2^(digits + 1) is an odd
    // integer; multiplying by a power of two is exact.
    let k = n * 2f64.powi(digits as i32 + 1);
    if digits <= 100 && k.abs() < 9007199254740992.0 && k.fract() == 0.0 && k % 2.0 != 0.0 {
        // The exact expansion then ends with a 5 one place further: drop
        // it and add one to the last digit kept.
        let exact = format!("{:.*}", digits + 1, n.abs());
        let mut out: Vec<u8> = exact.as_bytes()[..exact.len() - 1].to_vec();
        if out.last() == Some(&b'.') {
            out.pop();
        }
        let mut i = out.len();
        loop {
            if i == 0 {
                out.insert(0, b'1');
                break;
            }
            i -= 1;
            match out[i] {
                b'.' => {}
                b'9' => out[i] = b'0',
                d => {
                    out[i] = d + 1;
                    break;
                }
            }
        }
        let text = String::from_utf8(out).unwrap_or_default();
        return if n < 0.0 { format!("-{text}") } else { text };
    }
    format!("{n:.digits$}")
}

/// slivar's own objects cannot be turned into a number or a string:
/// upstream throws, and so `kid < 1` or `'' + INFO` is an error here too,
/// not a quiet `false` or "[object Object]".
fn coercible(v: &Value) -> JsResult<()> {
    fn host_inside(v: &Value, depth: usize) -> bool {
        match v {
            Value::Host(HostObj::Math) => false,
            Value::Host(_) => true,
            Value::Array(a) if depth < 64 => a.try_borrow().map(|items| items.iter().any(|i| host_inside(i, depth + 1))).unwrap_or(false),
            _ => false,
        }
    }
    if host_inside(v, 0) {
        return err("TypeError: cannot string coerce Symbol");
    }
    Ok(())
}

fn integer_to_radix(n: i64, radix: u32) -> String {
    if n == 0 {
        return "0".into();
    }
    let mut digits = Vec::new();
    let mut v = n.unsigned_abs();
    while v > 0 {
        digits.push(std::char::from_digit((v % u64::from(radix)) as u32, radix).expect("digit"));
        v /= u64::from(radix);
    }
    if n < 0 {
        digits.push('-');
    }
    digits.iter().rev().collect()
}

/// `parseInt`: optional sign, optional 0x prefix, then the longest run of
/// digits valid in the radix. NaN if there is none.
fn parse_int(text: &str, radix: Option<&Value>) -> f64 {
    let t = text.trim_start();
    let (negative, t) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let mut radix = radix.map(|r| r.to_number()).filter(|r| r.is_finite()).map(|r| r as u32).unwrap_or(0);
    let mut digits = t;
    if radix == 0 || radix == 16 {
        if let Some(rest) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
            digits = rest;
            radix = 16;
        }
    }
    if radix == 0 {
        radix = 10;
    }
    if !(2..=36).contains(&radix) {
        return f64::NAN;
    }
    let mut value = 0f64;
    let mut seen = false;
    for c in digits.chars() {
        match c.to_digit(radix) {
            Some(d) => {
                value = value * f64::from(radix) + f64::from(d);
                seen = true;
            }
            None => break,
        }
    }
    if !seen {
        f64::NAN
    } else if negative {
        -value
    } else {
        value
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

/// Bounds for `slice`-style arguments: negative values count from the end.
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
        let p = e.compile_js(src).map_err(JsError::new)?;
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
        assert_eq!(js("(7 / 2 | 0) + ',' + (1 << 31) + ',' + (1 << 32) + ',' + (-1 >>> 0) + ',' + (-1 >> 1) + ',' + (5 & 3) + ',' + (5 ^ 1) + ',' + ~5"), "3,-2147483648,1,4294967295,-1,1,4,-6");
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
            .spawn(|| {
                (
                    js("function loop() { return loop() } loop()"),
                    // Legitimate deep recursion (a long pedigree walk) still works.
                    js("function deep(n) { return n == 0 ? 0 : 1 + deep(n - 1) } deep(500)"),
                )
            })
            .unwrap();
        let (runaway, deep) = t.join().unwrap();
        assert_eq!(runaway, "ERR RangeError: call stack too deep");
        assert_eq!(deep, "500");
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
        for src in ["new Proxy({}, {})", "class A {}", "try { x } catch (e) {}", "a?.b", "this.x", "let a = 1", "const b = 2", "JSON.stringify(1)", "({get a() { return 1 }}).a", "({set a(v) {}})"] {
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
        let prelude = e.compile_js_file(include_str!("prelude.js")).unwrap();
        e.run(&prelude, &mut h).unwrap();
        let funcs = e
            .compile_js_file(include_str!("../../js/slivar-functions.js"))
            .expect("shipped functions must be inside the supported subset");
        e.run(&funcs, &mut h).unwrap();
        let p = e.compile_js("var o = {dn: 'a,kid1,b'}; hasSample(o, 'dn', 'kid1') && !hasSample(o, 'dn', 'kid')").unwrap();
        assert!(e.check(&p, &mut h).unwrap());
    }

    #[test]
    fn completion_value_follows_ecmascript() {
        // A declaration produces no value; the previous statement's value stands.
        assert_eq!(js("var ok = INFO.AF > 0.1"), "undefined");
        assert_eq!(js("INFO.AF > 100; var ok = true"), "false");
        assert_eq!(js("if (INFO.AF > 0.1) { true } else { false }"), "true");
        assert_eq!(js("if (true) true"), "true");
        assert_eq!(js("true; if (true) { false }"), "false");
        assert_eq!(js("true; if (false) { false }"), "true");
        assert_eq!(js("true; for (var i = 0; i < 2; i++) {}"), "true");
        assert_eq!(js("var i = 0; do { i++ } while (i < 3); i == 3"), "true");
        assert_eq!(js("void 0 === undefined"), "true");
        assert_eq!(js("var o = {a: 1}; delete o.a; !('a' in o)"), "true");
        assert_eq!(js("throw new Error('x')"), "ERR Error: x");
        assert_eq!(js("for (var i = 0; i < 1; i++) { true }"), "true");
        assert_eq!(js("var i = 0; while (i < 3) { i++; i == 3 }"), "true");
        // Statements inside a called function never leak into the completion value.
        assert_eq!(js("function f() { 5; return 1 } 7; var x = f()"), "7");
    }

    #[test]
    fn var_declarations_hoist_and_do_not_reset() {
        assert_eq!(js("var u = 1; var u; u == 1"), "true");
        assert_eq!(js("function h() { y = 5; var y; return y == 5 } h()"), "true");
        assert_eq!(js("typeof later; var later = 1"), "undefined");
        assert_eq!(js("var seen = later2 === undefined; var later2 = 1; seen"), "true");
    }

    #[test]
    fn strict_expressions_reject_undeclared_assignment() {
        assert!(js("x = 5; x > 3").starts_with("ERR ReferenceError"));
        assert_eq!(js("var x; x = 5; x > 3"), "true");
        // A functions file is sloppy: its assignments create globals.
        let (mut e, mut h) = engine();
        let file = e.compile_js_file("counter = 1; function bump() { counter = counter + 1; return counter }").unwrap();
        e.run(&file, &mut h).unwrap();
        let p = e.compile_js("bump() == 2").unwrap();
        assert!(e.check(&p, &mut h).unwrap());
    }

    #[test]
    fn string_and_regex_methods_match_javascript() {
        assert_eq!(js("'a,b,c'.replace(/,/g, ';')"), "a;b;c");
        assert_eq!(js("'a,b,c'.replace(/,/, ';')"), "a;b,c");
        assert_eq!(js("'abc'.replace(/(b)/, '[$1]')"), "a[b]c");
        assert_eq!(js("'abc'.replace('b', '$&$&')"), "abbc");
        assert_eq!(js("'abc'.replace(/b/, function(m) { return m.toUpperCase() })"), "aBc");
        assert_eq!(js("'a1b22'.match(/\\d+/g).length"), "2");
        assert_eq!(js("'a,b,,c'.split(',', 2).length"), "2");
        assert_eq!(js("'abcabc'.indexOf('c', 3)"), "5");
        assert_eq!(js("'abc'.substring(-1)"), "abc");
        assert_eq!(js("'abc'.substring(2, 0)"), "ab");
        assert_eq!(js("'abcdef'.substr(1, 3)"), "bcd");
        assert_eq!(js("'abc'.lastIndexOf('c') + 'abc'.charCodeAt(0)"), "99");
        assert_eq!(js("[1, null, undefined, 2].join('-')"), "1---2");
        assert_eq!(js("(0.5).toFixed(0) + '|' + (2.345).toFixed(1) + '|' + (1.005).toFixed(2)"), "1|2.3|1.00");
        assert_eq!(js("(255).toString(16)"), "ff");
        assert_eq!(js("parseInt('0x1f') + parseInt('101', 2)"), "36");
        assert_eq!(js("Math.LN2 > 0.69 && Number.MAX_VALUE > 1 && Math.trunc(-1.5) == -1"), "true");
    }

    #[test]
    fn more_array_methods() {
        assert_eq!(js("[3, 1, 2].sort().join('')"), "123");
        assert_eq!(js("[10, 9, 1].sort().join(',')"), "1,10,9");
        assert_eq!(js("[10, 9, 1].sort(function(a, b) { return a - b }).join(',')"), "1,9,10");
        assert_eq!(js("var a = [1, 2, 3]; a.reverse(); a.pop() + a.shift()"), "4");
        assert_eq!(js("var a = [1, 2, 3, 4]; a.splice(1, 2).length + a.length"), "4");
        assert_eq!(js("[1, 2, 1].lastIndexOf(1)"), "2");
        assert_eq!(js("[1, 2].map(function(x, i, all) { return all.length + i }).join('')"), "23");
        assert_eq!(js("Array.isArray([]) && !Array.isArray('x') && Object.keys({a: 1, b: 2}).length == 2"), "true");
        assert_eq!(js("Boolean('') === false && isFinite('12') && Number.isInteger(3) && !Number.isInteger(3.5)"), "true");
    }

    #[test]
    fn missing_features_are_flagged_as_unsupported_not_as_ordinary_errors() {
        for src in ["[1].flatMap(function(x) { return x })", "'a'.normalize()", "Math.random()", "INFO.x = 5", "(5).toExponential()"] {
            let e = run(src).expect_err(src);
            assert!(e.unsupported, "{src}: {e}");
        }
        // An ordinary runtime error is not flagged.
        assert!(!run("INFO.missing").unwrap_err().unsupported);
        assert!(!run("undefined.x").unwrap_err().unsupported);
    }
}
