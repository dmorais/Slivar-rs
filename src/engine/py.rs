//! Python front end: parse with rustpython-parser, then lower the syntax tree
//! to the shared IR. Only the part of Python that converts cleanly is
//! accepted; anything else is rejected here, when the file is loaded, with
//! the line number and the offending source text.

use super::ir::*;
use super::pyrt::METHODS;
use rustpython_parser::ast::{self, Ranged};
use rustpython_parser::Parse;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};

type Res<T> = Result<T, String>;

/// Largest whole number a 64-bit float holds exactly.
const MAX_SAFE_INT: u64 = 9_007_199_254_740_992;

static NEXT_TEMP: AtomicU32 = AtomicU32::new(0);

/// Built-in functions, by Python name.
fn builtin(name: &str) -> Option<PyBuiltin> {
    use PyBuiltin::*;
    Some(match name {
        "len" => Len,
        "min" => Min,
        "max" => Max,
        "abs" => Abs,
        "round" => Round,
        "sum" => Sum,
        "any" => Any,
        "all" => All,
        "range" => Range,
        "enumerate" => Enumerate,
        "zip" => Zip,
        "sorted" => Sorted,
        "reversed" => Reversed,
        "int" => Int,
        "float" => Float,
        "str" => Str,
        "bool" => Bool,
        "list" | "tuple" => List,
        "print" => Print,
        _ => return None,
    })
}

/// Python built-ins that are deliberately not available, with what to use instead.
fn rejected_builtin(name: &str) -> Option<&'static str> {
    Some(match name {
        "map" | "filter" => "use a list comprehension",
        "set" | "frozenset" => "sets are not supported; use a list",
        "isinstance" | "type" | "issubclass" | "callable" => "type inspection is not supported",
        "getattr" | "setattr" | "hasattr" | "delattr" | "vars" | "dir" | "globals" | "locals" => "use `\"name\" in INFO` to test for a field",
        "open" | "input" | "eval" | "exec" | "compile" | "__import__" => "it has no native equivalent",
        "iter" | "next" => "iterators are not supported; use a for loop",
        "divmod" => "use // and %",
        "pow" => "use **",
        "repr" | "ascii" | "format" => "use an f-string",
        "bytes" | "bytearray" | "complex" | "object" | "super" | "property" | "slice" | "memoryview" => "this type is not supported",
        "ord" | "chr" | "hex" | "oct" | "bin" | "hash" | "id" => "it is not supported",
        _ => return None,
    })
}

/// Globals the JavaScript side defines. Python code must not reach them: in
/// Python they would be a NameError.
const JS_GLOBALS: &[&str] = &["debug", "parseFloat", "parseInt", "isNaN", "isFinite", "Number", "String", "Boolean", "Error", "Array", "Object", "Math"];

/// Exception classes `raise` accepts.
const EXCEPTIONS: &[&str] = &[
    "Exception", "ValueError", "TypeError", "KeyError", "IndexError", "RuntimeError", "AssertionError", "ArithmeticError", "ZeroDivisionError",
    "OverflowError", "LookupError", "NotImplementedError", "AttributeError", "NameError",
];

/// Names of Python types whose attributes (`str.lower`) are not available.
const TYPE_NAMES: &[&str] = &["str", "int", "float", "bool", "list", "tuple", "dict", "set", "object"];

/// Expressions may nest this deep; deeper ones are refused rather than
/// risking the stack.
const MAX_NESTING: usize = 10_000;

fn math_function(name: &str) -> Option<PyMath> {
    use PyMath::*;
    Some(match name {
        "log" => Log,
        "log10" => Log10,
        "log2" => Log2,
        "sqrt" => Sqrt,
        "exp" => Exp,
        "floor" => Floor,
        "ceil" => Ceil,
        "fabs" => Fabs,
        "trunc" => Trunc,
        "isnan" => Isnan,
        "isinf" => Isinf,
        "pow" => Pow,
        _ => return None,
    })
}

/// What a comprehension produces.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Collect {
    List,
    Any,
    All,
}

#[derive(Default)]
struct Scope {
    slots: HashMap<String, u16>,
    n: u16,
}

impl Scope {
    fn add(&mut self, name: &str) -> u16 {
        if let Some(&s) = self.slots.get(name) {
            return s;
        }
        let s = self.n;
        self.slots.insert(name.to_string(), s);
        self.n += 1;
        s
    }
}

struct Lowerer<'g, 's> {
    globals: &'g mut Globals,
    source: &'s str,
    /// One scope per enclosing function, innermost last. Empty at module level.
    scopes: Vec<Scope>,
    /// `import math` was seen (always true for command-line expressions).
    math: bool,
    /// Current nesting of the expression being lowered.
    depth: usize,
}

fn syntax_error(source: &str, e: &rustpython_parser::ParseError) -> String {
    let offset = e.offset.to_usize().min(source.len());
    let line = source[..offset].matches('\n').count() + 1;
    format!("Python syntax error on line {line}: {}", e.error)
}

/// Parse a command-line expression.
pub fn parse_expression(source: &str, globals: &mut Globals) -> Res<Program> {
    let text = source.trim();
    let tree = ast::Expr::parse(text, "<expression>").map_err(|e| format!("{}\nexpression was:'{source}'", syntax_error(text, &e)))?;
    let mut lw = Lowerer { globals, source: text, scopes: Vec::new(), math: true, depth: 0 };
    let e = lw.expr(&tree)?;
    Ok(Program { body: vec![Stmt::Expr(e)], source: source.to_string() })
}

/// Parse a functions file.
pub fn parse_module(source: &str, globals: &mut Globals) -> Res<Program> {
    let tree = ast::Suite::parse(source, "<functions file>").map_err(|e| syntax_error(source, &e))?;
    let mut lw = Lowerer { globals, source, scopes: Vec::new(), math: false, depth: 0 };
    let mut body = Vec::new();
    for s in &tree {
        lw.stmt(s, &mut body)?;
    }
    Ok(Program { body, source: source.to_string() })
}

