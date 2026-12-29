//! The AST (INTERNALS 4.3).

use std::rc::Rc;

use super::span::{FileId, Span, UnitLoc};
use crate::ffi::types::Sig;

#[derive(Debug, Clone)]
pub struct Name {
    pub text: Rc<str>,
    pub span: Span,
    /// Where a declaration of this name goes in its frame (`syntax/resolve`, 5.6).
    pub slot: u32,
    /// A method name's last lookup (`interp::method_target`): which methods table, and where in
    /// it; 0 before the first. A field name's: the slot of the last dict it was found in
    /// (`DictMap::find_near`), under 65,536, which is no table's.
    pub method: std::cell::Cell<u32>,
}

impl Name {
    pub fn new(text: Rc<str>, span: Span) -> Name {
        Name { text, span, slot: 0, method: std::cell::Cell::new(0) }
    }
}

/// A scope's names, in the order its frame holds them (5.6).
pub type Layout = Rc<Names>;

/// A layout's names, and which of them a function made inside the scope uses: what its frame
/// keeps when the scope ends while a closure holds it (5.6).
#[derive(Debug, Default, PartialEq)]
pub struct Names {
    names: Box<[Rc<str>]>,
    kept: Box<[bool]>,
    /// Whether any is.
    keeps: bool,
}

impl Names {
    pub fn new(names: Vec<Rc<str>>, kept: Vec<bool>) -> Names {
        debug_assert_eq!(names.len(), kept.len());
        Names { keeps: kept.contains(&true), names: names.into(), kept: kept.into() }
    }

    /// Whether a function made inside the scope uses slot `i`.
    pub fn kept(&self, i: usize) -> bool {
        self.kept.get(i).copied().unwrap_or(true)
    }

    /// Whether no function made inside the scope uses any of its names: such a function can't tell
    /// its frame from an empty one (5.1, 5.12).
    pub fn hollow(&self) -> bool {
        !self.keeps
    }
}

impl std::ops::Deref for Names {
    type Target = [Rc<str>];
    fn deref(&self) -> &[Rc<str>] {
        &self.names
    }
}

/// Names whose slots are all kept: a frame no resolver walked (the builtins', a test's).
impl FromIterator<Rc<str>> for Names {
    fn from_iter<I: IntoIterator<Item = Rc<str>>>(it: I) -> Names {
        let names: Box<[Rc<str>]> = it.into_iter().collect();
        let kept = vec![true; names.len()].into();
        Names { names, kept, keeps: true }
    }
}

/// Where a use of a name looks first (`syntax/resolve`, 5.6).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Loc {
    /// Declared nowhere in the file: by name, for its error.
    Unresolved,
    Slot { hops: u32, index: u32 },
    Builtin(u32),
}

#[derive(Debug)]
pub struct Stmt {
    pub kind: StmtKind,
    pub span: Span,
}

#[derive(Debug)]
pub enum StmtKind {
    Let(Name, Option<Expr>),
    Const(Name, Expr),
    Expr(Expr),
    Break,
    Continue,
    Return(Option<Expr>),
    Throw(Expr),
    /// `op: None` is a plain `=`; the span is the operator (the error caret, 2.2).
    Assign { target: Target, op: Option<(BinOp, Span)>, value: Expr },
    If { arms: Vec<(Expr, Body)>, else_: Option<Body> },
    While { cond: Expr, body: Body },
    For { first: Name, second: Option<Name>, iter: ForIter, body: Body },
    Try { body: Body, catch: Option<(Option<Name>, Body)>, finally: Option<Body> },
    Func(Rc<FuncDecl>),
    Import { path: Rc<str>, alias: Name },
    EngineImport(Rc<EngineImport>),
    Extern(Rc<Extern>),
    /// A block in statement position: an action or definition block.
    Block(Rc<EngineBlock>),
    /// `lang NAME { run: …, ext: … }` (4.1, 17.2): a custom language, declared when it runs.
    /// The keys are checked by the parser and in source order; their values are expressions.
    Lang { name: Name, entries: Vec<(Name, Expr)> },
}

