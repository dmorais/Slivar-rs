//! The intermediate representation shared by every front end (JavaScript now,
//! Python later). Variables are resolved to slots when a program is lowered,
//! so evaluation never looks a variable up by name.

use std::rc::Rc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Pow,
    Eq,
    Ne,
    StrictEq,
    StrictNe,
    Lt,
    Le,
    Gt,
    Ge,
    In,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Not,
    Neg,
    Plus,
    Typeof,
}

/// Where a variable lives: a slot in an enclosing function frame, or a global.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VarRef {
    Local { depth: u16, slot: u16 },
    Global(u32),
}

#[derive(Debug)]
pub enum Target {
    Var(VarRef),
    Member(Box<Expr>, Rc<str>),
    Index(Box<Expr>, Box<Expr>),
}

#[derive(Debug)]
pub enum Expr {
    Undefined,
    Null,
    Bool(bool),
    Num(f64),
    Str(Rc<str>),
    Regex(Rc<regex::Regex>),
    Var(VarRef),
    Array(Vec<Expr>),
    Object(Vec<(Rc<str>, Expr)>),
    Member(Box<Expr>, Rc<str>),
    Index(Box<Expr>, Box<Expr>),
    Call(Box<Expr>, Vec<Expr>),
    MethodCall(Box<Expr>, Rc<str>, Vec<Expr>),
    Unary(UnOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Cond(Box<Expr>, Box<Expr>, Box<Expr>),
    Assign(Target, Option<BinOp>, Box<Expr>),
    /// `++`/`--`: target, +1 or -1, and whether the operator is a prefix.
    Update(Target, f64, bool),
    Function(Rc<FuncDef>),
    Seq(Vec<Expr>),
}

#[derive(Debug)]
pub enum Stmt {
    Expr(Expr),
    If(Expr, Vec<Stmt>, Vec<Stmt>),
    For {
        init: Vec<Stmt>,
        test: Option<Expr>,
        update: Option<Expr>,
        body: Vec<Stmt>,
    },
    ForOf {
        var: VarRef,
        iter: Expr,
        body: Vec<Stmt>,
    },
    While(Expr, Vec<Stmt>),
    Return(Option<Expr>),
    Break,
    Continue,
    Throw(Expr),
}

#[derive(Debug)]
pub struct FuncDef {
    /// Kept for error messages and for the planned Rust-source back end.
    #[allow(dead_code)]
    pub name: Rc<str>,
    pub n_params: usize,
    pub n_slots: usize,
    pub body: Vec<Stmt>,
}

/// A lowered top-level program: a user expression or a functions file.
#[derive(Debug)]
pub struct Program {
    pub body: Vec<Stmt>,
    pub source: String,
}

/// Global names, shared by every program loaded into one engine.
#[derive(Default, Debug)]
pub struct Globals {
    names: Vec<Rc<str>>,
    index: std::collections::HashMap<Rc<str>, u32>,
}

impl Globals {
    pub fn slot(&mut self, name: &str) -> u32 {
        if let Some(&i) = self.index.get(name) {
            return i;
        }
        let i = self.names.len() as u32;
        let key: Rc<str> = Rc::from(name);
        self.names.push(key.clone());
        self.index.insert(key, i);
        i
    }

    pub fn name(&self, slot: u32) -> &str {
        &self.names[slot as usize]
    }
}