/// Names a function body assigns, which makes them local to it. Nested
/// functions, lambdas and comprehensions have their own scopes.
fn assigned_names(body: &[ast::Stmt], out: &mut Vec<String>) {
    fn target(t: &ast::Expr, out: &mut Vec<String>) {
        match t {
            ast::Expr::Name(n) => out.push(n.id.to_string()),
            ast::Expr::Tuple(t) => t.elts.iter().for_each(|e| target(e, out)),
            ast::Expr::List(l) => l.elts.iter().for_each(|e| target(e, out)),
            _ => {}
        }
    }
    for s in body {
        match s {
            ast::Stmt::Assign(a) => a.targets.iter().for_each(|t| target(t, out)),
            ast::Stmt::AugAssign(a) => target(&a.target, out),
            ast::Stmt::AnnAssign(a) => target(&a.target, out),
            ast::Stmt::For(f) => {
                target(&f.target, out);
                assigned_names(&f.body, out);
            }
            ast::Stmt::While(w) => assigned_names(&w.body, out),
            ast::Stmt::If(i) => {
                assigned_names(&i.body, out);
                assigned_names(&i.orelse, out);
            }
            ast::Stmt::FunctionDef(f) => out.push(f.name.to_string()),
            _ => {}
        }
    }
}

/// True when the expression is known to produce a boolean, so its truth
/// value needs no conversion.
fn is_boolean(e: &Expr) -> bool {
    use PyOp::*;
    matches!(e, Expr::Bool(_) | Expr::Py(Lt | Le | Gt | Ge | Eq | Ne | In | NotIn | IsNone | IsNotNone | Not | Truth, _))
}

fn truth(e: Expr) -> Expr {
    if is_boolean(&e) { e } else { Expr::Py(PyOp::Truth, vec![e]) }
}

fn assign(var: VarRef, value: Expr) -> Expr {
    Expr::Assign(Target::Var(var), None, Box::new(value))
}

impl Lowerer<'_, '_> {
    fn line(&self, at: usize) -> usize {
        self.source[..at.min(self.source.len())].matches('\n').count() + 1
    }

    fn unsupported<T>(&self, what: &str, node: &impl Ranged) -> Res<T> {
        let (start, end) = (node.start().to_usize(), node.end().to_usize().min(self.source.len()));
        let text: String = self.source.get(start..end).unwrap_or("").lines().next().unwrap_or("").chars().take(80).collect();
        Err(format!("line {}: not supported in slivar-rs Python ({what}): `{text}`", self.line(start)))
    }

    fn temp(&mut self) -> VarRef {
        match self.scopes.last_mut() {
            Some(scope) => {
                let slot = scope.n;
                scope.n += 1;
                VarRef::Local { depth: 0, slot }
            }
            None => VarRef::Global(self.globals.slot(&format!("$py{}", NEXT_TEMP.fetch_add(1, Ordering::Relaxed)))),
        }
    }

    fn local(&self, name: &str) -> Option<VarRef> {
        self.scopes.iter().rev().enumerate().find_map(|(depth, scope)| scope.slots.get(name).map(|&slot| VarRef::Local { depth: depth as u16, slot }))
    }

    /// Where a name is stored when assigned: the current function, or a global at module level.
    fn store(&mut self, name: &str, node: &impl Ranged) -> Res<VarRef> {
        // Inside a function a local name may shadow anything, as in Python.
        // At module level these names are resolved before user definitions,
        // so a definition there would be ignored.
        if self.scopes.is_empty() {
            if JS_GLOBALS.contains(&name) {
                return self.unsupported(&format!("'{name}' is defined by the JavaScript side and cannot be redefined at module level"), node);
            }
            if builtin(name).is_some() || rejected_builtin(name).is_some() || matches!(name, "math" | "dict") || EXCEPTIONS.contains(&name) {
                return self.unsupported(&format!("'{name}' is a built-in name and cannot be redefined at module level"), node);
            }
        }
        Ok(match self.scopes.last_mut() {
            Some(scope) => VarRef::Local { depth: 0, slot: scope.add(name) },
            None => VarRef::Global(self.globals.slot(name)),
        })
    }

    fn block(&mut self, body: &[ast::Stmt]) -> Res<Vec<Stmt>> {
        let mut out = Vec::new();
        for s in body {
            self.stmt(s, &mut out)?;
        }
        Ok(out)
    }

    /// Lower a `def` or `lambda`.
    fn function(&mut self, name: &str, args: &ast::Arguments, body: Result<&[ast::Stmt], &ast::Expr>, node: &impl Ranged) -> Res<Rc<FuncDef>> {
        if args.vararg.is_some() || args.kwarg.is_some() {
            return self.unsupported("*args and **kwargs", node);
        }
        if !args.kwonlyargs.is_empty() {
            return self.unsupported("keyword-only parameters", node);
        }
        let mut scope = Scope::default();
        let params: Vec<&ast::ArgWithDefault> = args.posonlyargs.iter().chain(&args.args).collect();
        for p in &params {
            if scope.slots.contains_key(p.def.arg.as_str()) {
                return self.unsupported("duplicate parameter name", node);
            }
            scope.add(p.def.arg.as_str());
        }
        let required = params.iter().filter(|p| p.default.is_none()).count();
        if let Ok(statements) = body {
            let mut names = Vec::new();
            assigned_names(statements, &mut names);
            for n in names {
                scope.add(&n);
            }
        }
        self.scopes.push(scope);
        let mut lowered = Vec::new();
        let mut build = || -> Res<()> {
            // A parameter left out by the caller takes its default.
            for (i, p) in params.iter().enumerate() {
                if let Some(default) = &p.default {
                    let value = self.constant_default(default)?;
                    let var = VarRef::Local { depth: 0, slot: i as u16 };
                    let missing = Expr::Binary(BinOp::StrictEq, Box::new(Expr::Var(var)), Box::new(Expr::Undefined));
                    lowered.push(Stmt::If(missing, vec![Stmt::Expr(assign(var, value))], Vec::new()));
                }
            }
            match body {
                Ok(statements) => {
                    for s in statements {
                        self.stmt(s, &mut lowered)?;
                    }
                }
                Err(e) => {
                    let value = self.expr(e)?;
                    lowered.push(Stmt::Return(Some(value)));
                }
            }
            Ok(())
        };
        let result = build();
        let scope = self.scopes.pop().expect("scope pushed above");
        result?;
        Ok(Rc::new(FuncDef { name: Rc::from(name), n_params: params.len(), n_slots: usize::from(scope.n), body: lowered, arity: Some((required, params.len())), self_slot: None }))
    }

