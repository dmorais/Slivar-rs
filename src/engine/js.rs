//! JavaScript front end: parse with oxc, then lower the syntax tree to the
//! shared IR. Syntax outside the supported subset is rejected here, at load
//! time, with the offending source text in the message.

use super::ir::*;
use oxc_allocator::Allocator;
use oxc_ast::ast as js;
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
use oxc_syntax::operator::{AssignmentOperator, BinaryOperator, LogicalOperator, UnaryOperator, UpdateOperator};
use std::collections::HashMap;
use std::rc::Rc;

type Res<T> = Result<T, String>;

struct Lowerer<'g, 's> {
    globals: &'g mut Globals,
    source: &'s str,
    /// Upstream compiles command-line expressions in strict mode and loads
    /// function files in sloppy mode.
    strict: bool,
    /// One map of name -> slot per enclosing function, innermost last.
    scopes: Vec<HashMap<String, u16>>,
}

pub fn parse_program(source: &str, globals: &mut Globals, strict: bool) -> Res<Program> {
    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, source, SourceType::script()).parse();
    if ret.fatal_error || ret.diagnostics.has_errors() {
        let msgs: Vec<String> = ret.diagnostics.errors().map(|d| d.to_string()).collect();
        return Err(format!("syntax error: {}\nexpression was:'{source}'", msgs.join("; ")));
    }
    let mut lw = Lowerer { globals, source, strict, scopes: Vec::new() };
    let mut body = Vec::new();
    // `var` declarations are hoisted: every top-level name exists (as
    // undefined) before the first statement runs.
    let mut hoisted = Vec::new();
    collect_decls(&ret.program.body, &mut hoisted);
    for name in hoisted {
        body.push(Stmt::Declare(lw.resolve(&name), None));
    }
    // Function declarations are hoisted: define them before anything runs.
    for stmt in &ret.program.body {
        if let js::Statement::FunctionDeclaration(f) = stmt {
            body.push(lw.function_declaration(f)?);
        }
    }
    for stmt in &ret.program.body {
        if !matches!(stmt, js::Statement::FunctionDeclaration(_)) {
            lw.stmt(stmt, &mut body)?;
        }
    }
    Ok(Program { body, source: source.to_string() })
}

/// Names declared with var/let/const or as function declarations directly in
/// a function body (not inside nested functions).
fn collect_decls(stmts: &[js::Statement], out: &mut Vec<String>) {
    for s in stmts {
        collect_decl(s, out);
    }
}

fn decl_names(d: &js::VariableDeclaration, out: &mut Vec<String>) {
    for decl in &d.declarations {
        if let js::BindingPattern::BindingIdentifier(id) = &decl.id {
            out.push(id.name.as_str().to_string());
        }
    }
}

fn collect_decl(s: &js::Statement, out: &mut Vec<String>) {
    match s {
        js::Statement::VariableDeclaration(d) => decl_names(d, out),
        js::Statement::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                out.push(id.name.as_str().to_string());
            }
        }
        js::Statement::BlockStatement(b) => collect_decls(&b.body, out),
        js::Statement::IfStatement(i) => {
            collect_decl(&i.consequent, out);
            if let Some(a) = &i.alternate {
                collect_decl(a, out);
            }
        }
        js::Statement::ForStatement(f) => {
            if let Some(js::ForStatementInit::VariableDeclaration(d)) = &f.init {
                decl_names(d, out);
            }
            collect_decl(&f.body, out);
        }
        js::Statement::ForOfStatement(f) => {
            if let js::ForStatementLeft::VariableDeclaration(d) = &f.left {
                decl_names(d, out);
            }
            collect_decl(&f.body, out);
        }
        js::Statement::WhileStatement(w) => collect_decl(&w.body, out),
        js::Statement::DoWhileStatement(w) => collect_decl(&w.body, out),
        _ => {}
    }
}

impl Lowerer<'_, '_> {
    fn unsupported<T>(&self, what: &str, span: oxc_span::Span) -> Res<T> {
        let text = &self.source[span.start as usize..(span.end as usize).min(self.source.len())];
        let text: String = text.chars().take(80).collect();
        Err(format!("unsupported JavaScript ({what}): `{text}`"))
    }

    fn resolve(&mut self, name: &str) -> VarRef {
        for (depth, scope) in self.scopes.iter().rev().enumerate() {
            if let Some(&slot) = scope.get(name) {
                return VarRef::Local { depth: depth as u16, slot };
            }
        }
        VarRef::Global(self.globals.slot(name))
    }