#[derive(Debug)]
pub enum ForIter {
    Value(Expr),
    Range(Expr, Expr),
}

#[derive(Debug)]
pub enum Target {
    Name(Name, Loc),
    Member(Box<Expr>, Name),
    /// The span is the `[`.
    Index(Box<Expr>, Box<Expr>, Span),
}

#[derive(Debug)]
pub struct Body {
    pub stmts: Vec<Stmt>,
    /// Indices of the `func` statements directly in this body, hoisted on entry (5.6).
    pub funcs: Vec<usize>,
    /// Its frame's names; `None` if it needs no frame (5.6). A function's body uses `FuncDecl.layout`.
    pub layout: Option<Layout>,
    /// A loop body nothing in which can keep its frame (no function, engine block or import at
    /// any depth): its iterations can share one frame, emptied after each (5.6).
    pub reusable: bool,
    /// A loop's body: the whole loop's register code, compiled the first time the walker reaches
    /// it; `None` when the walker runs it (INTERNALS 5.12).
    pub region: std::cell::OnceCell<Option<Box<crate::runtime::interp::vm::Code>>>,
    pub span: Span,
}

#[derive(Debug)]
pub struct FuncDecl {
    /// `None` for anonymous functions.
    pub name: Option<Name>,
    pub params: Vec<(Name, Option<Expr>)>,
    pub rest: Option<Name>,
    pub body: FuncBody,
    /// The call frame's names (5.6).
    pub layout: Layout,
    pub span: Span,
    /// An anonymous function's name, `func@main.v2:12` (5.7), made the first time it is needed.
    pub anon_name: std::cell::OnceCell<Rc<str>>,
    /// Its body's register code, compiled at its first call; `None` when the walker runs it
    /// (INTERNALS 5.12).
    pub code: std::cell::OnceCell<Option<Box<crate::runtime::interp::vm::Code>>>,
    /// What a compiled call reads to learn that the callee runs in a window of its own (5.12):
    /// 0 before its first call, 1 when it doesn't, else its `Code`'s address.
    pub window: std::cell::Cell<usize>,
}

#[derive(Debug)]
pub enum FuncBody {
    Block(Body),
    Expr(Expr),
}

#[derive(Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

#[derive(Debug)]
pub enum ExprKind {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Rc<str>),
    Bytes(Rc<[u8]>),
    Name(Rc<str>, Loc),
    FStr(Vec<FPart>),
    List(Vec<Expr>),
    Dict(Vec<(DictKey, Expr)>),
    /// The `Span` is the operator token (the error caret, 2.2).
    Unary(UnOp, Span, Box<Expr>),
    Binary(BinOp, Span, Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Coalesce(Box<Expr>, Box<Expr>),
    Ternary(Box<Expr>, Box<Expr>, Box<Expr>),
    /// `paren` is the `(`, the caret position when the callee has no name (2.2).
    Call { callee: Box<Expr>, args: Vec<Arg>, paren: Span },
    Index { obj: Box<Expr>, index: Box<Expr>, bracket: Span },
    Slice { obj: Box<Expr>, lo: Option<Box<Expr>>, hi: Option<Box<Expr>>, bracket: Span },
    /// A method call is a `Call` whose callee is a `Member`.
    Member { obj: Box<Expr>, name: Name, optional: bool },
    /// A postfix chain containing `?.`: a `null` at any `?.` makes the whole chain `null` (4.1).
    OptChain(Box<Expr>),
    /// An anonymous function: `x => x * 2`, `(a, b) => a + b` or `(x) => { … }` (4.1).
    Func(Rc<FuncDecl>),
    /// An action block used as a value (4.1).
    Block(Rc<EngineBlock>),
}