    /// Default values are evaluated when the function is called, so only
    /// constants are accepted: for them the moment makes no difference.
    fn constant_default(&mut self, e: &ast::Expr) -> Res<Expr> {
        match e {
            ast::Expr::Constant(_) => self.expr(e),
            ast::Expr::UnaryOp(u) if matches!(u.op, ast::UnaryOp::USub) && matches!(&*u.operand, ast::Expr::Constant(_)) => self.expr(e),
            other => self.unsupported("a default value that is not a constant (use None and set it inside the function)", other),
        }
    }

    /// `target = value`, where the target may be a name, `x[i]`, or a tuple.
    fn assign_to(&mut self, target: &ast::Expr, value: Expr, out: &mut Vec<Stmt>) -> Res<()> {
        match target {
            ast::Expr::Name(n) => {
                let var = self.store(n.id.as_str(), n)?;
                out.push(Stmt::Expr(assign(var, value)));
            }
            ast::Expr::Subscript(s) => {
                if matches!(&*s.slice, ast::Expr::Slice(_)) {
                    return self.unsupported("assigning to a slice", target);
                }
                let (obj, key) = (self.expr(&s.value)?, self.expr(&s.slice)?);
                out.push(Stmt::Expr(Expr::Assign(Target::PyIndex(Box::new(obj), Box::new(key)), None, Box::new(value))));
            }
            ast::Expr::Tuple(ast::ExprTuple { elts, .. }) | ast::Expr::List(ast::ExprList { elts, .. }) => {
                if elts.iter().any(|e| matches!(e, ast::Expr::Starred(_))) {
                    return self.unsupported("starred assignment", target);
                }
                let tmp = self.temp();
                out.push(Stmt::Expr(assign(tmp, Expr::Py(PyOp::Unpack(elts.len() as u16), vec![value]))));
                for (i, e) in elts.iter().enumerate() {
                    let item = Expr::Py(PyOp::Index, vec![Expr::Var(tmp), Expr::Num(i as f64)]);
                    self.assign_to(e, item, out)?;
                }
            }
            ast::Expr::Attribute(_) => return self.unsupported("assigning to an attribute", target),
            other => return self.unsupported("this assignment target", other),
        }
        Ok(())
    }

    fn binary_op(&self, op: &ast::Operator, node: &impl Ranged) -> Res<PyOp> {
        Ok(match op {
            ast::Operator::Add => PyOp::Add,
            ast::Operator::Sub => PyOp::Sub,
            ast::Operator::Mult => PyOp::Mul,
            ast::Operator::Div => PyOp::Div,
            ast::Operator::FloorDiv => PyOp::FloorDiv,
            ast::Operator::Mod => PyOp::Mod,
            ast::Operator::Pow => PyOp::Pow,
            _ => return self.unsupported("bitwise and matrix operators", node),
        })
    }

    fn stmt(&mut self, s: &ast::Stmt, out: &mut Vec<Stmt>) -> Res<()> {
        self.depth += 1;
        if self.depth > MAX_NESTING {
            return self.unsupported("statements nested this deep (a very long elif chain?)", s);
        }
        let result = self.stmt_inner(s, out);
        self.depth -= 1;
        result
    }

