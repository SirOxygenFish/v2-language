//! Scopes and name positions (INTERNALS 5.6): each scope that declares names gets a layout, and each
//! use of a name the frame and slot it reads. Every name V2 can declare is known here, so frames are
//! arrays. A slot can still be empty at run time (`let` hasn't run yet); then the interpreter walks
//! by name, which is what makes this pass invisible.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::OnceLock;

use super::ast::*;
use super::check::declarations;
use super::span::Span;
use crate::runtime::builtins::BUILTINS;

/// The names a body declares directly, in the order a frame gets them: hoisted `func`s first,
/// each with where a run has it (`v2 check`, 19.3): a hoisted `func` from the body's start, any
/// other name once its statement has run (`let x = e` evaluates `e`, then declares `x`, 5.6).
fn declared(stmts: &[Stmt]) -> Vec<(Rc<str>, u32)> {
    let start = stmts.first().map_or(0, |s| s.span.lo);
    let funcs = stmts.iter().filter(|s| matches!(s.kind, StmtKind::Func(_)));
    let others = stmts.iter().filter(|s| !matches!(s.kind, StmtKind::Func(_)));
    let hoisted = funcs.flat_map(|s| declarations(s).into_iter().map(move |(name, _)| (name, start)));
    hoisted.chain(others.flat_map(|s| declarations(s).into_iter().map(move |(name, _)| (name, s.span.hi)))).collect()
}

/// A file's module frame.
pub fn module_layout(program: &[Stmt]) -> Layout {
    // A module's frame lasts the run: every slot is kept.
    Rc::new(declared(program).into_iter().map(|(name, _)| name).collect())
}

fn builtin(name: &str) -> Option<u32> {
    static INDEX: OnceLock<HashMap<&'static str, u32>> = OnceLock::new();
    INDEX.get_or_init(|| BUILTINS.iter().enumerate().map(|(i, b)| (b.name, i as u32)).collect()).get(name).copied()
}

/// Resolve a whole file, after its static checks.
pub fn resolve(program: &mut [Stmt]) {
    let mut r = Resolver { scopes: Vec::new(), holders: 0, found: None, seen: HashSet::new() };
    r.enter(declared(program), true);
    r.stmts(program);
}

/// A use of a name that no scope declares and that isn't a builtin: a `NameError` when a run
/// reaches it (`v2 check`, INTERNALS 19.3).
pub struct Undeclared {
    pub name: Rc<str>,
    pub span: Span,
    /// The name is assigned to (`x = 1`), not read.
    pub assigning: bool,
    /// The names a run has in scope there, innermost scope first, each in slot order (19.3): in
    /// the scopes of the function the use is in (or the file's, outside any), what is declared
    /// before the use; in the scopes outside that function, the file's included, every name, as
    /// when it is called.
    pub own: Vec<Rc<str>>,
    /// The file's names a run doesn't have yet there: declared after a use outside any function.
    pub pending: Vec<Rc<str>>,
}

/// Resolve a whole file, as `resolve`, and list the uses of names nothing declares.
pub fn undeclared(program: &mut [Stmt]) -> Vec<Undeclared> {
    let mut r = Resolver { scopes: Vec::new(), holders: 0, found: Some(Vec::new()), seen: HashSet::new() };
    r.enter(declared(program), true);
    r.stmts(program);
    r.found.unwrap_or_default()
}

struct Scope {
    names: HashMap<Rc<str>, u32>,
    /// Where a run has each slot's name, by slot (`declared`): a use at or after it sees it.
    from: Vec<u32>,
    /// A function's own scope: the scopes outside it are complete by the time it is called.
    function: bool,
    /// Whether this scope is a frame at run time. A scope without one declares nothing.
    frame: bool,
    /// The slots a function made inside the scope uses: kept when the scope ends (5.6).
    kept: Vec<bool>,
    /// The names in slot order.
    order: Vec<Rc<str>>,
}

struct Resolver {
    scopes: Vec<Scope>,
    /// Functions, engine blocks and imports seen so far: what could keep a frame (`Body.reusable`).
    holders: u32,
    /// `undeclared`'s list; `None` for a run.
    found: Option<Vec<Undeclared>>,
    /// The names and lines `found` has.
    seen: HashSet<(Rc<str>, u32)>,
}