    fn var_target(&mut self, name: &str) -> Target {
        match self.resolve(name) {
            VarRef::Global(slot) if self.strict => Target::StrictGlobal(slot),
            var => Target::Var(var),
        }
    }

    fn function_declaration(&mut self, f: &js::Function) -> Res<Stmt> {
        let Some(id) = &f.id else {
            return self.unsupported("function declaration without a name", f.span);
        };
        let name = id.name.as_str().to_string();
        let def = self.function_as(f, false)?;
        Ok(Stmt::Declare(self.resolve(&name), Some(Expr::Function(def))))
    }

    fn params(&self, params: &js::FormalParameters) -> Res<Vec<String>> {
        if let Some(rest) = &params.rest {
            return self.unsupported("rest parameters", rest.span);
        }
        let mut names = Vec::new();
        for p in &params.items {
            if p.initializer.is_some() {
                return self.unsupported("default parameter values", p.span);
            }
            match &p.pattern {
                js::BindingPattern::BindingIdentifier(id) => names.push(id.name.as_str().to_string()),
                other => return self.unsupported("destructuring parameters", other.span()),
            }
        }
        Ok(names)
    }

    fn build_function(
        &mut self,
        name: &str,
        params: Vec<String>,
        statements: Option<&[js::Statement]>,
        expr_body: Option<&js::Expression>,
        own_name: bool,
    ) -> Res<Rc<FuncDef>> {
        let mut scope = HashMap::new();
        for p in &params {
            let next = scope.len() as u16;
            scope.entry(p.clone()).or_insert(next);
        }
        let n_params = params.len();
        let mut decls = Vec::new();
        if let Some(stmts) = statements {
            collect_decls(stmts, &mut decls);
        }
        for d in decls {
            let next = scope.len() as u16;
            scope.entry(d).or_insert(next);
        }
        // A named function expression can call itself by name, unless a
        // parameter or a variable of its own uses the name.
        let mut self_slot = None;
        if own_name && !name.is_empty() && !scope.contains_key(name) {
            let next = scope.len() as u16;
            scope.insert(name.to_string(), next);
            self_slot = Some(next);
        }
        let n_slots = scope.len();
        self.scopes.push(scope);
        let result: Res<Vec<Stmt>> = (|| {
            let mut body = Vec::new();
            if let Some(stmts) = statements {
                for s in stmts {
                    if let js::Statement::FunctionDeclaration(f) = s {
                        body.push(self.function_declaration(f)?);
                    }
                }
                for s in stmts {
                    if !matches!(s, js::Statement::FunctionDeclaration(_)) {
                        self.stmt(s, &mut body)?;
                    }
                }
            }
            if let Some(e) = expr_body {
                body.push(Stmt::Return(Some(self.expr(e)?)));
            }
            Ok(body)
        })();
        self.scopes.pop();
        Ok(Rc::new(FuncDef { name: Rc::from(name), n_params, n_slots, body: result?, arity: None, self_slot }))
    }

    fn function(&mut self, f: &js::Function) -> Res<Rc<FuncDef>> {
        self.function_as(f, true)
    }