impl Expr {
    /// `f` on each expression directly in this one, in source order: a block's args too, but
    /// nothing of a function it makes.
    pub fn children<'a>(&'a self, mut f: impl FnMut(&'a Expr)) {
        match &self.kind {
            ExprKind::Null | ExprKind::Bool(_) | ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Str(_) | ExprKind::Bytes(_) | ExprKind::Name(..) | ExprKind::Func(_) => {}
            ExprKind::FStr(parts) => {
                for p in parts {
                    if let FPart::Expr { expr, .. } = p {
                        f(expr);
                    }
                }
            }
            ExprKind::List(items) => items.iter().for_each(f),
            ExprKind::Dict(entries) => {
                for (k, v) in entries {
                    if let DictKey::Computed(k) = k {
                        f(k);
                    }
                    f(v);
                }
            }
            ExprKind::Unary(_, _, x) | ExprKind::OptChain(x) | ExprKind::Member { obj: x, .. } => f(x),
            ExprKind::Binary(_, _, a, b) | ExprKind::And(a, b) | ExprKind::Or(a, b) | ExprKind::Coalesce(a, b) | ExprKind::Index { obj: a, index: b, .. } => {
                f(a);
                f(b);
            }
            ExprKind::Ternary(c, a, b) => {
                f(c);
                f(a);
                f(b);
            }
            ExprKind::Call { callee, args, .. } => {
                f(callee);
                for a in args {
                    match a {
                        Arg::Pos(x) | Arg::Named(_, x) | Arg::Spread(x) => f(x),
                    }
                }
            }
            ExprKind::Slice { obj, lo, hi, .. } => {
                f(obj);
                for x in [lo, hi].into_iter().flatten() {
                    f(x);
                }
            }
            ExprKind::Block(b) => b.args.iter().for_each(|(_, x)| f(x)),
        }
    }

    /// Whether `f` is true of any of `children`.
    pub fn any_child(&self, f: impl Fn(&Expr) -> bool) -> bool {
        let mut any = false;
        self.children(|x| any = any || f(x));
        any
    }
}

#[derive(Debug)]
pub enum FPart {
    Lit(Rc<str>),
    Expr { expr: Expr, fixed: Option<u8> },
}

#[derive(Debug)]
pub enum DictKey {
    Str(Rc<str>, Span),
    Computed(Expr),
}

#[derive(Debug)]
pub enum Arg {
    Pos(Expr),
    Named(Name, Expr),
    Spread(Expr),
}

impl Arg {
    /// The parameter a named argument names.
    pub fn name(&self) -> Option<&str> {
        match self {
            Arg::Named(n, _) => Some(&n.text),
            _ => None,
        }
    }