impl Resolver {
    fn enter(&mut self, names: Vec<(Rc<str>, u32)>, frame: bool) {
        let index = names.iter().enumerate().map(|(i, (n, _))| (n.clone(), i as u32)).collect();
        let from = names.iter().map(|(_, at)| *at).collect();
        let kept = vec![false; names.len()];
        let order = names.into_iter().map(|(n, _)| n).collect();
        self.scopes.push(Scope { names: index, from, frame, function: false, kept, order });
    }

    /// The scope just resolved, as its layout: its names, and the slots functions inside use.
    fn leave(&mut self) -> Layout {
        let s = self.scopes.pop().expect("entered");
        Rc::new(crate::syntax::ast::Names::new(s.order, s.kept))
    }

    /// Where a use of `name` at `at` looks first: the innermost scope that declares it. One
    /// outside the function the use is in is kept when its scope ends (5.6); so is any slot of
    /// that name further out, which the use falls back to by name when the slot it resolves to
    /// is empty (used before its declaration ran).
    fn find(&mut self, name: &str, at: u32) -> Loc {
        let mut hops = 0;
        let mut crossed = false;
        let mut found = None;
        for scope in self.scopes.iter_mut().rev() {
            if let Some(&index) = scope.names.get(name) {
                match found {
                    None => {
                        if crossed {
                            scope.kept[index as usize] = true;
                        }
                        found = Some(Loc::Slot { hops, index });
                        let early = scope.from[index as usize] > at;
                        if !crossed && !early {
                            break;
                        }
                    }
                    Some(_) if crossed => scope.kept[index as usize] = true,
                    Some(_) => {}
                }
            }
            hops += u32::from(scope.frame);
            crossed |= scope.function;
        }
        if let Some(loc) = found {
            return loc;
        }
        match builtin(name) {
            Some(i) => Loc::Builtin(i),
            None => {
                // A NameError's did-you-mean lists the names in reach (5.9).
                self.keep_reach();
                Loc::Unresolved
            }
        }
    }

    /// Every slot of the scopes outside the function being resolved kept: one that holds a block
    /// or names something no scope declares asks for any name in reach in its errors' hints
    /// (12.1, 5.9), after those scopes may have ended (5.6).
    fn keep_reach(&mut self) {
        let mut crossed = false;
        for scope in self.scopes.iter_mut().rev() {
            if crossed {
                scope.kept.iter_mut().for_each(|k| *k = true);
            }
            crossed |= scope.function;
        }
    }

    /// `find`, noting a name nothing declares when `undeclared` asked for them.
    fn use_name(&mut self, name: &Rc<str>, span: Span, assigning: bool) -> Loc {
        let loc = self.find(name, span.lo);
        if let (Loc::Unresolved, Some(_)) = (loc, &self.found) {
            // Once per name and line: `nope + nope` is one mistake.
            if !self.seen.insert((name.clone(), span.line)) {
                return loc;
            }
            let (mut own, mut pending) = (Vec::new(), Vec::new());
            let mut inside = true;
            for (k, scope) in self.scopes.iter().enumerate().rev() {
                let mut names: Vec<(&Rc<str>, u32)> = scope.names.iter().map(|(n, i)| (n, *i)).collect();
                names.sort_by_key(|(_, i)| *i);
                for (n, i) in names {
                    if !inside || scope.from[i as usize] <= span.lo {
                        own.push(n.clone());
                    } else if k == 0 {
                        pending.push(n.clone());
                    }
                }
                inside &= !scope.function;
            }
            let u = Undeclared { name: name.clone(), span, assigning, own, pending };
            self.found.as_mut().expect("checked above").push(u);
        }
        loc
    }

    /// `name`'s slot in the scope that declares it, the innermost one.
    fn bind(&self, name: &mut Name) {
        if let Some(&index) = self.scopes.last().and_then(|s| s.names.get(&name.text)) {
            name.slot = index;
        }
    }

    fn stmts(&mut self, list: &mut [Stmt]) {
        list.iter_mut().for_each(|s| self.stmt(s));
    }

    /// A body in a frame of its own, unless it needs none (5.6).
    fn body(&mut self, b: &mut Body) {
        let names = declared(&b.stmts);
        let frame = !names.is_empty() || b.stmts.iter().any(creates_function);
        self.enter(names, frame);
        let holders = self.holders;
        self.stmts(&mut b.stmts);
        b.reusable = self.holders == holders;
        let layout = self.leave();
        b.layout = frame.then_some(layout);
    }