    fn stmt_inner(&mut self, s: &ast::Stmt, out: &mut Vec<Stmt>) -> Res<()> {
        match s {
            ast::Stmt::FunctionDef(f) => {
                if !f.decorator_list.is_empty() {
                    return self.unsupported("decorators", s);
                }
                let var = self.store(f.name.as_str(), s)?;
                let def = self.function(f.name.as_str(), &f.args, Ok(&f.body), s)?;
                out.push(Stmt::Expr(assign(var, Expr::Function(def))));
            }
            ast::Stmt::Return(r) => {
                if self.scopes.is_empty() {
                    return self.unsupported("'return' outside a function", s);
                }
                let value = match &r.value {
                    Some(v) => self.expr(v)?,
                    None => Expr::Null,
                };
                out.push(Stmt::Return(Some(value)));
            }
            ast::Stmt::Assign(a) => {
                let value = self.expr(&a.value)?;
                if let [target] = a.targets.as_slice() {
                    self.assign_to(target, value, out)?;
                } else {
                    // a = b = value
                    let tmp = self.temp();
                    out.push(Stmt::Expr(assign(tmp, value)));
                    for target in &a.targets {
                        self.assign_to(target, Expr::Var(tmp), out)?;
                    }
                }
            }
            ast::Stmt::AnnAssign(a) => {
                if let Some(v) = &a.value {
                    let value = self.expr(v)?;
                    self.assign_to(&a.target, value, out)?;
                }
            }
            ast::Stmt::AugAssign(a) => {
                let op = match self.binary_op(&a.op, s)? {
                    PyOp::Add => PyOp::IAdd,
                    PyOp::Mul => PyOp::IMul,
                    other => other,
                };
                let value = self.expr(&a.value)?;
                match &*a.target {
                    ast::Expr::Name(n) => {
                        let current = self.expr(&a.target)?;
                        let var = self.store(n.id.as_str(), n)?;
                        out.push(Stmt::Expr(assign(var, Expr::Py(op, vec![current, value]))));
                    }
                    ast::Expr::Subscript(sub) if !matches!(&*sub.slice, ast::Expr::Slice(_)) => {
                        // Evaluate the object and the key once.
                        let (obj, key) = (self.temp(), self.temp());
                        let (o, k) = (self.expr(&sub.value)?, self.expr(&sub.slice)?);
                        out.push(Stmt::Expr(assign(obj, o)));
                        out.push(Stmt::Expr(assign(key, k)));
                        let current = Expr::Py(PyOp::Index, vec![Expr::Var(obj), Expr::Var(key)]);
                        let target = Target::PyIndex(Box::new(Expr::Var(obj)), Box::new(Expr::Var(key)));
                        out.push(Stmt::Expr(Expr::Assign(target, None, Box::new(Expr::Py(op, vec![current, value])))));
                    }
                    other => return self.unsupported("this augmented assignment target", other),
                }
            }
            ast::Stmt::For(f) => {
                if !f.orelse.is_empty() {
                    return self.unsupported("'else' on a for loop", s);
                }
                let iter = Expr::Py(PyOp::Iter, vec![self.expr(&f.iter)?]);
                let mut body = Vec::new();
                let var = match &*f.target {
                    ast::Expr::Name(n) => self.store(n.id.as_str(), n)?,
                    target => {
                        let tmp = self.temp();
                        self.assign_to(target, Expr::Var(tmp), &mut body)?;
                        tmp
                    }
                };
                for b in &f.body {
                    self.stmt(b, &mut body)?;
                }
                out.push(Stmt::ForOf { var, iter, body });
            }
            ast::Stmt::While(w) => {
                if !w.orelse.is_empty() {
                    return self.unsupported("'else' on a while loop", s);
                }
                let test = truth(self.expr(&w.test)?);
                out.push(Stmt::While(test, self.block(&w.body)?));
            }
            ast::Stmt::If(i) => {
                let test = truth(self.expr(&i.test)?);
                let (then, otherwise) = (self.block(&i.body)?, self.block(&i.orelse)?);
                out.push(Stmt::If(test, then, otherwise));
            }
            ast::Stmt::Expr(e) => {
                // A string on its own is a docstring.
                if !matches!(&*e.value, ast::Expr::Constant(c) if matches!(c.value, ast::Constant::Str(_))) {
                    out.push(Stmt::Expr(self.expr(&e.value)?));
                }
            }
            ast::Stmt::Pass(_) => {}
            ast::Stmt::Break(_) => out.push(Stmt::Break),
            ast::Stmt::Continue(_) => out.push(Stmt::Continue),
            ast::Stmt::Raise(r) => {
                if r.cause.is_some() {
                    return self.unsupported("'raise ... from ...'", s);
                }
                let form = "this form of 'raise' (use `raise ValueError(\"message\")` with a built-in exception)";
                let class = |n: &ast::ExprName| EXCEPTIONS.contains(&n.id.as_str()) && self.local(n.id.as_str()).is_none();
                let message = match r.exc.as_deref() {
                    Some(ast::Expr::Name(n)) if class(n) => Expr::Str(Rc::from(n.id.as_str())),
                    Some(ast::Expr::Call(c)) => match (&*c.func, c.args.as_slice(), c.keywords.is_empty()) {
                        (ast::Expr::Name(n), [], true) if class(n) => Expr::Str(Rc::from(n.id.as_str())),
                        (ast::Expr::Name(n), [arg], true) if class(n) => Expr::Py(PyOp::Concat, vec![Expr::Str(Rc::from(format!("{}: ", n.id))), self.expr(arg)?]),
                        _ => return self.unsupported(form, s),
                    },
                    _ => return self.unsupported(form, s),
                };
                out.push(Stmt::Throw(message));
            }
            ast::Stmt::Assert(a) => {
                let failed = Expr::Py(PyOp::Not, vec![self.expr(&a.test)?]);
                let message = match &a.msg {
                    Some(m) => Expr::Py(PyOp::Concat, vec![Expr::Str(Rc::from("AssertionError: ")), self.expr(m)?]),
                    None => Expr::Str(Rc::from("AssertionError")),
                };
                out.push(Stmt::If(failed, vec![Stmt::Throw(message)], Vec::new()));
            }
            ast::Stmt::Import(i) => {
                for alias in &i.names {
                    if alias.name.as_str() != "math" || alias.asname.is_some() {
                        return self.unsupported("import (only `import math` is available)", s);
                    }
                }
                if !self.scopes.is_empty() {
                    return self.unsupported("import inside a function (put `import math` at the top of the file)", s);
                }
                self.math = true;
            }
            ast::Stmt::ImportFrom(_) => return self.unsupported("import (only `import math` is available)", s),
            ast::Stmt::ClassDef(_) => return self.unsupported("classes", s),
            ast::Stmt::Try(_) | ast::Stmt::TryStar(_) => return self.unsupported("try/except", s),
            ast::Stmt::With(_) | ast::Stmt::AsyncWith(_) => return self.unsupported("with", s),
            ast::Stmt::Match(_) => return self.unsupported("match", s),
            ast::Stmt::Global(_) | ast::Stmt::Nonlocal(_) => return self.unsupported("global and nonlocal", s),
            ast::Stmt::Delete(_) => return self.unsupported("del", s),
            ast::Stmt::AsyncFunctionDef(_) | ast::Stmt::AsyncFor(_) => return self.unsupported("async", s),
            ast::Stmt::TypeAlias(_) => return self.unsupported("type aliases", s),
        }
        Ok(())
    }

    fn exprs(&mut self, items: &[ast::Expr]) -> Res<Vec<Expr>> {
        items.iter().map(|e| self.expr(e)).collect()
    }

    /// `[elt for target in iter if cond ...]` becomes a function that builds
    /// the list, called at once. Its loop variables are its own.
    fn comprehension(&mut self, elt: &ast::Expr, generators: &[ast::Comprehension], node: &impl Ranged) -> Res<Expr> {
        self.comprehension_as(Collect::List, elt, generators, node)
    }