    pub fn value(&self) -> &Expr {
        let (Arg::Pos(x) | Arg::Named(_, x) | Arg::Spread(x)) = self;
        x
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UnOp {
    Neg,
    Not,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Pow,
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
    In,
    NotIn,
}

impl BinOp {
    /// As it is written.
    const TEXTS: [(BinOp, &'static str); 14] = [
        (BinOp::Add, "+"),
        (BinOp::Sub, "-"),
        (BinOp::Mul, "*"),
        (BinOp::Div, "/"),
        (BinOp::Rem, "%"),
        (BinOp::Pow, "**"),
        (BinOp::Eq, "=="),
        (BinOp::Ne, "!="),
        (BinOp::Lt, "<"),
        (BinOp::Gt, ">"),
        (BinOp::Le, "<="),
        (BinOp::Ge, ">="),
        (BinOp::In, "in"),
        (BinOp::NotIn, "not in"),
    ];

    pub fn text(self) -> &'static str {
        BinOp::TEXTS.iter().find(|(op, _)| *op == self).expect("every operator").1
    }

    pub fn of_text(text: &str) -> Option<BinOp> {
        BinOp::TEXTS.iter().find(|(_, t)| *t == text).map(|(op, _)| *op)
    }
}

/// Identifies a block for the whole run: file and byte offset of its `@` (6.2).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct UnitId {
    pub file: FileId,
    pub offset: u32,
}

/// An embedded block (4.3).
#[derive(Debug)]
pub struct EngineBlock {
    pub unit_id: UnitId,
    /// The tag as written (`python`, not canonicalized).
    pub tag: Name,
    pub label: Option<Name>,
    pub args: Vec<(Name, Expr)>,
    /// The processed body and its location (4.4, 2.3).
    pub body: Rc<str>,
    pub loc: UnitLoc,
    pub directives: Directives,
    /// From the `@` to the closing delimiter.
    pub span: Span,
}

/// The `@export`/`@import` directives found in a block body (4.4).
#[derive(Debug, Default)]
pub struct Directives {
    /// `Some` makes the block a definition block.
    pub exports: Option<Exports>,
    pub imports: Vec<EngineImport>,
}

#[derive(Debug, Default)]
pub struct Exports {
    pub items: Vec<ExportItem>,
    pub star: Option<Span>,
    /// The first `@export` directive (where "definition block" notes point).
    pub at: Option<Span>,
}

#[derive(Debug)]
pub struct ExportItem {
    /// Quoted items (a foreign name V2 cannot write bare, 4.4) are names like any other here.
    pub text: Rc<str>,
    pub span: Span,
}

/// `import NAME from SELECTOR`, `import { items } from SELECTOR` or `import PACKAGE as NAME` in V2 code, or a block's
/// `@import` of names (4.1, 4.3).
#[derive(Debug)]
pub struct EngineImport {
    pub items: ImportItems,
    pub selector: Selector,
    pub span: Span,
}

impl EngineImport {
    /// The names it binds (the alias, else the name), each where it is written.
    pub fn names(&self) -> Vec<(Rc<str>, Span)> {
        match &self.items {
            ImportItems::Names(items) => items.iter().map(|i| i.alias.as_ref().map_or_else(|| (i.name.clone(), i.span), |a| (a.text.clone(), a.span))).collect(),
            ImportItems::Module(alias) => vec![(alias.text.clone(), alias.span)],
        }
    }
}

#[derive(Debug)]
pub enum ImportItems {
    Names(Vec<ImportItem>),
    /// `SELECTOR as name`: the whole module as a handle.
    Module(Name),
}

#[derive(Debug)]
pub struct ImportItem {
    pub name: Rc<str>,
    pub alias: Option<Name>,
    pub span: Span,
}

/// A selector exactly as written; chapter 13 canonicalizes it (4.3).
#[derive(Debug)]
pub enum Selector {
    /// `@py`
    Union { tag: Name },
    /// `@py.stats`
    Exact { tag: Name, label: Name },
    /// `stats` or `"odd-name"`
    Label { label: Name },
    /// `py.os.path`, `js."@scope/pkg"`
    Module { lang: Name, path: Vec<Name> },
    /// `v2`
    V2 { span: Span },
}

/// `extern "lib" [as name] { C declarations }` (4.3, 16.1).
#[derive(Debug)]
pub struct Extern {
    pub lib: Name,
    pub alias: Option<Name>,
    pub decls: Vec<Sig>,
    /// Span of each declaration, parallel to `decls` (for redeclaration checks).
    pub decl_spans: Vec<Span>,
    /// The body's preprocessor lines (`#include`, 16.11): then `decls` is empty, and the body is
    /// read with the headers when the statement first runs.
    pub preproc: Vec<Rc<str>>,
    /// The body's text, for that.
    pub body: Rc<str>,
    pub body_span: Span,
    /// The constants of the body's enums.
    pub constants: crate::ffi::cdecl::Constants,
    /// The functions and the constants, once the first reach found them all (16.1).
    pub natives: std::cell::OnceCell<Rc<(Vec<Rc<crate::ffi::call::NativeFn>>, crate::ffi::cdecl::Constants)>>,
}

/// `fs` on each statement of `stmts` at any depth, `fe` on each expression: in source order, each
/// before what is in it.
pub(crate) fn walk_stmts<'a>(stmts: &'a [Stmt], fs: &mut impl FnMut(&'a Stmt), fe: &mut impl FnMut(&'a Expr)) {
    for s in stmts {
        walk_stmt(s, fs, fe);
    }
}