    /// A body whose frame also holds `first` (loop variables, the catch name).
    fn body_with(&mut self, b: &mut Body, first: Vec<&mut Name>) {
        let mut names: Vec<(Rc<str>, u32)> = first.iter().map(|n| (n.text.clone(), 0)).collect();
        names.extend(declared(&b.stmts));
        self.enter(names, true);
        for n in first {
            self.bind(n);
        }
        let holders = self.holders;
        self.stmts(&mut b.stmts);
        b.reusable = self.holders == holders;
        b.layout = Some(self.leave());
    }

    fn func(&mut self, f: &mut FuncDecl) {
        // A parameter is there once its default (if any) has run: a default sees the earlier ones
        // (5.7 step 4), and the body's hoisted funcs come after (step 5).
        let params = f.params.iter().map(|(n, d)| (n.text.clone(), d.as_ref().map_or(n.span.hi, |d| d.span.hi)));
        let mut names: Vec<(Rc<str>, u32)> = params.chain(f.rest.iter().map(|r| (r.text.clone(), r.span.hi))).collect();
        if let FuncBody::Block(b) = &f.body {
            names.extend(declared(&b.stmts));
        }
        self.enter(names, true);
        self.scopes.last_mut().expect("just entered").function = true;
        for (n, default) in &mut f.params {
            self.bind(n);
            if let Some(d) = default {
                self.expr(d);
            }
        }
        if let Some(r) = &mut f.rest {
            self.bind(r);
        }
        match &mut f.body {
            FuncBody::Block(b) => self.stmts(&mut b.stmts),
            FuncBody::Expr(e) => self.expr(e),
        }
        f.layout = self.leave();
    }

    fn block(&mut self, b: &mut Rc<EngineBlock>) {
        self.holders += 1;
        self.keep_reach();
        let b = Rc::get_mut(b).expect("nothing else holds a block during resolution");
        for (_, e) in &mut b.args {
            self.expr(e);
        }
    }

    fn stmt(&mut self, s: &mut Stmt) {
        match &mut s.kind {
            StmtKind::Let(n, value) => {
                self.bind(n);
                if let Some(e) = value {
                    self.expr(e);
                }
            }
            StmtKind::Const(n, e) => {
                self.bind(n);
                self.expr(e);
            }
            StmtKind::Expr(e) | StmtKind::Throw(e) | StmtKind::Return(Some(e)) => self.expr(e),
            StmtKind::Return(None) | StmtKind::Break | StmtKind::Continue => {}
            StmtKind::EngineImport(_) | StmtKind::Extern(_) => self.holders += 1,
            StmtKind::Assign { target, value, .. } => {
                match target {
                    Target::Name(n, loc) => *loc = self.use_name(&n.text, n.span, true),
                    Target::Member(o, _) => self.expr(o),
                    Target::Index(o, i, _) => {
                        self.expr(o);
                        self.expr(i);
                    }
                }
                self.expr(value);
            }
            StmtKind::If { arms, else_ } => {
                for (cond, body) in arms {
                    self.expr(cond);
                    self.body(body);
                }
                if let Some(b) = else_ {
                    self.body(b);
                }
            }
            StmtKind::While { cond, body } => {
                self.expr(cond);
                self.body(body);
            }
            StmtKind::For { first, second, iter, body } => {
                match iter {
                    ForIter::Value(e) => self.expr(e),
                    ForIter::Range(a, b) => {
                        self.expr(a);
                        self.expr(b);
                    }
                }
                self.body_with(body, std::iter::once(first).chain(second.as_mut()).collect());
            }
            StmtKind::Try { body, catch, finally } => {
                self.body(body);
                if let Some((name, b)) = catch {
                    self.body_with(b, name.iter_mut().collect());
                }
                if let Some(b) = finally {
                    self.body(b);
                }
            }
            StmtKind::Func(f) => {
                self.holders += 1;
                let f = Rc::get_mut(f).expect("nothing else holds a function during resolution");
                if let Some(n) = &mut f.name {
                    self.bind(n);
                }
                self.func(f);
            }
            StmtKind::Import { alias, .. } => {
                self.holders += 1;
                self.bind(alias);
            }
            StmtKind::Block(b) => self.block(b),
            StmtKind::Lang { entries, .. } => entries.iter_mut().for_each(|(_, e)| self.expr(e)),
        }
    }