    fn comprehension_as(&mut self, mode: Collect, elt: &ast::Expr, generators: &[ast::Comprehension], node: &impl Ranged) -> Res<Expr> {
        if generators.iter().any(|g| g.is_async) {
            return self.unsupported("async comprehensions", node);
        }
        if generators.len() > 100 {
            return self.unsupported("a comprehension with more than 100 'for' clauses", node);
        }
        // As in Python, the first iterable belongs to the enclosing scope
        // (`[x for x in x]` reads the outer x); it is passed in as an argument.
        let first = Expr::Py(PyOp::Iter, vec![self.expr(&generators[0].iter)?]);
        let mut scope = Scope::default();
        scope.add("$first");
        let mut names = Vec::new();
        for g in generators {
            let target = ast::Stmt::Assign(ast::StmtAssign { range: g.target.range(), targets: vec![g.target.clone()], value: Box::new(g.target.clone()), type_comment: None });
            assigned_names(std::slice::from_ref(&target), &mut names);
        }
        for n in &names {
            scope.add(n);
        }
        self.scopes.push(scope);
        let result = self.comprehension_body(mode, elt, generators);
        let scope = self.scopes.pop().expect("scope pushed above");
        let body = result?;
        let def = FuncDef { name: Rc::from("<comprehension>"), n_params: 1, n_slots: usize::from(scope.n), body, arity: Some((1, 1)), self_slot: None };
        Ok(Expr::Call(Box::new(Expr::Function(Rc::new(def))), vec![first]))
    }

    fn comprehension_body(&mut self, mode: Collect, elt: &ast::Expr, generators: &[ast::Comprehension]) -> Res<Vec<Stmt>> {
        let acc = self.temp();
        // Loops are built from the innermost outwards.
        let mut loops: Vec<(VarRef, Expr, Vec<Stmt>, Vec<Expr>)> = Vec::new();
        for (i, g) in generators.iter().enumerate() {
            let iter = if i == 0 { Expr::Var(VarRef::Local { depth: 0, slot: 0 }) } else { Expr::Py(PyOp::Iter, vec![self.expr(&g.iter)?]) };
            let mut prefix = Vec::new();
            let var = match &g.target {
                ast::Expr::Name(n) => self.store(n.id.as_str(), n)?,
                target => {
                    let tmp = self.temp();
                    self.assign_to(target, Expr::Var(tmp), &mut prefix)?;
                    tmp
                }
            };
            let conditions = g.ifs.iter().map(|c| self.expr(c).map(truth)).collect::<Res<Vec<_>>>()?;
            loops.push((var, iter, prefix, conditions));
        }
        let item = self.expr(elt)?;
        let mut inner = match mode {
            Collect::List => vec![Stmt::Expr(Expr::PyMethod(Box::new(Expr::Var(acc)), Rc::from("append"), vec![item]))],
            // any() and all() stop at the first item that decides the answer,
            // so later items are never evaluated.
            Collect::Any => vec![Stmt::If(truth(item), vec![Stmt::Return(Some(Expr::Bool(true)))], Vec::new())],
            Collect::All => vec![Stmt::If(Expr::Py(PyOp::Not, vec![item]), vec![Stmt::Return(Some(Expr::Bool(false)))], Vec::new())],
        };
        for (var, iter, mut body, conditions) in loops.into_iter().rev() {
            for c in conditions.into_iter().rev() {
                inner = vec![Stmt::If(c, inner, Vec::new())];
            }
            body.extend(inner);
            inner = vec![Stmt::ForOf { var, iter, body }];
        }
        let mut out = Vec::new();
        if mode == Collect::List {
            out.push(Stmt::Expr(assign(acc, Expr::Array(Vec::new()))));
        }
        out.extend(inner);
        out.push(Stmt::Return(Some(match mode {
            Collect::List => Expr::Var(acc),
            Collect::Any => Expr::Bool(false),
            Collect::All => Expr::Bool(true),
        })));
        Ok(out)
    }

    /// An argument that may be a generator expression (`any(x > 1 for x in xs)`):
    /// it is built as a list.
    fn iterable_arg(&mut self, e: &ast::Expr) -> Res<Expr> {
        match e {
            ast::Expr::GeneratorExp(g) => self.comprehension(&g.elt, &g.generators, e),
            other => self.expr(other),
        }
    }