fn walk_stmt<'a>(s: &'a Stmt, fs: &mut impl FnMut(&'a Stmt), fe: &mut impl FnMut(&'a Expr)) {
    fs(s);
    if let StmtKind::Func(d) = &s.kind {
        return walk_func(d, fs, fe);
    }
    s.parts(&mut |p| match p {
        Part::Expr(e) => walk_expr(e, fs, fe),
        Part::Body(b) => walk_stmts(&b.stmts, fs, fe),
    });
}

/// What is directly in a statement.
pub enum Part<'a> {
    Expr(&'a Expr),
    Body(&'a Body),
}

impl Stmt {
    /// `f` on each expression and body directly in this one, in source order: a block's args too, but
    /// nothing of a function it declares.
    pub fn parts<'a>(&'a self, f: &mut impl FnMut(Part<'a>)) {
        match &self.kind {
            StmtKind::Let(_, Some(e)) | StmtKind::Const(_, e) | StmtKind::Expr(e) | StmtKind::Return(Some(e)) | StmtKind::Throw(e) => f(Part::Expr(e)),
            StmtKind::Lang { entries, .. } => entries.iter().for_each(|(_, e)| f(Part::Expr(e))),
            StmtKind::Assign { target, value, .. } => {
                match target {
                    Target::Name(..) => {}
                    Target::Member(o, _) => f(Part::Expr(o)),
                    Target::Index(o, k, _) => {
                        f(Part::Expr(o));
                        f(Part::Expr(k));
                    }
                }
                f(Part::Expr(value));
            }
            StmtKind::If { arms, else_ } => {
                for (c, b) in arms {
                    f(Part::Expr(c));
                    f(Part::Body(b));
                }
                else_.iter().for_each(|b| f(Part::Body(b)));
            }
            StmtKind::While { cond, body } => {
                f(Part::Expr(cond));
                f(Part::Body(body));
            }
            StmtKind::For { iter, body, .. } => {
                match iter {
                    ForIter::Value(e) => f(Part::Expr(e)),
                    ForIter::Range(a, b) => {
                        f(Part::Expr(a));
                        f(Part::Expr(b));
                    }
                }
                f(Part::Body(body));
            }
            StmtKind::Try { body, catch, finally } => {
                f(Part::Body(body));
                catch.iter().for_each(|(_, b)| f(Part::Body(b)));
                finally.iter().for_each(|b| f(Part::Body(b)));
            }
            StmtKind::Block(b) => b.args.iter().for_each(|(_, e)| f(Part::Expr(e))),
            StmtKind::Func(_) | StmtKind::Let(_, None) | StmtKind::Return(None) | StmtKind::Break | StmtKind::Continue | StmtKind::Import { .. } | StmtKind::EngineImport(_) | StmtKind::Extern(_) => {}
        }
    }
}

/// `walk_stmts` for a function: its defaults, then its body.
pub(crate) fn walk_func<'a>(d: &'a FuncDecl, fs: &mut impl FnMut(&'a Stmt), fe: &mut impl FnMut(&'a Expr)) {
    for (_, def) in &d.params {
        if let Some(e) = def {
            walk_expr(e, fs, fe);
        }
    }
    match &d.body {
        FuncBody::Block(b) => walk_stmts(&b.stmts, fs, fe),
        FuncBody::Expr(e) => walk_expr(e, fs, fe),
    }
}

pub(crate) fn walk_expr<'a>(e: &'a Expr, fs: &mut impl FnMut(&'a Stmt), fe: &mut impl FnMut(&'a Expr)) {
    fe(e);
    match &e.kind {
        ExprKind::Func(d) => walk_func(d, fs, fe),
        _ => e.children(|x| walk_expr(x, fs, fe)),
    }
}