    fn expr(&mut self, e: &mut Expr) {
        match &mut e.kind {
            ExprKind::Null | ExprKind::Bool(_) | ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Str(_) | ExprKind::Bytes(_) => {}
            ExprKind::Name(n, loc) => *loc = self.use_name(n, e.span, false),
            ExprKind::FStr(parts) => {
                for p in parts {
                    if let FPart::Expr { expr, .. } = p {
                        self.expr(expr);
                    }
                }
            }
            ExprKind::List(items) => items.iter_mut().for_each(|x| self.expr(x)),
            ExprKind::Dict(entries) => {
                for (k, v) in entries {
                    if let DictKey::Computed(k) = k {
                        self.expr(k);
                    }
                    self.expr(v);
                }
            }
            ExprKind::Unary(_, _, x) | ExprKind::OptChain(x) | ExprKind::Member { obj: x, .. } => self.expr(x),
            ExprKind::Binary(_, _, a, b) | ExprKind::And(a, b) | ExprKind::Or(a, b) | ExprKind::Coalesce(a, b) => {
                self.expr(a);
                self.expr(b);
            }
            ExprKind::Ternary(c, a, b) => {
                self.expr(c);
                self.expr(a);
                self.expr(b);
            }
            ExprKind::Call { callee, args, .. } => {
                self.expr(callee);
                for a in args {
                    match a {
                        Arg::Pos(x) | Arg::Named(_, x) | Arg::Spread(x) => self.expr(x),
                    }
                }
            }
            ExprKind::Index { obj, index, .. } => {
                self.expr(obj);
                self.expr(index);
            }
            ExprKind::Slice { obj, lo, hi, .. } => {
                self.expr(obj);
                for x in [lo, hi].into_iter().flatten() {
                    self.expr(x);
                }
            }
            ExprKind::Func(f) => {
                self.holders += 1;
                self.func(Rc::get_mut(f).expect("nothing else holds a function during resolution"));
            }
            ExprKind::Block(b) => self.block(b),
        }
    }
}

/// A statement that makes a closure over the body it sits in, not counting bodies nested in it,
/// which have their own frames (5.6's cycle trimming goes by frame).
fn creates_function(s: &Stmt) -> bool {
    let block = |b: &EngineBlock| b.args.iter().any(|(_, e)| has_function(e));
    match &s.kind {
        StmtKind::Let(_, Some(e)) | StmtKind::Const(_, e) | StmtKind::Expr(e) | StmtKind::Throw(e) | StmtKind::Return(Some(e)) => has_function(e),
        StmtKind::Assign { target, value, .. } => {
            let t = match target {
                Target::Name(..) => false,
                Target::Member(o, _) => has_function(o),
                Target::Index(o, i, _) => has_function(o) || has_function(i),
            };
            t || has_function(value)
        }
        StmtKind::If { arms, .. } => arms.iter().any(|(cond, _)| has_function(cond)),
        StmtKind::While { cond, .. } => has_function(cond),
        StmtKind::For { iter: ForIter::Value(e), .. } => has_function(e),
        StmtKind::For { iter: ForIter::Range(a, b), .. } => has_function(a) || has_function(b),
        StmtKind::Func(_) => true,
        StmtKind::Block(b) => block(b),
        StmtKind::Lang { entries, .. } => entries.iter().any(|(_, e)| has_function(e)),
        _ => false,
    }
}

fn has_function(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Func(_) => true,
        ExprKind::Null | ExprKind::Bool(_) | ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Str(_) | ExprKind::Bytes(_) | ExprKind::Name(..) => false,
        ExprKind::FStr(parts) => parts.iter().any(|p| matches!(p, FPart::Expr { expr, .. } if has_function(expr))),
        ExprKind::List(items) => items.iter().any(has_function),
        ExprKind::Dict(entries) => entries.iter().any(|(k, v)| matches!(k, DictKey::Computed(k) if has_function(k)) || has_function(v)),
        ExprKind::Unary(_, _, x) | ExprKind::OptChain(x) | ExprKind::Member { obj: x, .. } => has_function(x),
        ExprKind::Binary(_, _, a, b) | ExprKind::And(a, b) | ExprKind::Or(a, b) | ExprKind::Coalesce(a, b) => has_function(a) || has_function(b),
        ExprKind::Ternary(c, a, b) => has_function(c) || has_function(a) || has_function(b),
        ExprKind::Call { callee, args, .. } => {
            has_function(callee) || args.iter().any(|a| matches!(a, Arg::Pos(x) | Arg::Named(_, x) | Arg::Spread(x) if has_function(x)))
        }
        ExprKind::Index { obj, index, .. } => has_function(obj) || has_function(index),
        ExprKind::Slice { obj, lo, hi, .. } => has_function(obj) || [lo, hi].into_iter().flatten().any(|x| has_function(x)),
        ExprKind::Block(b) => b.args.iter().any(|(_, x)| has_function(x)),
    }
}