    fn function_as(&mut self, f: &js::Function, expression: bool) -> Res<Rc<FuncDef>> {
        if f.generator || f.r#async {
            return self.unsupported("generator or async function", f.span);
        }
        let name = f.id.as_ref().map(|i| i.name.as_str().to_string()).unwrap_or_default();
        let params = self.params(&f.params)?;
        let Some(body) = &f.body else {
            return self.unsupported("function without a body", f.span);
        };
        self.build_function(&name, params, Some(&body.statements), None, expression)
    }

    fn block(&mut self, s: &js::Statement) -> Res<Vec<Stmt>> {
        let mut out = Vec::new();
        self.stmt(s, &mut out)?;
        Ok(out)
    }

    fn var_decl(&mut self, d: &js::VariableDeclaration, out: &mut Vec<Stmt>) -> Res<()> {
        // `let` and `const` are block-scoped; this engine only has function
        // scope. Upstream's engine rejects them too, so nothing is lost.
        if d.kind != js::VariableDeclarationKind::Var {
            return self.unsupported("`let`/`const` (use `var`)", d.span);
        }
        for decl in &d.declarations {
            let js::BindingPattern::BindingIdentifier(id) = &decl.id else {
                return self.unsupported("destructuring declaration", decl.span);
            };
            if matches!(id.name.as_str(), "undefined" | "NaN" | "Infinity") {
                return self.unsupported("declaring a variable named undefined, NaN or Infinity", decl.span);
            }
            let var = self.resolve(id.name.as_str());
            let init = decl.init.as_ref().map(|e| self.expr(e)).transpose()?;
            out.push(Stmt::Declare(var, init));
        }
        Ok(())
    }

    fn stmt(&mut self, s: &js::Statement, out: &mut Vec<Stmt>) -> Res<()> {
        match s {
            js::Statement::ExpressionStatement(e) => out.push(Stmt::Expr(self.expr(&e.expression)?)),
            js::Statement::VariableDeclaration(d) => self.var_decl(d, out)?,
            js::Statement::FunctionDeclaration(f) => out.push(self.function_declaration(f)?),
            js::Statement::BlockStatement(b) => {
                for inner in &b.body {
                    self.stmt(inner, out)?;
                }
            }
            js::Statement::EmptyStatement(_) => {}
            js::Statement::IfStatement(i) => {
                let test = self.expr(&i.test)?;
                let then = self.block(&i.consequent)?;
                let otherwise = match &i.alternate {
                    Some(a) => self.block(a)?,
                    None => Vec::new(),
                };
                out.push(Stmt::If(test, then, otherwise));
            }
            js::Statement::ForStatement(f) => {
                let mut init = Vec::new();
                match &f.init {
                    Some(js::ForStatementInit::VariableDeclaration(d)) => self.var_decl(d, &mut init)?,
                    Some(other) => match other.as_expression() {
                        Some(e) => init.push(Stmt::Expr(self.expr(e)?)),
                        None => return self.unsupported("for-loop initializer", f.span),
                    },
                    None => {}
                }
                let test = f.test.as_ref().map(|e| self.expr(e)).transpose()?;
                let update = f.update.as_ref().map(|e| self.expr(e)).transpose()?;
                let body = self.block(&f.body)?;
                out.push(Stmt::For { init, test, update, body });
            }
            js::Statement::ForOfStatement(f) => {
                let var = match &f.left {
                    js::ForStatementLeft::VariableDeclaration(d) if d.declarations.len() == 1 => {
                        match &d.declarations[0].id {
                            js::BindingPattern::BindingIdentifier(id) => self.resolve(id.name.as_str()),
                            _ => return self.unsupported("destructuring in for-of", f.span),
                        }
                    }
                    js::ForStatementLeft::AssignmentTargetIdentifier(id) => self.resolve(id.name.as_str()),
                    _ => return self.unsupported("for-of target", f.span),
                };
                let iter = self.expr(&f.right)?;
                let body = self.block(&f.body)?;
                out.push(Stmt::ForOf { var, iter, body });
            }
            js::Statement::WhileStatement(w) => {
                let test = self.expr(&w.test)?;
                let body = self.block(&w.body)?;
                out.push(Stmt::While(test, body));
            }
            js::Statement::DoWhileStatement(w) => {
                let body = self.block(&w.body)?;
                let test = self.expr(&w.test)?;
                out.push(Stmt::DoWhile(body, test));
            }
            js::Statement::ReturnStatement(r) => {
                if self.scopes.is_empty() {
                    return self.unsupported("return outside a function", r.span);
                }
                out.push(Stmt::Return(r.argument.as_ref().map(|e| self.expr(e)).transpose()?));
            }
            js::Statement::BreakStatement(b) => {
                if b.label.is_some() {
                    return self.unsupported("labelled break", b.span);
                }
                out.push(Stmt::Break);
            }
            js::Statement::ContinueStatement(c) => {
                if c.label.is_some() {
                    return self.unsupported("labelled continue", c.span);
                }
                out.push(Stmt::Continue);
            }
            js::Statement::ThrowStatement(t) => out.push(Stmt::Throw(self.expr(&t.argument)?)),
            other => return self.unsupported("statement type", other.span()),
        }
        Ok(())
    }

    fn args(&mut self, args: &[js::Argument]) -> Res<Vec<Expr>> {
        args.iter()
            .map(|a| match a.as_expression() {
                Some(e) => self.expr(e),
                None => self.unsupported("spread argument", a.span()),
            })
            .collect()
    }

    fn binop(&self, op: BinaryOperator, span: oxc_span::Span) -> Res<BinOp> {
        Ok(match op {
            BinaryOperator::Addition => BinOp::Add,
            BinaryOperator::Subtraction => BinOp::Sub,
            BinaryOperator::Multiplication => BinOp::Mul,
            BinaryOperator::Division => BinOp::Div,
            BinaryOperator::Remainder => BinOp::Rem,
            BinaryOperator::Exponential => BinOp::Pow,
            BinaryOperator::Equality => BinOp::Eq,
            BinaryOperator::Inequality => BinOp::Ne,
            BinaryOperator::StrictEquality => BinOp::StrictEq,
            BinaryOperator::StrictInequality => BinOp::StrictNe,
            BinaryOperator::LessThan => BinOp::Lt,
            BinaryOperator::LessEqualThan => BinOp::Le,
            BinaryOperator::GreaterThan => BinOp::Gt,
            BinaryOperator::GreaterEqualThan => BinOp::Ge,
            BinaryOperator::In => BinOp::In,
            BinaryOperator::BitwiseAnd => BinOp::BitAnd,
            BinaryOperator::BitwiseOR => BinOp::BitOr,
            BinaryOperator::BitwiseXOR => BinOp::BitXor,
            BinaryOperator::ShiftLeft => BinOp::Shl,
            BinaryOperator::ShiftRight => BinOp::Shr,
            BinaryOperator::ShiftRightZeroFill => BinOp::UShr,
            _ => return self.unsupported("operator", span),
        })
    }

    fn target_from_member_static(&mut self, m: &js::StaticMemberExpression) -> Res<Target> {
        Ok(Target::Member(Box::new(self.expr(&m.object)?), Rc::from(m.property.name.as_str())))
    }

    fn target_from_member_computed(&mut self, m: &js::ComputedMemberExpression) -> Res<Target> {
        Ok(Target::Index(Box::new(self.expr(&m.object)?), Box::new(self.expr(&m.expression)?)))
    }

    fn expr(&mut self, e: &js::Expression) -> Res<Expr> {
        Ok(match e {
            js::Expression::BooleanLiteral(b) => Expr::Bool(b.value),
            js::Expression::NullLiteral(_) => Expr::Null,
            js::Expression::NumericLiteral(n) => Expr::Num(n.value),
            js::Expression::StringLiteral(s) => match s.value.as_str() {
                Some(v) => Expr::Str(Rc::from(v)),
                None => return self.unsupported("string with lone surrogates", s.span),
            },
            js::Expression::TemplateLiteral(t) => {
                let mut acc: Option<Expr> = None;
                for (i, q) in t.quasis.iter().enumerate() {
                    let Some(cooked) = q.value.cooked.as_ref().and_then(|c| c.as_str()) else {
                        return self.unsupported("template literal escape", t.span);
                    };
                    let piece = Expr::Str(Rc::from(cooked));
                    acc = Some(match acc {
                        None => piece,
                        Some(a) => Expr::Binary(BinOp::Add, Box::new(a), Box::new(piece)),
                    });
                    if let Some(ex) = t.expressions.get(i) {
                        let ex = self.expr(ex)?;
                        acc = Some(Expr::Binary(BinOp::Add, Box::new(acc.take().unwrap()), Box::new(ex)));
                    }
                }
                acc.unwrap_or_else(|| Expr::Str(Rc::from("")))
            }
            js::Expression::RegExpLiteral(r) => {
                let pattern = r.regex.pattern.text.as_str();
                let built = regex::RegexBuilder::new(pattern)
                    .case_insensitive(r.regex.flags.contains(js::RegExpFlags::I))
                    .multi_line(r.regex.flags.contains(js::RegExpFlags::M))
                    .build();
                match built {
                    Ok(re) => Expr::Regex(Rc::new(super::value::JsRegex { re, global: r.regex.flags.contains(js::RegExpFlags::G) })),
                    Err(err) => return Err(format!("unsupported regular expression /{pattern}/: {err}")),
                }
            }
            js::Expression::Identifier(id) => match id.name.as_str() {
                "undefined" => Expr::Undefined,
                "NaN" => Expr::Num(f64::NAN),
                "Infinity" => Expr::Num(f64::INFINITY),
                // Standard globals this engine does not provide. Rejecting
                // them here, at load time, beats a per-variant runtime error.
                name @ ("JSON" | "Date" | "eval" | "arguments" | "Symbol" | "Map" | "Set" | "WeakMap" | "RegExp" | "Promise" | "Proxy"
                | "Reflect" | "Function" | "globalThis" | "require" | "console")
                    if self.scopes.iter().all(|sc| !sc.contains_key(name)) =>
                {
                    return self.unsupported(&format!("the global `{name}`"), id.span);
                }
                name => Expr::Var(self.resolve(name)),
            },
            js::Expression::ParenthesizedExpression(p) => self.expr(&p.expression)?,
            js::Expression::ArrayExpression(a) => {
                let mut items = Vec::new();
                for el in &a.elements {
                    match el.as_expression() {
                        Some(x) => items.push(self.expr(x)?),
                        None => return self.unsupported("array spread or hole", el.span()),
                    }
                }
                Expr::Array(items)
            }
            js::Expression::ObjectExpression(o) => {
                let mut props = Vec::new();
                for p in &o.properties {
                    let js::ObjectPropertyKind::ObjectProperty(p) = p else {
                        return self.unsupported("object spread", o.span);
                    };
                    if p.computed || p.method || p.kind != js::PropertyKind::Init {
                        return self.unsupported("computed key, method, getter or setter in object literal", p.span);
                    }
                    let key: Rc<str> = match &p.key {
                        js::PropertyKey::StaticIdentifier(id) => Rc::from(id.name.as_str()),
                        js::PropertyKey::StringLiteral(s) => Rc::from(s.value.as_str().unwrap_or_default()),
                        js::PropertyKey::NumericLiteral(n) => Rc::from(super::value::number_to_string(n.value).as_str()),
                        other => return self.unsupported("object key", other.span()),
                    };
                    props.push((key, self.expr(&p.value)?));
                }
                Expr::Object(props)
            }
            js::Expression::StaticMemberExpression(m) => {
                if m.optional {
                    return self.unsupported("optional chaining", m.span);
                }
                Expr::Member(Box::new(self.expr(&m.object)?), Rc::from(m.property.name.as_str()))
            }
            js::Expression::ComputedMemberExpression(m) => {
                if m.optional {
                    return self.unsupported("optional chaining", m.span);
                }
                Expr::Index(Box::new(self.expr(&m.object)?), Box::new(self.expr(&m.expression)?))
            }
            js::Expression::CallExpression(c) => {
                if c.optional {
                    return self.unsupported("optional call", c.span);
                }
                let args = self.args(&c.arguments)?;
                match &c.callee {
                    js::Expression::StaticMemberExpression(m) => {
                        Expr::MethodCall(Box::new(self.expr(&m.object)?), Rc::from(m.property.name.as_str()), args)
                    }
                    callee => Expr::Call(Box::new(self.expr(callee)?), args),
                }
            }
            js::Expression::UnaryExpression(u) => {
                let op = match u.operator {
                    UnaryOperator::LogicalNot => UnOp::Not,
                    UnaryOperator::UnaryNegation => UnOp::Neg,
                    UnaryOperator::UnaryPlus => UnOp::Plus,
                    UnaryOperator::Typeof => UnOp::Typeof,
                    UnaryOperator::BitwiseNot => UnOp::BitNot,
                    UnaryOperator::Void => UnOp::Void,
                    UnaryOperator::Delete => {
                        return match &u.argument {
                            js::Expression::StaticMemberExpression(m) => {
                                Ok(Expr::Delete(Box::new(self.expr(&m.object)?), Rc::from(m.property.name.as_str())))
                            }
                            _ => self.unsupported("delete of anything but object.property", u.span),
                        };
                    }
                };
                Expr::Unary(op, Box::new(self.expr(&u.argument)?))
            }
            js::Expression::BinaryExpression(b) => {
                let op = self.binop(b.operator, b.span)?;
                Expr::Binary(op, Box::new(self.expr(&b.left)?), Box::new(self.expr(&b.right)?))
            }
            js::Expression::LogicalExpression(l) => {
                let (a, b) = (Box::new(self.expr(&l.left)?), Box::new(self.expr(&l.right)?));
                match l.operator {
                    LogicalOperator::And => Expr::And(a, b),
                    LogicalOperator::Or => Expr::Or(a, b),
                    LogicalOperator::Coalesce => return self.unsupported("?? operator", l.span),
                }
            }
            js::Expression::ConditionalExpression(c) => Expr::Cond(
                Box::new(self.expr(&c.test)?),
                Box::new(self.expr(&c.consequent)?),
                Box::new(self.expr(&c.alternate)?),
            ),
            js::Expression::AssignmentExpression(a) => {
                let op = match a.operator {
                    AssignmentOperator::Assign => None,
                    AssignmentOperator::Addition => Some(BinOp::Add),
                    AssignmentOperator::Subtraction => Some(BinOp::Sub),
                    AssignmentOperator::Multiplication => Some(BinOp::Mul),
                    AssignmentOperator::Division => Some(BinOp::Div),
                    AssignmentOperator::Remainder => Some(BinOp::Rem),
                    _ => return self.unsupported("assignment operator", a.span),
                };
                let target = match &a.left {
                    js::AssignmentTarget::AssignmentTargetIdentifier(id) => self.var_target(id.name.as_str()),
                    js::AssignmentTarget::StaticMemberExpression(m) => self.target_from_member_static(m)?,
                    js::AssignmentTarget::ComputedMemberExpression(m) => self.target_from_member_computed(m)?,
                    other => return self.unsupported("assignment target", other.span()),
                };
                Expr::Assign(target, op, Box::new(self.expr(&a.right)?))
            }
            js::Expression::UpdateExpression(u) => {
                let delta = match u.operator {
                    UpdateOperator::Increment => 1.0,
                    UpdateOperator::Decrement => -1.0,
                };
                let target = match &u.argument {
                    js::SimpleAssignmentTarget::AssignmentTargetIdentifier(id) => self.var_target(id.name.as_str()),
                    js::SimpleAssignmentTarget::StaticMemberExpression(m) => self.target_from_member_static(m)?,
                    js::SimpleAssignmentTarget::ComputedMemberExpression(m) => self.target_from_member_computed(m)?,
                    other => return self.unsupported("update target", other.span()),
                };
                Expr::Update(target, delta, u.prefix)
            }
            js::Expression::SequenceExpression(s) => {
                Expr::Seq(s.expressions.iter().map(|x| self.expr(x)).collect::<Res<Vec<_>>>()?)
            }
            js::Expression::FunctionExpression(f) => Expr::Function(self.function(f)?),
            js::Expression::ArrowFunctionExpression(a) => {
                if a.r#async {
                    return self.unsupported("async arrow function", a.span);
                }
                let params = self.params(&a.params)?;
                let def = match &a.body {
                    js::ArrowFunctionBody::FunctionBody(b) => {
                        self.build_function("", params, Some(&b.statements), None, false)?
                    }
                    other => match other.as_expression() {
                        Some(e) => self.build_function("", params, None, Some(e), false)?,
                        None => return self.unsupported("arrow function body", a.span),
                    },
                };
                Expr::Function(def)
            }
            js::Expression::NewExpression(n) => match &n.callee {
                // `new Error(msg)` is the usual way to throw; treat it as `Error(msg)`.
                js::Expression::Identifier(id) if id.name.as_str() == "Error" => {
                    let args = self.args(&n.arguments)?;
                    let callee = Expr::Var(self.resolve("Error"));
                    Expr::Call(Box::new(callee), args)
                }
                _ => return self.unsupported("`new` (objects with constructors)", n.span),
            },
            js::Expression::ThisExpression(t) => return self.unsupported("`this`", t.span),
            other => return self.unsupported("expression type", other.span()),
        })
    }
}

/// What the QuickJS engine needs to know about a command-line program.
pub struct ProgramShape {
    /// The program is exactly one expression statement.
    pub single_expression: bool,
    /// It declares `let`, `const` or a class at its top level.
    pub lexical: bool,
}

/// Parse `source` as a program and describe it. When this parser cannot
/// read it (syntax newer than it knows), the safe answers are given: not a
/// single expression, and treated as having lexical declarations.
pub fn program_shape(source: &str) -> ProgramShape {
    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, source, SourceType::script()).parse();
    if ret.fatal_error || ret.diagnostics.has_errors() {
        return ProgramShape { single_expression: false, lexical: true };
    }
    let body = &ret.program.body;
    ProgramShape {
        single_expression: ret.program.directives.is_empty() && body.len() == 1 && matches!(body[0], js::Statement::ExpressionStatement(_)),
        lexical: body.iter().any(|stmt| match stmt {
            js::Statement::VariableDeclaration(d) => !matches!(d.kind, js::VariableDeclarationKind::Var),
            js::Statement::ClassDeclaration(_) => true,
            _ => false,
        }),
    }
}