    fn keyword<'a>(&self, c: &'a ast::ExprCall, allowed: &[&str]) -> Res<HashMap<&'a str, &'a ast::Expr>> {
        let mut out = HashMap::new();
        for k in &c.keywords {
            let Some(name) = &k.arg else { return self.unsupported("** in a call", c) };
            if !allowed.contains(&name.as_str()) {
                let hint = if allowed.is_empty() { "pass arguments by position".to_string() } else { format!("only {} can be given by name here", allowed.join(", ")) };
                return self.unsupported(&format!("keyword argument '{name}': {hint}"), c);
            }
            out.insert(name.as_str(), &k.value);
        }
        Ok(out)
    }

    fn call(&mut self, c: &ast::ExprCall) -> Res<Expr> {
        if c.args.iter().any(|a| matches!(a, ast::Expr::Starred(_))) {
            return self.unsupported("* in a call", c);
        }
        match &*c.func {
            ast::Expr::Name(n) if self.local(n.id.as_str()).is_none() => {
                let name = n.id.as_str();
                if let Some(b) = builtin(name) {
                    return self.builtin_call(b, name, c);
                }
                if name == "dict" && c.args.is_empty() && c.keywords.is_empty() {
                    return Ok(Expr::Object(Vec::new()));
                }
                if name == "dict" {
                    return self.unsupported("dict() with arguments (use a {\"key\": value} literal)", c);
                }
                if let Some(hint) = rejected_builtin(name) {
                    return self.unsupported(&format!("{name}(): {hint}"), c);
                }
                if JS_GLOBALS.contains(&name) {
                    return self.unsupported(&format!("'{name}', which belongs to JavaScript"), c);
                }
                if EXCEPTIONS.contains(&name) {
                    return self.unsupported("an exception outside 'raise'", c);
                }
                self.keyword(c, &[])?;
                Ok(Expr::Call(Box::new(Expr::PyGlobal(self.globals.slot(name))), self.exprs(&c.args)?))
            }
            ast::Expr::Attribute(a) => {
                let attr = a.attr.as_str();
                if matches!(&*a.value, ast::Expr::Name(n) if n.id.as_str() == "math" && self.local("math").is_none()) {
                    if !self.math {
                        return self.unsupported("math without `import math` at the top of the file", c);
                    }
                    let Some(f) = math_function(attr) else {
                        return self.unsupported(&format!("math.{attr}"), c);
                    };
                    self.keyword(c, &[])?;
                    return Ok(Expr::Py(PyOp::Math(f), self.exprs(&c.args)?));
                }
                if !METHODS.contains(&attr) {
                    return self.unsupported(&format!("the method .{attr}()"), c);
                }
                if matches!(&*a.value, ast::Expr::Name(n) if TYPE_NAMES.contains(&n.id.as_str()) && self.local(n.id.as_str()).is_none()) {
                    return self.unsupported("a method called on a type (call it on the value: s.lower())", c);
                }
                let obj = self.expr(&a.value)?;
                let args = match attr {
                    "sort" => {
                        if !c.args.is_empty() {
                            return self.unsupported("positional arguments to .sort()", c);
                        }
                        let kw = self.keyword(c, &["key", "reverse"])?;
                        vec![self.optional(kw.get("key"), Expr::Null)?, self.optional(kw.get("reverse"), Expr::Bool(false))?]
                    }
                    "split" | "rsplit" => {
                        let kw = self.keyword(c, &["sep", "maxsplit"])?;
                        let mut args = self.exprs(&c.args)?;
                        if kw.contains_key("sep") && !args.is_empty() || kw.contains_key("maxsplit") && args.len() > 1 {
                            return self.unsupported("an argument given both by position and by name", c);
                        }
                        if !kw.is_empty() {
                            if args.is_empty() {
                                args.push(self.optional(kw.get("sep"), Expr::Null)?);
                            }
                            if let Some(m) = kw.get("maxsplit") {
                                args.push(self.expr(m)?);
                            }
                        }
                        args
                    }
                    "join" | "extend" => {
                        self.keyword(c, &[])?;
                        c.args.iter().map(|e| self.iterable_arg(e)).collect::<Res<Vec<_>>>()?
                    }
                    _ => {
                        self.keyword(c, &[])?;
                        self.exprs(&c.args)?
                    }
                };
                if let Some((min, max)) = super::pyrt::method_arguments(attr) {
                    if args.len() < min || args.len() > max {
                        let expected = if min == max { format!("{max}") } else { format!("{min} to {max}") };
                        return self.unsupported(&format!(".{attr}() with {} argument(s) (it takes {expected} here)", args.len()), c);
                    }
                }
                Ok(Expr::PyMethod(Box::new(obj), Rc::from(attr), args))
            }
            other => {
                self.keyword(c, &[])?;
                let callee = self.expr(other)?;
                Ok(Expr::Call(Box::new(callee), self.exprs(&c.args)?))
            }
        }
    }

    fn optional(&mut self, e: Option<&&ast::Expr>, default: Expr) -> Res<Expr> {
        match e {
            Some(e) => self.expr(e),
            None => Ok(default),
        }
    }

    fn builtin_call(&mut self, b: PyBuiltin, name: &str, c: &ast::ExprCall) -> Res<Expr> {
        use PyBuiltin::*;
        if let (Any | All, [ast::Expr::GeneratorExp(g)], true) = (b, c.args.as_slice(), c.keywords.is_empty()) {
            return self.comprehension_as(if b == Any { Collect::Any } else { Collect::All }, &g.elt, &g.generators, c);
        }
        let takes_iterable = matches!(b, Any | All | Sum | Min | Max | Sorted | List | Len | Reversed | Enumerate);
        let mut args = Vec::new();
        for (i, a) in c.args.iter().enumerate() {
            args.push(if takes_iterable && i == 0 { self.iterable_arg(a)? } else { self.expr(a)? });
        }
        match b {
            Sorted => {
                if args.len() != 1 {
                    return self.unsupported("sorted() takes one positional argument", c);
                }
                let kw = self.keyword(c, &["key", "reverse"])?;
                args.push(self.optional(kw.get("key"), Expr::Null)?);
                args.push(self.optional(kw.get("reverse"), Expr::Bool(false))?);
            }
            Round => {
                let kw = self.keyword(c, &["ndigits"])?;
                if let Some(n) = kw.get("ndigits") {
                    if args.len() != 1 {
                        return self.unsupported("an argument given both by position and by name", c);
                    }
                    args.push(self.expr(n)?);
                }
            }
            Enumerate | Sum => {
                let kw = self.keyword(c, &["start"])?;
                if let Some(n) = kw.get("start") {
                    if args.len() != 1 {
                        return self.unsupported("an argument given both by position and by name", c);
                    }
                    args.push(self.expr(n)?);
                }
            }
            Min | Max if !c.keywords.is_empty() => return self.unsupported(&format!("keyword arguments to {name}() (sort with sorted(..., key=...) and take the first item)"), c),
            Int | Float | Str | Bool | Len | Abs | Any | All | Reversed | List if args.len() > 1 => return self.unsupported(&format!("{name}() with more than one argument"), c),
            _ => {
                self.keyword(c, &[])?;
            }
        }
        Ok(Expr::Py(PyOp::Call(b), args))
    }

    fn compare(&mut self, op: &ast::CmpOp, left: Expr, right_node: &ast::Expr, right: Expr, node: &impl Ranged) -> Res<Expr> {
        let py = match op {
            ast::CmpOp::Eq => PyOp::Eq,
            ast::CmpOp::NotEq => PyOp::Ne,
            ast::CmpOp::Lt => PyOp::Lt,
            ast::CmpOp::LtE => PyOp::Le,
            ast::CmpOp::Gt => PyOp::Gt,
            ast::CmpOp::GtE => PyOp::Ge,
            ast::CmpOp::In => PyOp::In,
            ast::CmpOp::NotIn => PyOp::NotIn,
            ast::CmpOp::Is | ast::CmpOp::IsNot => {
                if !matches!(right_node, ast::Expr::Constant(c) if matches!(c.value, ast::Constant::None)) {
                    return self.unsupported("'is' with anything but None (use ==)", node);
                }
                return Ok(Expr::Py(if matches!(op, ast::CmpOp::Is) { PyOp::IsNone } else { PyOp::IsNotNone }, vec![left]));
            }
        };
        Ok(Expr::Py(py, vec![left, right]))
    }

    fn expr(&mut self, e: &ast::Expr) -> Res<Expr> {
        self.depth += 1;
        if self.depth > MAX_NESTING {
            return self.unsupported("an expression nested this deep", e);
        }
        let result = self.expr_inner(e);
        self.depth -= 1;
        result
    }

    fn expr_inner(&mut self, e: &ast::Expr) -> Res<Expr> {
        Ok(match e {
            ast::Expr::Constant(c) => match &c.value {
                ast::Constant::None => Expr::Null,
                ast::Constant::Bool(b) => Expr::Bool(*b),
                ast::Constant::Str(s) => Expr::Str(Rc::from(s.as_str())),
                ast::Constant::Float(f) => Expr::Num(*f),
                ast::Constant::Int(i) => {
                    let text = i.to_string();
                    let exact = text.trim_start_matches('-').parse::<u64>().is_ok_and(|v| v <= MAX_SAFE_INT);
                    let n: f64 = text.parse().unwrap_or(f64::INFINITY);
                    if !exact {
                        return self.unsupported("an integer beyond 2**53 (numbers are 64-bit floats)", e);
                    }
                    Expr::Num(n)
                }
                ast::Constant::Bytes(_) => return self.unsupported("bytes", e),
                ast::Constant::Complex { .. } => return self.unsupported("complex numbers", e),
                ast::Constant::Ellipsis => return self.unsupported("...", e),
                ast::Constant::Tuple(_) => return self.unsupported("this constant", e),
            },
            ast::Expr::Name(n) => {
                let name = n.id.as_str();
                if let Some(var) = self.local(name) {
                    return Ok(Expr::Var(var));
                }
                if let Some(b) = builtin(name) {
                    // A built-in used as a value, as in sorted(xs, key=len).
                    if !matches!(b, PyBuiltin::Len | PyBuiltin::Abs | PyBuiltin::Str | PyBuiltin::Int | PyBuiltin::Float | PyBuiltin::Bool) {
                        return self.unsupported(&format!("{name} used as a value (wrap it in a lambda)"), e);
                    }
                    let body = vec![Stmt::Return(Some(Expr::Py(PyOp::Call(b), vec![Expr::Var(VarRef::Local { depth: 0, slot: 0 })])))];
                    return Ok(Expr::Function(Rc::new(FuncDef { name: Rc::from(name), n_params: 1, n_slots: 1, body, arity: Some((1, 1)), self_slot: None })));
                }
                if name == "math" {
                    return self.unsupported("the math module as a value", e);
                }
                if JS_GLOBALS.contains(&name) {
                    return self.unsupported(&format!("'{name}', which belongs to JavaScript"), e);
                }
                if EXCEPTIONS.contains(&name) {
                    return self.unsupported("an exception class as a value", e);
                }
                Expr::PyGlobal(self.globals.slot(name))
            }
            ast::Expr::BoolOp(b) => {
                if b.values.len() > MAX_NESTING {
                    return self.unsupported("an and/or chain this long", e);
                }
                let mut values = self.exprs(&b.values)?;
                let mut out = values.pop().expect("a boolean operation has operands");
                while let Some(left) = values.pop() {
                    out = match b.op {
                        ast::BoolOp::And => Expr::PyAnd(Box::new(left), Box::new(out)),
                        ast::BoolOp::Or => Expr::PyOr(Box::new(left), Box::new(out)),
                    };
                }
                out
            }
            ast::Expr::UnaryOp(u) => {
                let operand = self.expr(&u.operand)?;
                match (&u.op, operand) {
                    (ast::UnaryOp::Not, x) => Expr::Py(PyOp::Not, vec![x]),
                    // An integer has no negative zero.
                    (ast::UnaryOp::USub, Expr::Num(n)) => Expr::Num(if n == 0.0 && matches!(&*u.operand, ast::Expr::Constant(c) if matches!(c.value, ast::Constant::Int(_))) { 0.0 } else { -n }),
                    (ast::UnaryOp::USub, x) => Expr::Py(PyOp::Neg, vec![x]),
                    (ast::UnaryOp::UAdd, x) => Expr::Py(PyOp::Pos, vec![x]),
                    (ast::UnaryOp::Invert, _) => return self.unsupported("the ~ operator", e),
                }
            }
            ast::Expr::BinOp(b) => {
                let op = self.binary_op(&b.op, e)?;
                if op == PyOp::Mod && matches!(&*b.left, ast::Expr::JoinedStr(_) | ast::Expr::Constant(ast::ExprConstant { value: ast::Constant::Str(_), .. })) {
                    return self.unsupported("'%' string formatting (use an f-string)", e);
                }
                Expr::Py(op, vec![self.expr(&b.left)?, self.expr(&b.right)?])
            }
            ast::Expr::Compare(c) => {
                let left = self.expr(&c.left)?;
                if let ([op], [right]) = (c.ops.as_slice(), c.comparators.as_slice()) {
                    let r = self.expr(right)?;
                    return self.compare(op, left, right, r, e);
                }
                if c.ops.len() > MAX_NESTING {
                    return self.unsupported("a comparison chain this long", e);
                }
                // a < b < c: each middle operand is evaluated once.
                let mut parts = Vec::new();
                let mut left = left;
                for (i, (op, right)) in c.ops.iter().zip(&c.comparators).enumerate() {
                    let r = self.expr(right)?;
                    if matches!(op, ast::CmpOp::Is | ast::CmpOp::IsNot) {
                        // The right side is the constant None: nothing to keep.
                        parts.push(self.compare(op, left, right, r, e)?);
                        left = Expr::Null;
                        continue;
                    }
                    if i + 1 < c.ops.len() {
                        let tmp = self.temp();
                        parts.push(self.compare(op, left, right, assign(tmp, r), e)?);
                        left = Expr::Var(tmp);
                    } else {
                        parts.push(self.compare(op, left, right, r, e)?);
                        break;
                    }
                }
                let mut out = parts.pop().expect("a comparison has operands");
                while let Some(p) = parts.pop() {
                    out = Expr::PyAnd(Box::new(p), Box::new(out));
                }
                out
            }
            ast::Expr::IfExp(i) => {
                let test = truth(self.expr(&i.test)?);
                Expr::Cond(Box::new(test), Box::new(self.expr(&i.body)?), Box::new(self.expr(&i.orelse)?))
            }
            ast::Expr::Lambda(l) => Expr::Function(self.function("<lambda>", &l.args, Err(&l.body), e)?),
            ast::Expr::Dict(d) => {
                if d.keys.len() > 50_000 {
                    return self.unsupported("a dictionary with more than 50,000 keys", e);
                }
                let mut props = Vec::new();
                let mut seen = std::collections::HashSet::new();
                for (k, v) in d.keys.iter().zip(&d.values) {
                    let Some(ast::Expr::Constant(ast::ExprConstant { value: ast::Constant::Str(key), .. })) = k else {
                        return self.unsupported("a dictionary key that is not a string literal (add it with d[key] = value)", e);
                    };
                    if !seen.insert(key.as_str()) {
                        return self.unsupported("the same dictionary key twice", e);
                    }
                    props.push((Rc::from(key.as_str()), self.expr(v)?));
                }
                Expr::Object(props)
            }
            ast::Expr::List(ast::ExprList { elts, .. }) | ast::Expr::Tuple(ast::ExprTuple { elts, .. }) => {
                if elts.iter().any(|x| matches!(x, ast::Expr::Starred(_))) {
                    return self.unsupported("* inside a list", e);
                }
                Expr::Array(self.exprs(elts)?)
            }
            ast::Expr::ListComp(l) => self.comprehension(&l.elt, &l.generators, e)?,
            ast::Expr::GeneratorExp(_) => return self.unsupported("a generator expression here (write a list comprehension, with [ ])", e),
            ast::Expr::Call(c) => self.call(c)?,
            ast::Expr::Attribute(a) => {
                if matches!(&*a.value, ast::Expr::Name(n) if n.id.as_str() == "math" && self.local("math").is_none()) {
                    if !self.math {
                        return self.unsupported("math without `import math` at the top of the file", e);
                    }
                    return Ok(Expr::Num(match a.attr.as_str() {
                        "pi" => std::f64::consts::PI,
                        "e" => std::f64::consts::E,
                        "inf" => f64::INFINITY,
                        "nan" => f64::NAN,
                        other => return self.unsupported(&format!("math.{other}"), e),
                    }));
                }
                if matches!(&*a.value, ast::Expr::Name(n) if TYPE_NAMES.contains(&n.id.as_str()) && self.local(n.id.as_str()).is_none()) {
                    return self.unsupported(&format!("{}.{} (use a lambda)", match &*a.value { ast::Expr::Name(n) => n.id.as_str(), _ => "" }, a.attr), e);
                }
                Expr::PyAttr(Box::new(self.expr(&a.value)?), Rc::from(a.attr.as_str()))
            }
            ast::Expr::Subscript(s) => {
                let obj = self.expr(&s.value)?;
                match &*s.slice {
                    ast::Expr::Slice(sl) => {
                        if sl.step.is_some() {
                            return self.unsupported("a slice with a step", e);
                        }
                        let bound = |lw: &mut Self, b: &Option<Box<ast::Expr>>| match b {
                            Some(x) => lw.expr(x),
                            None => Ok(Expr::Null),
                        };
                        let (lower, upper) = (bound(self, &sl.lower)?, bound(self, &sl.upper)?);
                        Expr::Py(PyOp::Slice, vec![obj, lower, upper])
                    }
                    key => Expr::Py(PyOp::Index, vec![obj, self.expr(key)?]),
                }
            }
            ast::Expr::JoinedStr(j) => {
                let mut parts = Vec::new();
                for v in &j.values {
                    parts.push(match v {
                        ast::Expr::FormattedValue(f) => self.formatted(f, e)?,
                        other => self.expr(other)?,
                    });
                }
                match parts.len() {
                    0 => Expr::Str(Rc::from("")),
                    1 if matches!(parts[0], Expr::Str(_)) => parts.remove(0),
                    _ => Expr::Py(PyOp::Concat, parts),
                }
            }
            ast::Expr::FormattedValue(f) => self.formatted(f, e)?,
            ast::Expr::NamedExpr(_) => return self.unsupported("the := operator", e),
            ast::Expr::Set(_) | ast::Expr::SetComp(_) => return self.unsupported("sets", e),
            ast::Expr::DictComp(_) => return self.unsupported("dictionary comprehensions", e),
            ast::Expr::Await(_) => return self.unsupported("await", e),
            ast::Expr::Yield(_) | ast::Expr::YieldFrom(_) => return self.unsupported("generators (yield)", e),
            ast::Expr::Starred(_) => return self.unsupported("*", e),
            ast::Expr::Slice(_) => return self.unsupported("a slice outside [ ]", e),
        })
    }

    /// One `{value!r:spec}` of an f-string.
    fn formatted(&mut self, f: &ast::ExprFormattedValue, node: &impl Ranged) -> Res<Expr> {
        let value = self.expr(&f.value)?;
        let value = match f.conversion {
            ast::ConversionFlag::None => value,
            ast::ConversionFlag::Str => Expr::Py(PyOp::Str, vec![value]),
            ast::ConversionFlag::Repr => Expr::Py(PyOp::Repr, vec![value]),
            ast::ConversionFlag::Ascii => return self.unsupported("the !a conversion", node),
        };
        let spec = match f.format_spec.as_deref() {
            None => None,
            Some(ast::Expr::JoinedStr(j)) => match j.values.as_slice() {
                [] => None,
                [ast::Expr::Constant(ast::ExprConstant { value: ast::Constant::Str(s), .. })] => Some(s.clone()),
                _ => return self.unsupported("a format specification that contains { }", node),
            },
            Some(_) => return self.unsupported("this format specification", node),
        };
        if let Some(s) = &spec {
            if let Err(what) = super::pyrt::parse_spec(s) {
                return self.unsupported(&what, node);
            }
        }
        Ok(match spec {
            Some(s) if !s.is_empty() => Expr::PyFormat(Box::new(value), Rc::from(s.as_str())),
            _ => Expr::Py(PyOp::Str, vec![value]),
        })
    }
}
