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
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    UShr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Not,
    Neg,
    Plus,
    Typeof,
    BitNot,
    Void,
}

/// Operations with Python semantics, produced by the Python front end. They
/// evaluate all operands first; `and`/`or` have their own nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PyOp {
    Add,
    /// `+=`: extends a list in place, otherwise the same as `Add`.
    IAdd,
    /// `*=`: repeats a list in place, otherwise the same as `Mul`.
    IMul,
    Sub,
    Mul,
    Div,
    FloorDiv,
    Mod,
    Pow,
    Neg,
    Pos,
    Not,
    /// The truth value of the operand, as a boolean.
    Truth,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    In,
    NotIn,
    IsNone,
    IsNotNone,
    Index,
    /// object, start or None, stop or None
    Slice,
    /// The items of an iterable as a list, for `for` loops.
    Iter,
    /// The items of an iterable, which must number exactly this many.
    Unpack(u16),
    Str,
    Repr,
    /// Concatenation of strings (the pieces of an f-string).
    Concat,
    Call(PyBuiltin),
    Math(PyMath),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PyBuiltin {
    Len,
    Min,
    Max,
    Abs,
    Round,
    Sum,
    Any,
    All,
    Range,
    Enumerate,
    Zip,
    /// iterable, key function or None, reverse flag
    Sorted,
    Reversed,
    Int,
    Float,
    Str,
    Bool,
    List,
    Print,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PyMath {
    Log,
    Log10,
    Log2,
    Sqrt,
    Exp,
    Floor,
    Ceil,
    Fabs,
    Trunc,
    Isnan,
    Isinf,
    Pow,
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
    /// A global assigned from strict-mode code: it must already exist.
    StrictGlobal(u32),
    Member(Box<Expr>, Rc<str>),
    Index(Box<Expr>, Box<Expr>),
    /// Python `object[key] = value`: list index or dictionary key.
    PyIndex(Box<Expr>, Box<Expr>),
}

#[derive(Debug)]
pub enum Expr {
    Undefined,
    Null,
    Bool(bool),
    Num(f64),
    Str(Rc<str>),
    Regex(Rc<super::value::JsRegex>),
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
    /// `delete object.property`
    Delete(Box<Expr>, Rc<str>),
    Seq(Vec<Expr>),
    /// A global read from Python code: an undefined name is a NameError.
    PyGlobal(u32),
    Py(PyOp, Vec<Expr>),
    /// Python `and` / `or`: short-circuit, returning one of the operands.
    PyAnd(Box<Expr>, Box<Expr>),
    PyOr(Box<Expr>, Box<Expr>),
    /// Attribute of a host object (`INFO.AF`, `kid.GQ`).
    PyAttr(Box<Expr>, Rc<str>),
    PyMethod(Box<Expr>, Rc<str>, Vec<Expr>),
    /// A value formatted with an f-string format specification.
    PyFormat(Box<Expr>, Rc<str>),
}

#[derive(Debug)]
pub enum Stmt {
    /// A program held by the fallback engine (QuickJS), by its number there.
    Foreign(usize),
    Expr(Expr),
    /// `var x` or `var x = init`. Without an initializer the variable keeps
    /// its value if it has one. Never contributes a completion value.
    Declare(VarRef, Option<Expr>),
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
    DoWhile(Vec<Stmt>, Expr),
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
    /// Python functions check the number of arguments: (required, total).
    /// JavaScript functions accept any number.
    pub arity: Option<(usize, usize)>,
    /// For a named function expression: the local slot that holds the
    /// function itself, so that it can call itself.
    pub self_slot: Option<u16>,
}

/// A lowered top-level program: a user expression or a functions file.
#[derive(Debug)]
pub struct Program {
    pub body: Vec<Stmt>,
    pub source: String,
}

impl std::fmt::Debug for super::value::JsRegex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "/{}/{}", self.re.as_str(), if self.global { "g" } else { "" })
    }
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
