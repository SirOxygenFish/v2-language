//! Typed code in built programs (INTERNALS 23.2): C on plain numbers, made at build time from the
//! syntax tree. A function at a file's top level that only works on ints, floats, bools and null
//! (arithmetic, comparisons, `if`, `while`, `for` over a range, calls of such functions with
//! exactly their positional arguments; also `throw`, `assert` and `type(x) == "int"`) gets a C function on `int64_t`, `double` and `int` for each
//! list of argument types its calls give it (at most `MAX_SPECS`), and a loop of such statements
//! anywhere gets one for the types its names hold. The types are guessed when the program is
//! built: a name's from its declaration (`let x = 0.0`, `let n = int(…)`), a parameter's from the
//! calls. Where the typed code starts it checks them (each name's tag, and that a called name
//! still holds that function), and runs only when they hold. It works on copies and bails where
//! the general code would raise or might act otherwise (a `throw`, an overflow, a division by zero, a call
//! deeper than 5.9 allows, a stack the general code's frames could fill), having written nothing
//! back; the general code then runs from the same place. Nothing it skips can
//! be seen: these statements make no object, print nothing and call nothing else.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::rc::Rc;

pub(super) mod infer;
mod numbers;

use infer::Types;
pub(super) use numbers::int_lit;
use numbers::{bin_c, bin_ty, c_type, join, truthy, Refuse, Ty, NUMBERS};
use crate::syntax::ast::{Arg, BinOp, Body, Expr, ExprKind, ForIter, FuncBody, FuncDecl, Loc, Name, Part, Stmt, StmtKind, Target, UnOp};
use crate::syntax::span::FileId;

type R<T> = Result<T, Refuse>;

/// Most argument lists one function gets typed code for.
const MAX_SPECS: usize = 4;
/// Bails after which an entry stops trying its typed code.
const MAX_BAILS: u32 = 3;
/// Most braces open at once: clang takes 256.
const MAX_NEST: usize = 200;
/// How a typed function bails: straight to the entry, whichever calls are open, as none of them holds
/// anything. With no check after each call the C compiler also puts a function's calls of itself in
/// line, as it does with C's own.
const LEAVE: &str = "static void *v2t_out[5];
static __attribute__((noinline, noreturn, cold)) void v2t_leave(void) { __builtin_longjmp(v2t_out, 1); }
";

fn addr<T>(x: &T) -> usize {
    x as *const T as usize
}

fn plain(t: Ty) -> bool {
    matches!(t, Ty::Int | Ty::Float | Ty::Bool | Ty::Null)
}

/// A scope as the resolver counts them (5.6): a file's top level, a function's call frame, or a
/// body with a layout.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
enum Scope {
    Module(u32),
    Func(usize),
    Body(usize),
}

/// A name's place: its scope and slot.
type Var = (Scope, u32);

#[derive(Clone, Copy)]
enum Decl<'a> {
    Let(Option<&'a Expr>),
    Const(&'a Expr),
    Func(&'a FuncDecl),
    Param(&'a FuncDecl, usize),
    Range,
}

/// What the whole program declares and where each name goes, found once.
#[derive(Default)]
struct Index<'a> {
    decls: HashMap<Var, Decl<'a>>,
    /// Each name use's place: name expressions by the expression's address, assignment targets
    /// and declarations by the name's.
    uses: HashMap<usize, Var>,
    /// The names further out that a use means while that one isn't declared yet, when it may not be.
    further: HashMap<usize, Vec<Var>>,
    /// The names such a use may mean: one of them may be looked up by name as the program runs.
    by_name: HashSet<Var>,
    /// The scopes open at each loop statement and in each function, outermost first.
    stacks: HashMap<usize, Vec<Scope>>,
    /// Calls whose callee is a name: its place and the arguments.
    calls: Vec<(Var, &'a [Arg])>,
    /// Each scope's names, to check the resolver's hops against.
    names: HashMap<Scope, Vec<Rc<str>>>,
    /// The functions a file's top level declares (`func`), by address.
    module_fns: HashSet<usize>,
    /// What the walk has seen declared so far, and the name uses (as in `uses`) whose own function has
    /// surely declared the name by then: control gets past a `let` only through it.
    seen: HashSet<Var>,
    sure: HashSet<usize>,
    /// The functions whose defaults are being walked, and the name uses there of what their own bodies
    /// declare, which isn't there yet then, not even a `func`.
    binding: Vec<Scope>,
    early: HashSet<usize>,
    /// The names an assignment may change, and those of them it may in a function made in their
    /// scope: what is called can change these.
    changed: HashSet<Var>,
    reached: HashSet<Var>,
    /// A name whose hops led to another name: the scopes here are not the resolver's, so nothing
    /// gets typed code.
    broken: bool,
    stack: Vec<Scope>,
}

impl<'a> Index<'a> {
    fn file(&mut self, file: FileId, program: &'a [Stmt]) {
        let sc = Scope::Module(file.0);
        let layout = crate::syntax::resolve::module_layout(program);
        self.names.insert(sc, layout.iter().cloned().collect());
        self.stack = vec![sc];
        for s in program {
            self.stmt(s);
        }
        self.stack.clear();
    }

    fn var(&mut self, loc: Loc, text: &str) -> Option<Var> {
        let Loc::Slot { hops, index } = loc else { return None };
        let n = self.stack.len();
        let Some(&sc) = (hops as usize).checked_add(1).filter(|&h| h <= n).map(|h| &self.stack[n - h]) else {
            self.broken = true;
            return None;
        };
        if self.names.get(&sc).and_then(|ns| ns.get(index as usize)).map(|t| &**t) != Some(text) {
            debug_assert!(false, "typed code: the name '{text}' isn't where its hops lead");
            self.broken = true;
            return None;
        }
        Some((sc, index))
    }

    /// `at` uses the name `v`, called `text` (`uses`, `sure`, `further`).
    fn used(&mut self, at: usize, v: Var, text: &str) {
        self.uses.insert(at, v);
        let own = self.stack.iter().rev().take_while(|s| **s != v.0).all(|s| !matches!(s, Scope::Func(_)));
        if own && self.seen.contains(&v) {
            self.sure.insert(at);
            return;
        }
        if self.binding.contains(&v.0) {
            self.early.insert(at);
        }
        let outer = self.stack.iter().rev().skip_while(|s| **s != v.0).skip(1);
        let more: Vec<Var> = outer.filter_map(|s| Some((*s, self.names.get(s)?.iter().rposition(|n| &**n == text)? as u32))).collect();
        self.by_name.insert(v);
        self.by_name.extend(&more);
        if !more.is_empty() {
            self.further.insert(at, more);
        }
    }

    fn enter(&mut self, sc: Scope, names: &[Rc<str>]) {
        self.names.insert(sc, names.to_vec());
        self.stack.push(sc);
    }

    fn declare(&mut self, name: &Name, d: Decl<'a>) {
        let v = self.bind(name);
        self.decls.insert(v, d);
    }

    /// The innermost scope's `name`, declared here.
    fn bind(&mut self, name: &Name) -> Var {
        let v = (*self.stack.last().expect("a scope"), name.slot);
        self.uses.insert(addr(name), v);
        self.seen.insert(v);
        v
    }

    /// The slots an assignment to the name `text` here may change: that of the innermost scope which
    /// has it, and those further out while it may not be declared yet (5.6's way by name).
    fn assign(&mut self, text: &str) {
        let mut crossed = false;
        for &sc in self.stack.iter().rev() {
            if let Some(i) = self.names.get(&sc).and_then(|ns| ns.iter().rposition(|n| &**n == text)) {
                let v = (sc, i as u32);
                self.changed.insert(v);
                if crossed {
                    self.reached.insert(v);
                } else if self.seen.contains(&v) {
                    return;
                }
            }
            crossed |= matches!(sc, Scope::Func(_));
        }
    }

    fn body(&mut self, b: &'a Body) {
        match &b.layout {
            Some(l) => {
                self.enter(Scope::Body(addr(b)), l);
                for s in &b.stmts {
                    self.stmt(s);
                }
                self.stack.pop();
            }
            None => {
                for s in &b.stmts {
                    self.stmt(s);
                }
            }
        }
    }

    /// A body whose scope program.rs opens itself (a loop's, a catch's): always one. `first` are the names
    /// it starts with, a range's counter when `range`.
    fn own_body<'n>(&mut self, b: &'a Body, first: impl IntoIterator<Item = &'n Name>, range: bool) {
        let Some(l) = &b.layout else {
            self.broken = true;
            return;
        };
        let sc = Scope::Body(addr(b));
        self.enter(sc, l);
        for n in first {
            let v = self.bind(n);
            if range {
                self.decls.insert(v, Decl::Range);
            }
        }
        for s in &b.stmts {
            self.stmt(s);
        }
        self.stack.pop();
    }

    fn func(&mut self, d: &'a FuncDecl) {
        let sc = Scope::Func(addr(d));
        self.enter(sc, &d.layout);
        self.stacks.insert(addr(d), self.stack.clone());
        self.binding.push(sc);
        for (i, (p, def)) in d.params.iter().enumerate() {
            if let Some(e) = def {
                self.expr(e);
            }
            let v = self.bind(p);
            self.decls.insert(v, Decl::Param(d, i));
        }
        if let Some(r) = &d.rest {
            self.bind(r);
        }
        self.binding.pop();
        match &d.body {
            FuncBody::Block(b) => {
                for s in &b.stmts {
                    self.stmt(s);
                }
            }
            FuncBody::Expr(e) => self.expr(e),
        }
        self.stack.pop();
    }

    fn stmt(&mut self, s: &'a Stmt) {
        match &s.kind {
            StmtKind::Let(n, e) => {
                if let Some(e) = e {
                    self.expr(e);
                }
                self.declare(n, Decl::Let(e.as_ref()));
            }
            StmtKind::Const(n, e) => {
                self.expr(e);
                self.declare(n, Decl::Const(e));
            }
            StmtKind::Expr(e) | StmtKind::Throw(e) | StmtKind::Return(Some(e)) => self.expr(e),
            StmtKind::Lang { entries, .. } => entries.iter().for_each(|(_, e)| self.expr(e)),
            StmtKind::Return(None) | StmtKind::Break | StmtKind::Continue => {}
            StmtKind::Assign { target, value, .. } => {
                self.expr(value);
                match target {
                    Target::Name(n, loc) => {
                        self.assign(&n.text);
                        if let Some(v) = self.var(*loc, &n.text) {
                            self.used(addr(n), v, &n.text);
                        }
                    }
                    Target::Member(o, _) => self.expr(o),
                    Target::Index(o, i, _) => {
                        self.expr(o);
                        self.expr(i);
                    }
                }
            }
            StmtKind::If { arms, else_ } => {
                for (c, b) in arms {
                    self.expr(c);
                    self.body(b);
                }
                if let Some(b) = else_ {
                    self.body(b);
                }
            }
            StmtKind::While { cond, body } => {
                self.stacks.insert(addr(s), self.stack.clone());
                self.expr(cond);
                self.body(body);
            }
            StmtKind::For { first, second, iter, body } => {
                self.stacks.insert(addr(s), self.stack.clone());
                let range = match iter {
                    ForIter::Range(a, b) => {
                        self.expr(a);
                        self.expr(b);
                        true
                    }
                    ForIter::Value(e) => {
                        self.expr(e);
                        false
                    }
                };
                self.own_body(body, std::iter::once(first).chain(second), range && second.is_none());
            }
            StmtKind::Try { body, catch, finally } => {
                self.body(body);
                if let Some((name, b)) = catch {
                    self.own_body(b, name, false);
                }
                if let Some(b) = finally {
                    self.body(b);
                }
            }
            StmtKind::Func(d) => {
                if let Some(n) = &d.name {
                    self.declare(n, Decl::Func(d));
                    if matches!(self.stack.last(), Some(Scope::Module(_))) {
                        self.module_fns.insert(addr(&**d));
                    }
                }
                self.func(d);
            }
            StmtKind::Block(b) => b.args.iter().for_each(|(_, x)| self.expr(x)),
            StmtKind::Import { alias, .. } => {
                self.bind(alias);
            }
            StmtKind::EngineImport(_) | StmtKind::Extern(_) => {}
        }
    }

    fn expr(&mut self, e: &'a Expr) {
        match &e.kind {
            ExprKind::Name(n, loc) => {
                if let Some(v) = self.var(*loc, n) {
                    self.used(addr(e), v, n);
                }
            }
            ExprKind::Call { callee, args, .. } => {
                e.children(|x| self.expr(x));
                if let Some(&v) = self.uses.get(&addr(&**callee)) {
                    self.calls.push((v, args));
                }
            }
            ExprKind::Func(d) => self.func(d),
            _ => e.children(|x| self.expr(x)),
        }
    }
}

/// What a unit of typed code uses, for its entry's checks.
#[derive(Default, Clone)]
struct Uses {
    /// Names of a file's top level it reads or writes (as C statics, `g<id>`).
    globals: BTreeSet<Var>,
    /// Names it assigns (the top level's and the outer ones).
    written: BTreeSet<Var>,
    /// A loop's names from the scopes around it (not the top level), in `x[]`'s order.
    outer: Vec<Var>,
    /// The typed functions it calls.
    callees: BTreeSet<usize>,
    /// The names it calls, each with the function it must hold.
    fns: BTreeMap<Var, usize>,
}

struct Spec<'a> {
    decl: &'a FuncDecl,
    args: Vec<Ty>,
    ret: Ty,
    ok: bool,
    uses: Uses,
    /// The whole C function `tw<k>`.
    c: String,
}

/// A loop with typed code: `tr<k>`.
pub(super) struct Region {
    k: usize,
    range: bool,
    /// The scopes open at the loop, outermost (its file's top level) first.
    stack: Vec<Scope>,
    uses: Uses,
    /// Its C locals and its code, between the entry's checks and `done:`.
    decls: String,
    code: String,
}

/// How a name that is a C variable is kept: a `V` that may hold something to let go of, one that may hold a
/// list or a dict with nothing in it to let go of, one that never holds anything, one that is lent what something else
/// holds as long as it is there, or a C number, when it is of that one kind and nothing looks it up by name.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Held {
    Value,
    Flat,
    Plain,
    Lent,
    Number(u16),
}

impl Held {
    fn of(kinds: u16, flat: bool) -> Held {
        match kinds & !infer::PLAIN {
            0 => Held::Plain,
            _ if flat => Held::Flat,
            _ => Held::Value,
        }
    }

    /// The end of the runtime's functions that let go of one: `v2_rel`, `v2_rel_flat`; nothing to call for the rest.
    pub(super) fn end(self) -> Option<&'static str> {
        match self {
            Held::Value => Some(""),
            Held::Flat => Some("_flat"),
            // (Debug builds count it, to look whether it is still there.)
            Held::Lent => cfg!(debug_assertions).then_some("_lent"),
            Held::Plain | Held::Number(_) => None,
        }
    }
}

/// The typed code of a program: found before its general code is made, written into it at the
/// end (`c`).
#[derive(Default)]
pub(super) struct Plan<'a> {
    ix: Index<'a>,
    /// What the program's names and expressions can hold.
    types: Types,
    guesses: RefCell<HashMap<Var, Ty>>,
    specs: Vec<Spec<'a>>,
    spec_of: HashMap<(usize, Vec<Ty>), usize>,
    regions: HashMap<usize, Region>,
    statics: RefCell<BTreeMap<Var, usize>>,
}

impl<'a> Plan<'a> {
    /// `imports`: the file each import statement finds, by its own file and place.
    pub(super) fn new(files: &[(FileId, &'a [Stmt])], imports: &HashMap<(u32, u32), u32>) -> Plan<'a> {
        let mut p = Plan::default();
        for &(file, program) in files {
            p.ix.file(file, program);
        }
        if p.ix.broken {
            return Plan::default();
        }
        p.types = Types::new(&p.ix, files, imports);
        // Debug builds' `V2_TEST_NO_TYPED` (22.2): the general code alone, to compare with.
        if cfg!(debug_assertions) && std::env::var_os("V2_TEST_NO_TYPED").is_some() {
            return p;
        }
        // Each function's argument types at its calls, as guessed: the first lists to make.
        let mut wants = Vec::new();
        for &(v, args) in &p.ix.calls {
            let Some(d) = p.candidate(v) else { continue };
            if args.len() != d.params.len() {
                continue;
            }
            let tys: Option<Vec<Ty>> = args.iter().map(|a| if let Arg::Pos(x) = a { Some(p.guess_expr(x)) } else { None }).collect();
            if let Some(tys) = tys.filter(|t| t.iter().all(|&t| plain(t))) {
                wants.push((d, tys));
            }
        }
        p.add(wants);
        loop {
            p.solve();
            let wants = p.find_regions(files);
            if !p.add(wants) {
                break;
            }
        }
        p
    }

    /// The function `callee` names, when nothing can change that: a `func` whose name the program never
    /// assigns to, there before anything of its scope runs, but for that function's own defaults.
    pub(super) fn known(&self, callee: &Expr) -> Option<&'a FuncDecl> {
        let v = self.ix.uses.get(&addr(callee))?;
        match self.ix.decls.get(v)? {
            Decl::Func(d) if !self.ix.changed.contains(v) && !self.ix.early.contains(&addr(callee)) => Some(d),
            _ => None,
        }
    }

    /// The kinds of value `e` can give (`infer::INT` and so on), and those of the items of its lists.
    pub(super) fn kinds(&self, e: &Expr) -> u16 {
        self.types.of(e)
    }

    pub(super) fn item_kinds(&self, e: &Expr) -> u16 {
        self.types.items(e)
    }

    /// How many items the lists that `e` can give have for good, the fewest and the most.
    pub(super) fn lengths(&self, e: &Expr) -> Option<(usize, usize)> {
        self.types.lengths(e)
    }

    /// Where `key` is among the entries of the dicts that `e` can give, for good, and the most entries one can have.
    pub(super) fn entry(&self, e: &Expr, key: &str) -> Option<(usize, usize)> {
        self.types.entry(e, key)
    }

    /// The kinds of value a name can hold (`n`: where it is declared or assigned to), and what an assignment
    /// to a member or an item of `obj` can find there.
    pub(super) fn name_kinds(&self, n: &Name) -> u16 {
        self.ix.uses.get(&addr(n)).map_or(infer::ALL, |&v| self.types.name(v))
    }

    /// Whether the method call `call` of a dict can't be of a function under that name in it.
    pub(super) fn plain_method(&self, call: &Expr) -> bool {
        !self.types.owned(call)
    }

    pub(super) fn place_kinds(&self, obj: &Expr) -> u16 {
        self.types.place(obj)
    }

    /// What `e` gives, kept in a `V`; and what the target `n` holds.
    pub(super) fn held(&self, e: &Expr) -> Held {
        Held::of(self.types.of(e), self.types.flat(e))
    }

    pub(super) fn held_by(&self, n: &Name) -> Held {
        self.ix.uses.get(&addr(n)).map_or(Held::Value, |&v| Held::of(self.types.name(v), self.types.flat_name(v)))
    }

    /// Whether the name declared at `n` keeps its first value, and nothing looks it up by name.
    pub(super) fn settled(&self, n: &Name) -> bool {
        self.ix.uses.get(&addr(n)).is_some_and(|v| !self.ix.changed.contains(v) && !self.ix.by_name.contains(v))
    }

    /// Whether what `e` gives (a name, an item or a member) is held where it is as long as the name declared at `n`, or
    /// the loop `n`, needs it; and whether the argument `e` of a call isn't even moved until that is over.
    pub(super) fn stays<T>(&self, e: &Expr, n: &T) -> bool {
        self.types.stays(&self.ix, e, n, true)
    }

    pub(super) fn still_there(&self, e: &Expr) -> bool {
        self.types.stays(&self.ix, e, e, false)
    }

    /// Whether nothing in the loop `s` changes the lists or dicts it goes over, which `e` gives.
    pub(super) fn same(&self, e: &Expr, s: &Stmt) -> bool {
        self.types.same(e, s)
    }

    /// How the names of a function, or of a body, are kept when they are C variables, by slot.
    pub(super) fn function_slots(&self, d: &FuncDecl) -> Rc<[Held]> {
        self.slots(Scope::Func(addr(d)), d.layout.len())
    }

    pub(super) fn body_slots(&self, b: &Body) -> Rc<[Held]> {
        self.slots(Scope::Body(addr(b)), b.layout.as_ref().map_or(0, |l| l.len()))
    }

    /// The same names, each with whether it always has a text, bytes, a list or a dict, one of these, and nothing looks it
    /// up by name: then that object has a C variable of its own.
    pub(super) fn function_objects(&self, d: &FuncDecl) -> Rc<[bool]> {
        self.objects(Scope::Func(addr(d)), d.layout.len())
    }

    pub(super) fn body_objects(&self, b: &Body) -> Rc<[bool]> {
        self.objects(Scope::Body(addr(b)), b.layout.as_ref().map_or(0, |l| l.len()))
    }

    fn objects(&self, sc: Scope, n: usize) -> Rc<[bool]> {
        (0..n as u32).map(|i| matches!(self.types.name((sc, i)), infer::STR | infer::BYTES | infer::LIST | infer::DICT) && !self.ix.by_name.contains(&(sc, i))).collect()
    }

    fn slots(&self, sc: Scope, n: usize) -> Rc<[Held]> {
        let held = |i| {
            let v = (sc, i);
            let kinds = self.types.name(v);
            let constant = matches!(self.ix.decls.get(&v), Some(Decl::Const(_))) && self.ix.changed.contains(&v);
            match kinds {
                infer::INT | infer::FLOAT | infer::BOOL if !constant && !self.ix.by_name.contains(&v) => Held::Number(kinds),
                _ => Held::of(kinds, self.types.flat_name(v)),
            }
        };
        (0..n as u32).map(held).collect()
    }

    /// Whether nothing but its own function's statements assigns to the name that `at` uses: an
    /// expression, or a target's `Name`.
    pub(super) fn steady<T>(&self, at: &T) -> bool {
        self.ix.uses.get(&addr(at)).is_some_and(|v| !self.ix.reached.contains(v))
    }

    /// Whether `d` never assigns to its parameter `i`.
    pub(super) fn keeps(&self, d: &FuncDecl, i: usize) -> bool {
        let sc = Scope::Func(addr(d));
        self.ix.names.contains_key(&sc) && !self.ix.changed.contains(&(sc, i as u32))
    }

    /// Whether the name `e` is surely declared where it is read.
    pub(super) fn declared(&self, e: &Expr) -> bool {
        self.ix.sure.contains(&addr(e))
    }

    /// Whether the target `n` is surely declared there, and no constant: an assignment needs no look.
    pub(super) fn settable(&self, n: &Name) -> bool {
        let constant = |v| matches!(self.ix.decls.get(v), Some(Decl::Const(_)));
        self.ix.sure.contains(&addr(n)) && self.ix.uses.get(&addr(n)).is_some_and(|v| !constant(v))
    }

    /// The function a name holds, if typed code can call it: a `func` of a file's top level
    /// whose locals are C variables (`sealed`, 23.2), without `...rest`.
    fn candidate(&self, v: Var) -> Option<&'a FuncDecl> {
        match self.ix.decls.get(&v) {
            Some(Decl::Func(d)) if self.ix.module_fns.contains(&addr(*d)) && d.rest.is_none() && super::program::sealed(d) => Some(d),
            _ => None,
        }
    }

    /// New argument lists to make code for; whether there was one.
    fn add(&mut self, wants: Vec<(&'a FuncDecl, Vec<Ty>)>) -> bool {
        let mut any = false;
        for (d, args) in wants {
            let key = (addr(d), args.clone());
            if self.spec_of.contains_key(&key) || self.specs.iter().filter(|s| addr(s.decl) == addr(d)).count() >= MAX_SPECS {
                continue;
            }
            self.spec_of.insert(key, self.specs.len());
            self.specs.push(Spec { decl: d, args, ret: Ty::Bot, ok: true, uses: Uses::default(), c: String::new() });
            any = true;
        }
        any
    }

    /// Every function's result type, to a fixed point (a call's is `Bot` until known), then its
    /// C; one that can't be made fails its callers too.
    fn solve(&mut self) {
        loop {
            let mut changed = false;
            let mut wants = Vec::new();
            for k in 0..self.specs.len() {
                if !self.specs[k].ok {
                    continue;
                }
                let mut w = self.unit_fn(k, false);
                wants.append(&mut w.wants);
                let (ok, ret) = match w.result {
                    Ok(()) => (true, w.ret),
                    Err(_) => (false, Ty::Bot),
                };
                if ok != self.specs[k].ok || ret != self.specs[k].ret {
                    self.specs[k].ok = ok;
                    self.specs[k].ret = ret;
                    changed = true;
                }
            }
            changed |= self.add(wants);
            if !changed {
                break;
            }
        }
        loop {
            let mut failed = false;
            for k in 0..self.specs.len() {
                if !self.specs[k].ok {
                    continue;
                }
                let mut w = self.unit_fn(k, true);
                let made = w.result.is_ok().then(|| (self.spec_c(k, &w), std::mem::take(&mut w.uses)));
                drop(w);
                match made {
                    Some((c, uses)) => {
                        self.specs[k].uses = uses;
                        self.specs[k].c = c;
                    }
                    None => {
                        self.specs[k].ok = false;
                        failed = true;
                    }
                }
            }
            if !failed {
                break;
            }
        }
    }

    /// Function `k`'s analysis, to its own fixed point; with `emit`, then its C from those types.
    fn unit_fn(&self, k: usize, emit: bool) -> W<'_, 'a> {
        let d = self.specs[k].decl;
        let stack = &self.ix.stacks[&addr(d)];
        let run = |types, emit| {
            let mut w = W::new(self, stack[..stack.len() - 1].to_vec(), true, emit, types);
            w.stack.push(Scope::Func(addr(d)));
            w.result = w.fn_body(d, &self.specs[k].args);
            w
        };
        let mut types = BTreeMap::new();
        loop {
            let mut w = run(types, false);
            if w.result.is_err() || w.changed {
                if w.result.is_err() {
                    return w;
                }
                types = std::mem::take(&mut w.types);
                continue;
            }
            return if emit { run(std::mem::take(&mut w.types), true) } else { w };
        }
    }

    fn spec_c(&self, k: usize, w: &W) -> String {
        let s = &self.specs[k];
        let mut o = String::new();
        let params: String = s.args.iter().enumerate().map(|(i, &t)| format!("{} p{i}, ", c_type(t).unwrap_or("int"))).collect();
        let _ = writeln!(o, "static inline {} tw{k}({params}int64_t d) {{", c_type(s.ret).unwrap_or("int"));
        o.push_str(&w.decls());
        let _ = writeln!(o, "    if (d < 0 || V2_STACK_LOW) goto bail;");
        o.push_str(&w.code);
        let _ = writeln!(o, "    return 0;\nbail:\n    v2t_leave();\n}}\n");
        o
    }

    /// The loops with typed code, outermost first (a loop inside one has none of its own), and
    /// the argument lists their calls want.
    fn find_regions(&mut self, files: &[(FileId, &'a [Stmt])]) -> Vec<(&'a FuncDecl, Vec<Ty>)> {
        let mut loops = Vec::new();
        for &(_, program) in files {
            for s in program {
                loops_in(s, &mut loops);
            }
        }
        self.regions.clear();
        let mut wants = Vec::new();
        let mut skip: HashSet<usize> = HashSet::new();
        for (s, inner) in loops {
            if skip.contains(&addr(s)) {
                continue;
            }
            let stack = &self.ix.stacks[&addr(s)];
            let mut types = BTreeMap::new();
            let mut w = loop {
                let mut w = W::new(self, stack.clone(), false, false, types);
                w.result = w.region(s);
                if w.result.is_err() || !w.changed {
                    break w;
                }
                types = std::mem::take(&mut w.types);
            };
            wants.append(&mut w.wants);
            if w.result.is_err() {
                continue;
            }
            let types = std::mem::take(&mut w.types);
            let mut w = W::new(self, stack.clone(), false, true, types);
            w.result = w.region(s);
            if w.result.is_err() {
                continue;
            }
            // (A loop that can raise leaves the ones inside it theirs: once errors that the program
            // catches have sent it to the general code for good, they still run as typed code.)
            if !w.raises {
                skip.extend(inner);
            }
            let k = self.regions.len();
            let range = matches!(s.kind, StmtKind::For { .. });
            let region = Region { k, range, stack: stack.clone(), decls: w.decls(), code: std::mem::take(&mut w.code), uses: std::mem::take(&mut w.uses) };
            self.regions.insert(addr(s), region);
        }
        wants
    }

    /// A name's type as its declaration guesses it (`Other` when it can't).
    fn guess(&self, v: Var) -> Ty {
        if let Some(&t) = self.guesses.borrow().get(&v) {
            return t;
        }
        // A cycle (`let a = b`, `let b = a`) is no guess.
        self.guesses.borrow_mut().insert(v, Ty::Other);
        let t = match self.ix.decls.get(&v) {
            Some(Decl::Let(Some(e)) | Decl::Const(e)) => self.guess_expr(e),
            Some(Decl::Let(None)) => Ty::Null,
            Some(Decl::Range) => Ty::Int,
            Some(Decl::Param(d, i)) => self.guess_param(d, *i),
            _ => Ty::Other,
        };
        let t = if plain(t) { t } else { Ty::Other };
        self.guesses.borrow_mut().insert(v, t);
        t
    }

    /// What a call gives: each argument in the order it is written, with the parameter it is for,
    /// then the defaults of those left out. `None` for a call that fails or spreads a list.
    pub(super) fn given(d: &'a FuncDecl, args: &'a [Arg]) -> Option<Vec<(usize, &'a Expr)>> {
        let mut all: Vec<(usize, &Expr)> = Vec::new();
        for (k, a) in args.iter().enumerate() {
            let (i, x) = match a {
                Arg::Pos(x) => (k, x),
                Arg::Named(n, x) => (d.params.iter().position(|(p, _)| p.text == n.text)?, x),
                Arg::Spread(_) => return None,
            };
            if i >= d.params.len() || all.iter().any(|&(j, _)| j == i) {
                return None;
            }
            all.push((i, x));
        }
        for (i, (_, default)) in d.params.iter().enumerate() {
            if !all.iter().any(|&(j, _)| j == i) {
                all.push((i, default.as_ref()?));
            }
        }
        Some(all)
    }

    /// A parameter's type at every call of its function (named by its name), when they agree.
    fn guess_param(&self, d: &'a FuncDecl, i: usize) -> Ty {
        let mut t = Ty::Bot;
        for &(v, args) in &self.ix.calls {
            if !matches!(self.ix.decls.get(&v), Some(Decl::Func(f)) if addr(*f) == addr(d)) {
                continue;
            }
            let x = Self::given(d, args).and_then(|all| all.into_iter().find(|&(j, _)| j == i));
            t = join(t, x.map_or(Ty::Other, |(_, x)| self.guess_expr(x)));
        }
        t
    }

    fn guess_expr(&self, e: &Expr) -> Ty {
        match &e.kind {
            ExprKind::Null => Ty::Null,
            ExprKind::Bool(_) => Ty::Bool,
            ExprKind::Int(_) => Ty::Int,
            ExprKind::Float(_) => Ty::Float,
            ExprKind::Name(..) => self.ix.uses.get(&addr(e)).map_or(Ty::Other, |&v| self.guess(v)),
            ExprKind::Unary(UnOp::Neg, _, x) => match self.guess_expr(x) {
                t @ (Ty::Int | Ty::Float) => t,
                _ => Ty::Other,
            },
            ExprKind::Unary(UnOp::Not, ..) => Ty::Bool,
            ExprKind::Binary(op, _, a, b) => bin_ty(*op, self.guess_expr(a), self.guess_expr(b)).unwrap_or(Ty::Other),
            ExprKind::And(a, b) | ExprKind::Or(a, b) | ExprKind::Ternary(_, a, b) => join(self.guess_expr(a), self.guess_expr(b)),
            ExprKind::Coalesce(a, b) => match self.guess_expr(a) {
                Ty::Null => self.guess_expr(b),
                t => t,
            },
            ExprKind::Call { callee, .. } => match callee.kind {
                ExprKind::Name(ref n, Loc::Builtin(_)) => match &**n {
                    "int" | "len" => Ty::Int,
                    "float" => Ty::Float,
                    _ => Ty::Other,
                },
                _ => Ty::Other,
            },
            _ => Ty::Other,
        }
    }

    fn global_id(&self, v: Var) -> usize {
        let mut s = self.statics.borrow_mut();
        let n = s.len();
        *s.entry(v).or_insert(n)
    }

    /// The start of function `d`'s `fx<n>`: its typed code for each argument list it has, run
    /// when the arguments have those types.
    pub(super) fn fx_entry(&self, d: &FuncDecl) -> Vec<String> {
        let specs = self.specs.iter().enumerate().filter(|(_, s)| s.ok && addr(s.decl) == addr(d));
        specs.map(|(k, s)| {
            let checks: String = s.args.iter().enumerate().map(|(i, &t)| format!("a[{i}].t == {} && ", tag(t))).collect();
            format!("if ({checks}v2t_fn_bails[{k}] < {MAX_BAILS} && te{k}(P, a, ret)) goto L_ret;")
        })
        .collect()
    }

    /// The loop statement's typed code, if it has some.
    pub(super) fn region(&self, s: &Stmt) -> Option<&Region> {
        self.regions.get(&addr(s))
    }

    /// Everything a unit's entry checks: the globals and the called names of it and of every
    /// function it may call.
    fn closure(&self, own: &Uses) -> Uses {
        let mut all = own.clone();
        let mut todo: Vec<usize> = own.callees.iter().copied().collect();
        let mut seen: HashSet<usize> = todo.iter().copied().collect();
        while let Some(k) = todo.pop() {
            let u = &self.specs[k].uses;
            all.globals.extend(u.globals.iter().copied());
            all.written.extend(u.written.iter().copied());
            all.fns.extend(u.fns.iter().map(|(&v, &d)| (v, d)));
            for &c in &u.callees {
                if seen.insert(c) {
                    todo.push(c);
                }
            }
        }
        all.callees = seen.into_iter().collect();
        all
    }

    /// The typed code's C, before the general code's functions: `fx` (the function symbol of a
    /// `FuncDecl`) and `frame` (the most stack a call of its general code takes) come from the
    /// general code.
    pub(super) fn c(&self, fx: &mut dyn FnMut(&'a FuncDecl) -> String, frame: &dyn Fn(usize) -> usize) -> String {
        let ok: Vec<usize> = (0..self.specs.len()).filter(|&k| self.specs[k].ok).collect();
        if ok.is_empty() && self.regions.is_empty() {
            return String::new();
        }
        let mut o = String::new();
        o.push_str("\n/* Typed code (INTERNALS 23.2). */\n#include <math.h>\n");
        o.push_str(NUMBERS);
        let _ = writeln!(o, "int v2t_fn_bails[{}], v2t_loop_bails[{}];", self.specs.len().max(1), self.regions.len().max(1));
        o.push_str(LEAVE);
        for (&v, &id) in self.statics.borrow().iter() {
            if let Some(ct) = c_type(self.guess(v)).filter(|_| self.guess(v) != Ty::Null) {
                let _ = writeln!(o, "static {ct} g{id};");
            }
        }
        for &k in &ok {
            let s = &self.specs[k];
            let params: Vec<String> = s.args.iter().enumerate().map(|(i, &t)| format!("{} p{i}", c_type(t).unwrap_or("int"))).collect();
            let _ = writeln!(o, "static inline {} tw{k}({}int64_t d);", c_type(s.ret).unwrap_or("int"), params.iter().map(|p| format!("{p}, ")).collect::<String>());
        }
        for &k in &ok {
            o.push_str(&self.specs[k].c);
        }
        // The entries: each checks what its code assumes, loads, runs and writes back.
        let entry_checks = |o: &mut String, u: &Uses, frame_of: &str, fx: &mut dyn FnMut(&'a FuncDecl) -> String| {
            for &v in &u.globals {
                let t = self.guess(v);
                let k = if u.written.contains(&v) { format!(" || {frame_of}->s[{}].konst", v.1) } else { String::new() };
                let _ = writeln!(o, "    if ({frame_of}->s[{}].t != {}{k}) return 0;", v.1, tag(t));
            }
            for (&v, &d) in &u.fns {
                // SAFETY: `d` is the address of a `FuncDecl` of the program, which outlives this.
                let sym = fx(unsafe { &*(d as *const FuncDecl) });
                let _ = writeln!(o, "    if ({frame_of}->s[{0}].t != T_FUNC || ((Func *){frame_of}->s[{0}].o)->fn != {sym}) return 0;", v.1);
            }
        };
        let loads = |u: &Uses, frame_of: &str| -> String {
            let mut s = String::new();
            for &v in &u.globals {
                let t = self.guess(v);
                if t != Ty::Null {
                    let _ = writeln!(s, "    g{} = {};", self.global_id(v), load(&format!("{frame_of}->s[{}]", v.1), t));
                }
            }
            s
        };
        let stores = |u: &Uses, frame_of: &str| -> String {
            let mut s = String::new();
            for &v in u.written.iter().filter(|v| u.globals.contains(v)) {
                let t = self.guess(v);
                if t != Ty::Null {
                    let _ = writeln!(s, "    {}", store(&format!("{frame_of}->s[{}]", v.1), &format!("g{}", self.global_id(v)), t));
                }
            }
            s
        };
        let bound = |u: &Uses| -> usize { u.callees.iter().map(|&k| frame(addr(self.specs[k].decl))).max().unwrap_or(1).max(1) };
        for &k in &ok {
            let s = &self.specs[k];
            let u = self.closure(&s.uses);
            let _ = writeln!(o, "int te{k}(Frame *P, V *a, V *ret) {{");
            entry_checks(&mut o, &u, "P", fx);
            o.push_str(&loads(&u, "P"));
            let _ = writeln!(o, "    int64_t d = v2_typed_room({});", bound(&u));
            let _ = writeln!(o, "    if (__builtin_setjmp(v2t_out)) {{ v2t_fn_bails[{k}]++; return 0; }}");
            let args: String = s.args.iter().enumerate().map(|(i, &t)| format!("{}, ", if t == Ty::Null { "0".into() } else { load(&format!("a[{i}]"), t) })).collect();
            let _ = writeln!(o, "    {} r = tw{k}({args}d);", c_type(s.ret).unwrap_or("int"));
            o.push_str(&stores(&u, "P"));
            let _ = writeln!(o, "    {}", if s.ret == Ty::Null { "*ret = V2_NULLV;".to_string() } else { store("(*ret)", "r", s.ret) });
            if s.ret != Ty::Null {
                let _ = writeln!(o, "    ret->w = {};", tag(s.ret));
            }
            let _ = writeln!(o, "    return 1;\n}}\n");
        }
        let mut regions: Vec<&Region> = self.regions.values().collect();
        regions.sort_by_key(|r| r.k);
        for r in regions {
            let u = self.closure(&r.uses);
            let _ = writeln!(o, "int tr{}(V **x, Frame *M, int64_t lo, int64_t hi) {{", r.k);
            let _ = writeln!(o, "    (void)x; (void)lo; (void)hi;");
            for (i, &v) in r.uses.outer.iter().enumerate() {
                let t = self.guess(v);
                let k = if u.written.contains(&v) { format!(" || x[{i}]->konst") } else { String::new() };
                let _ = writeln!(o, "    if (x[{i}]->t != {}{k}) return 0;", tag(t));
            }
            entry_checks(&mut o, &u, "M", fx);
            o.push_str(&r.decls);
            for (i, &v) in r.uses.outer.iter().enumerate() {
                let t = self.guess(v);
                if t != Ty::Null {
                    let _ = writeln!(o, "    {} o{i} = {};", c_type(t).unwrap_or("int"), load(&format!("(*x[{i}])"), t));
                }
            }
            o.push_str(&loads(&u, "M"));
            let _ = writeln!(o, "    int64_t d = v2_typed_room({}); (void)d;", bound(&u));
            if !u.callees.is_empty() {
                let _ = writeln!(o, "    if (__builtin_setjmp(v2t_out)) goto bail;");
            }
            if r.range {
                let _ = writeln!(o, "    int64_t ri = lo;");
            }
            o.push_str(&r.code);
            for (i, &v) in r.uses.outer.iter().enumerate() {
                let t = self.guess(v);
                if t != Ty::Null && u.written.contains(&v) {
                    let _ = writeln!(o, "    {}", store(&format!("(*x[{i}])"), &format!("o{i}"), t));
                }
            }
            o.push_str(&stores(&u, "M"));
            let _ = writeln!(o, "    return 1;\nbail:\n    v2t_loop_bails[{}]++;\n    return 0;\n}}\n", r.k);
        }
        o
    }
}

impl Plan<'_> {
    /// The entries' declarations, for the files that call them.
    pub(super) fn protos(&self) -> String {
        let mut o = String::from("extern int v2t_fn_bails[], v2t_loop_bails[];\n");
        for k in (0..self.specs.len()).filter(|&k| self.specs[k].ok) {
            let _ = writeln!(o, "int te{k}(Frame *P, V *a, V *ret);");
        }
        let mut ks: Vec<usize> = self.regions.values().map(|r| r.k).collect();
        ks.sort_unstable();
        for k in ks {
            let _ = writeln!(o, "int tr{k}(V **x, Frame *M, int64_t lo, int64_t hi);");
        }
        o
    }
}

impl Region {
    /// The call that runs it, given the C of its names' places (by the hops from the loop and
    /// the slot) and of its file's frame; `lo`/`hi` a range's bounds.
    pub(super) fn call(&self, place: &mut dyn FnMut(u32, u32) -> String, module: &str, lo: &str, hi: &str) -> String {
        let n = self.stack.len();
        let xs: Vec<String> = self.uses.outer.iter().map(|&(sc, slot)| {
            let pos = self.stack.iter().position(|&s| s == sc).expect("an outer name's scope is open at the loop");
            format!("&{}", place((n - 1 - pos) as u32, slot))
        })
        .collect();
        let x = if xs.is_empty() { "NULL".to_string() } else { format!("(V *[]){{{}}}", xs.join(", ")) };
        format!("v2t_loop_bails[{0}] < {MAX_BAILS} && tr{0}({x}, {module}, {lo}, {hi})", self.k)
    }

    /// The hops from the loop to its file's top level.
    pub(super) fn module_hops(&self) -> u32 {
        (self.stack.len() - 1) as u32
    }
}

fn tag(t: Ty) -> &'static str {
    match t {
        Ty::Int => "T_INT",
        Ty::Float => "T_FLOAT",
        Ty::Bool => "T_BOOL",
        _ => "T_NULL",
    }
}

/// A `V`'s number as C of type `t`.
fn load(v: &str, t: Ty) -> String {
    match t {
        Ty::Int => format!("{v}.i"),
        Ty::Float => format!("{v}.f"),
        _ => format!("({v}.i != 0)"),
    }
}

/// C `x` of type `t` into a `V` whose tag is already `t`'s.
fn store(v: &str, x: &str, t: Ty) -> String {
    match t {
        Ty::Int => format!("{v}.i = {x};"),
        Ty::Float => format!("{v}.f = {x};"),
        _ => format!("{v}.i = ({x}) != 0;"),
    }
}

/// The loop statements of `s` and below, each with the loops inside it.
fn loops_in<'a>(s: &'a Stmt, out: &mut Vec<(&'a Stmt, Vec<usize>)>) {
    let at = out.len();
    let is_loop = matches!(s.kind, StmtKind::While { .. } | StmtKind::For { .. });
    if is_loop {
        out.push((s, Vec::new()));
    }
    s.parts(&mut |p| {
        if let Part::Body(b) = p {
            b.stmts.iter().for_each(|x| loops_in(x, out));
        }
    });
    if let StmtKind::Func(d) = &s.kind {
        if let FuncBody::Block(b) = &d.body {
            b.stmts.iter().for_each(|x| loops_in(x, out));
        }
    }
    if is_loop {
        out[at].1 = out[at + 1..].iter().map(|(x, _)| addr(*x)).collect();
    }
}

/// Where a name is from a unit's point of view.
#[derive(PartialEq)]
enum Class {
    /// Declared inside it: a C local of its own.
    Inner,
    /// A file's top level: a C static, loaded and checked at the entry.
    Global,
    /// A scope around a loop: through `x[]`.
    Outer,
}

/// One walk over a unit: its analysis (`emit` false: types only, `Bot` allowed) or its C.
struct W<'p, 'a> {
    p: &'p Plan<'a>,
    /// The scopes open where the unit starts.
    outside: Vec<Scope>,
    /// The scopes it opened.
    stack: Vec<Scope>,
    is_fn: bool,
    emit: bool,
    types: BTreeMap<Var, Ty>,
    changed: bool,
    ret: Ty,
    result: R<()>,
    wants: Vec<(&'a FuncDecl, Vec<Ty>)>,
    uses: Uses,
    code: String,
    temps: Vec<Ty>,
    /// The loops open, and the braces.
    loops: usize,
    nest: usize,
    declared: HashSet<Var>,
    locals: BTreeMap<Var, usize>,
    /// Whether it has a `throw` or an assert.
    raises: bool,
}

impl<'p, 'a> W<'p, 'a> {
    fn new(p: &'p Plan<'a>, outside: Vec<Scope>, is_fn: bool, emit: bool, types: BTreeMap<Var, Ty>) -> W<'p, 'a> {
        W {
            p,
            outside,
            stack: Vec::new(),
            is_fn,
            emit,
            types,
            changed: false,
            ret: Ty::Bot,
            result: Ok(()),
            wants: Vec::new(),
            uses: Uses::default(),
            code: String::new(),
            temps: Vec::new(),
            loops: 0,
            nest: 0,
            declared: HashSet::new(),
            locals: BTreeMap::new(),
            raises: false,
        }
    }

    fn line(&mut self, s: impl AsRef<str>) {
        if self.emit {
            self.code.push_str("    ");
            self.code.push_str(s.as_ref());
            self.code.push('\n');
        }
    }

    fn open(&mut self, head: &str) -> R<()> {
        self.nest += 1;
        if self.nest > MAX_NEST {
            return Err(Refuse::Never);
        }
        self.line(format!("{head} {{"));
        Ok(())
    }

    fn close(&mut self) {
        self.nest -= 1;
        self.line("}");
    }

    /// A C temporary of type `t` (null: none).
    fn temp(&mut self, t: Ty) -> String {
        if t == Ty::Null || !self.emit {
            return "0".into();
        }
        self.temps.push(t);
        format!("t{}", self.temps.len() - 1)
    }

    /// The C locals: its names' and its temporaries'.
    fn decls(&self) -> String {
        let mut o = String::new();
        for (v, &n) in &self.locals {
            let t = self.types.get(v).copied().unwrap_or(Ty::Null);
            if let Some(ct) = c_type(t).filter(|_| t != Ty::Null) {
                let _ = writeln!(o, "    {ct} v{n} = 0;");
            }
        }
        for (k, &t) in self.temps.iter().enumerate() {
            let _ = writeln!(o, "    {} t{k} = 0;", c_type(t).unwrap_or("int"));
        }
        o
    }

    fn class(&self, v: Var) -> Class {
        if matches!(v.0, Scope::Module(_)) {
            Class::Global
        } else if self.outside.contains(&v.0) {
            Class::Outer
        } else {
            Class::Inner
        }
    }

    /// An outer or global name's type: its guess, which it must keep.
    fn fixed(&mut self, v: Var) -> R<Ty> {
        let t = self.p.guess(v);
        if !plain(t) {
            return Err(Refuse::Types);
        }
        match self.class(v) {
            Class::Global => {
                self.uses.globals.insert(v);
            }
            Class::Outer => {
                if self.is_fn {
                    return Err(Refuse::Never);
                }
                if !self.uses.outer.contains(&v) {
                    self.uses.outer.push(v);
                }
            }
            Class::Inner => unreachable!("fixed names are outside"),
        }
        Ok(t)
    }

    /// A name's C, from where it is.
    fn place(&mut self, v: Var, t: Ty) -> String {
        if t == Ty::Null {
            return "0".into();
        }
        match self.class(v) {
            Class::Inner => {
                let n = self.locals.len();
                format!("v{}", *self.locals.entry(v).or_insert(n))
            }
            Class::Global => format!("g{}", self.p.global_id(v)),
            Class::Outer => format!("o{}", self.uses.outer.iter().position(|&x| x == v).expect("recorded by fixed")),
        }
    }

    fn read(&mut self, v: Var) -> R<(String, Ty)> {
        if self.class(v) == Class::Inner {
            let t = self.types.get(&v).copied().unwrap_or(Ty::Bot);
            if self.emit && !self.declared.contains(&v) {
                // Read before its `let`: the general code's NameError.
                return Err(Refuse::Never);
            }
            return Ok((self.place(v, t), t));
        }
        let t = self.fixed(v)?;
        let x = self.place(v, t);
        if self.class(v) == Class::Global && t != Ty::Null {
            // A call could change it before the value is used: a copy, as the general code reads it.
            let c = self.temp(t);
            self.line(format!("{c} = {x};"));
            return Ok((c, t));
        }
        Ok((x, t))
    }

    /// `v = x`, `x` of type `t`.
    fn define(&mut self, v: Var, t: Ty, x: &str) -> R<()> {
        let to = if self.class(v) == Class::Inner {
            if self.emit && !self.declared.contains(&v) {
                return Err(Refuse::Never);
            }
            let old = self.types.get(&v).copied().unwrap_or(Ty::Bot);
            let new = join(old, t);
            if !(plain(new) || new == Ty::Bot) {
                return Err(Refuse::Types);
            }
            if new != old {
                self.types.insert(v, new);
                self.changed = true;
            }
            new
        } else {
            let g = self.fixed(v)?;
            if t != Ty::Bot && t != g {
                return Err(Refuse::Types);
            }
            self.uses.written.insert(v);
            g
        };
        if self.emit && to != Ty::Null {
            let d = self.place(v, to);
            self.line(format!("{d} = {x};"));
        }
        Ok(())
    }

    fn leave_scope(&mut self) {
        if let Some(sc) = self.stack.pop() {
            self.declared.retain(|v| v.0 != sc);
        }
    }

    fn fn_body(&mut self, d: &'a FuncDecl, args: &[Ty]) -> R<()> {
        let sc = Scope::Func(addr(d));
        for (i, ((p, _), &t)) in d.params.iter().zip(args).enumerate() {
            let v = (sc, p.slot);
            self.declared.insert(v);
            self.define(v, t, &format!("p{i}"))?;
        }
        match &d.body {
            FuncBody::Block(b) => {
                self.stmts(&b.stmts)?;
                if !ends(&b.stmts) {
                    self.ret = join(self.ret, Ty::Null);
                }
            }
            FuncBody::Expr(e) => {
                let (x, t) = self.ex(e)?;
                self.ret = join(self.ret, t);
                self.line(format!("return {x};"));
            }
        }
        if !(plain(self.ret) || self.ret == Ty::Bot) {
            return Err(Refuse::Types);
        }
        Ok(())
    }

    /// A loop statement as a region.
    fn region(&mut self, s: &'a Stmt) -> R<()> {
        match &s.kind {
            StmtKind::While { cond, body } => self.while_loop(cond, body),
            StmtKind::For { first, second: None, iter: ForIter::Range(_, _), body } => self.range_loop(first, None, body),
            _ => Err(Refuse::Never),
        }
    }

    fn stmts(&mut self, ss: &'a [Stmt]) -> R<()> {
        for s in ss {
            self.stmt(s)?;
        }
        Ok(())
    }

    fn body(&mut self, b: &'a Body) -> R<()> {
        if b.layout.is_some() {
            self.stack.push(Scope::Body(addr(b)));
            let r = self.stmts(&b.stmts);
            self.leave_scope();
            r
        } else {
            self.stmts(&b.stmts)
        }
    }

    /// An `if`'s body. One that ends in `throw` isn't typed code's, whatever it does first.
    fn arm(&mut self, b: &'a Body) -> R<()> {
        if matches!(b.stmts.last().map(|s| &s.kind), Some(StmtKind::Throw(_))) {
            self.leave();
            return Ok(());
        }
        self.body(b)
    }

    /// To the general code, which starts over from where this code started and raises the error.
    fn leave(&mut self) {
        self.raises = true;
        self.line("goto bail;");
    }

    fn stmt(&mut self, s: &'a Stmt) -> R<()> {
        match &s.kind {
            StmtKind::Let(n, e) => {
                let sc = *self.stack.last().ok_or(Refuse::Never)?;
                let (x, t) = match e {
                    Some(e) => self.ex(e)?,
                    None => ("0".into(), Ty::Null),
                };
                let v = (sc, n.slot);
                self.declared.insert(v);
                self.define(v, t, &x)
            }
            StmtKind::Expr(e) => {
                if let Some(cond) = assertion(e) {
                    let c = self.cond(cond)?;
                    self.raises = true;
                    self.line(format!("if (!{c}) goto bail;"));
                    return Ok(());
                }
                self.ex(e).map(|_| ())
            }
            StmtKind::Throw(_) => {
                self.leave();
                Ok(())
            }
            StmtKind::Assign { target: Target::Name(n, _), op, value } => {
                let v = *self.p.ix.uses.get(&addr(n)).ok_or(Refuse::Never)?;
                match op {
                    None => {
                        let (x, t) = self.ex(value)?;
                        self.define(v, t, &x)
                    }
                    Some((op, _)) => {
                        // The old value first, as the general code reads it.
                        let (old, to) = self.read(v)?;
                        let (x, tx) = self.ex(value)?;
                        let t = bin_ty(*op, to, tx)?;
                        let d = self.temp(t);
                        if self.emit && t != Ty::Null {
                            let c = bin_c(*op, (&old, to), (&x, tx), &d)?;
                            self.line(c);
                        }
                        self.define(v, t, &d)
                    }
                }
            }
            StmtKind::If { arms, else_ } => {
                for (c, b) in arms {
                    let c = self.cond(c)?;
                    self.open(&format!("if ({c})"))?;
                    self.arm(b)?;
                    self.line("} else {");
                }
                if let Some(b) = else_ {
                    self.arm(b)?;
                }
                arms.iter().for_each(|_| self.close());
                Ok(())
            }
            StmtKind::While { cond, body } => self.while_loop(cond, body),
            StmtKind::For { first, second: None, iter: ForIter::Range(a, b), body } => self.range_loop(first, Some((a, b)), body),
            StmtKind::Break | StmtKind::Continue if self.loops > 0 => {
                self.line(if matches!(s.kind, StmtKind::Break) { "break;" } else { "continue;" });
                Ok(())
            }
            StmtKind::Return(e) => {
                if !self.is_fn {
                    return Err(Refuse::Never);
                }
                let (x, t) = match e {
                    Some(e) => self.ex(e)?,
                    None => ("0".into(), Ty::Null),
                };
                self.ret = join(self.ret, t);
                if !(plain(self.ret) || self.ret == Ty::Bot) {
                    return Err(Refuse::Types);
                }
                self.line(format!("return {x};"));
                Ok(())
            }
            _ => Err(Refuse::Never),
        }
    }

    fn while_loop(&mut self, cond: &'a Expr, body: &'a Body) -> R<()> {
        self.open("for (;;)")?;
        self.go_on_if(cond)?;
        self.loops += 1;
        self.body(body)?;
        self.loops -= 1;
        self.close();
        Ok(())
    }

    /// Out of the loop unless `e` is true; the sides of `a && b` one after the other.
    fn go_on_if(&mut self, e: &'a Expr) -> R<()> {
        if let ExprKind::And(a, b) = &e.kind {
            self.go_on_if(a)?;
            return self.go_on_if(b);
        }
        let c = self.cond(e)?;
        self.line(format!("if (!{c}) break;"));
        Ok(())
    }

    /// `for first in a..b`; a region's bounds come in (`lo`, `hi`), its counter is `ri`.
    fn range_loop(&mut self, first: &'a Name, bounds: Option<(&'a Expr, &'a Expr)>, body: &'a Body) -> R<()> {
        let (i, end) = match bounds {
            None => ("ri".to_string(), "hi".to_string()),
            Some((a, b)) => {
                let (xa, ta) = self.ex(a)?;
                let (xb, tb) = self.ex(b)?;
                // Other bounds are the general code's TypeError.
                if !matches!(ta, Ty::Int | Ty::Bot) || !matches!(tb, Ty::Int | Ty::Bot) {
                    return Err(Refuse::Types);
                }
                let (i, e) = (self.temp(Ty::Int), self.temp(Ty::Int));
                self.line(format!("{i} = {xa}; {e} = {xb};"));
                (i, e)
            }
        };
        self.open(&format!("for (; {i} < {end}; {i}++)"))?;
        let sc = Scope::Body(addr(body));
        self.stack.push(sc);
        let v = (sc, first.slot);
        self.declared.insert(v);
        self.define(v, Ty::Int, &i)?;
        self.loops += 1;
        self.stmts(&body.stmts)?;
        self.loops -= 1;
        self.leave_scope();
        self.close();
        Ok(())
    }

    /// `e`'s truth.
    fn cond(&mut self, e: &'a Expr) -> R<String> {
        Ok(match &e.kind {
            ExprKind::And(a, b) | ExprKind::Or(a, b) => {
                let d = self.temp(Ty::Bool);
                let c = self.cond(a)?;
                self.line(format!("{d} = {c};"));
                self.open(&format!("if ({}{d})", if matches!(e.kind, ExprKind::And(..)) { "" } else { "!" }))?;
                let c = self.cond(b)?;
                self.line(format!("{d} = {c};"));
                self.close();
                d
            }
            ExprKind::Unary(UnOp::Not, _, x) => format!("(!{})", self.cond(x)?),
            _ => {
                let (x, t) = self.ex(e)?;
                truthy(&x, t)
            }
        })
    }

    fn ex(&mut self, e: &'a Expr) -> R<(String, Ty)> {
        let r = self.ex_(e)?;
        if self.emit && r.1 == Ty::Bot {
            return Err(Refuse::Types);
        }
        Ok(r)
    }

    fn ex_(&mut self, e: &'a Expr) -> R<(String, Ty)> {
        Ok(match &e.kind {
            ExprKind::Null => ("0".into(), Ty::Null),
            ExprKind::Bool(b) => (u8::from(*b).to_string(), Ty::Bool),
            ExprKind::Int(i) => (int_lit(*i), Ty::Int),
            ExprKind::Float(x) => (format!("v2_dbits({:#x}ULL)", x.to_bits()), Ty::Float),
            ExprKind::Name(_, Loc::Slot { .. }) => {
                let v = *self.p.ix.uses.get(&addr(e)).ok_or(Refuse::Never)?;
                self.read(v)?
            }
            ExprKind::Unary(UnOp::Neg, _, x) => {
                let (x, t) = self.ex(x)?;
                match t {
                    Ty::Int => {
                        let d = self.temp(t);
                        self.line(format!("if ({x} == (-9223372036854775807LL - 1)) goto bail; {d} = -{x};"));
                        (d, t)
                    }
                    Ty::Float => (format!("(-{x})"), t),
                    Ty::Bot => ("0".into(), t),
                    _ => return Err(Refuse::Types),
                }
            }
            ExprKind::Unary(UnOp::Not, _, x) => {
                let (x, t) = self.ex(x)?;
                (format!("(!{})", truthy(&x, t)), Ty::Bool)
            }
            ExprKind::Binary(op @ (BinOp::Eq | BinOp::Ne), _, a, b) if type_test(a, b).is_some() => {
                let (x, name) = type_test(a, b).expect("the guard's");
                let t = self.ex(x)?.1;
                (u8::from((type_name(t) == name) == (*op == BinOp::Eq)).to_string(), Ty::Bool)
            }
            ExprKind::Binary(op, _, a, b) => {
                let (xa, ta) = self.ex(a)?;
                let (xb, tb) = self.ex(b)?;
                let t = bin_ty(*op, ta, tb)?;
                if t == Ty::Bot {
                    return Ok(("0".into(), t));
                }
                let d = self.temp(t);
                if self.emit && t != Ty::Null {
                    let c = bin_c(*op, (&xa, ta), (&xb, tb), &d)?;
                    self.line(c);
                }
                (d, t)
            }
            ExprKind::And(a, b) | ExprKind::Or(a, b) => {
                let and = matches!(e.kind, ExprKind::And(..));
                let (xa, ta) = self.ex(a)?;
                let d = self.temp(ta);
                if ta != Ty::Null {
                    self.line(format!("{d} = {xa};"));
                }
                self.open(&format!("if ({}{})", if and { "" } else { "!" }, truthy(&d, ta)))?;
                let (xb, tb) = self.ex(b)?;
                let t = join(ta, tb);
                if !(plain(t) || t == Ty::Bot) || (self.emit && ta != tb) {
                    return Err(Refuse::Types);
                }
                if t != Ty::Null {
                    self.line(format!("{d} = {xb};"));
                }
                self.close();
                (d, t)
            }
            ExprKind::Coalesce(a, b) => {
                let (xa, ta) = self.ex(a)?;
                match ta {
                    Ty::Null => self.ex(b)?,
                    _ => (xa, ta),
                }
            }
            ExprKind::Ternary(c, a, b) => {
                let c = self.cond(c)?;
                // Its value's temporary, whose type both sides tell.
                let k = self.temps.len();
                self.temps.push(Ty::Null);
                self.open(&format!("if ({c})"))?;
                let (x, ta) = self.ex(a)?;
                self.line(format!("t{k} = {x};"));
                self.line("} else {");
                let (x, tb) = self.ex(b)?;
                self.line(format!("t{k} = {x};"));
                self.close();
                let t = join(ta, tb);
                if !(plain(t) || t == Ty::Bot) || (self.emit && ta != tb) {
                    return Err(Refuse::Types);
                }
                self.temps[k] = t;
                (format!("t{k}"), t)
            }
            ExprKind::Call { callee, args, .. } => self.call(callee, args)?,
            _ => return Err(Refuse::Never),
        })
    }

    fn call(&mut self, callee: &'a Expr, args: &'a [Arg]) -> R<(String, Ty)> {
        let v = *self.p.ix.uses.get(&addr(callee)).ok_or(Refuse::Never)?;
        let d = self.p.candidate(v).ok_or(Refuse::Never)?;
        // Its file's top level: the one the entry checks the name in.
        if self.outside.first() != Some(&v.0) {
            return Err(Refuse::Never);
        }
        let mut xs = vec![String::new(); d.params.len()];
        let mut ts = vec![Ty::Bot; d.params.len()];
        for (k, (i, x)) in Plan::given(d, args).ok_or(Refuse::Never)?.into_iter().enumerate() {
            // A default that isn't a literal is worked out in the function's own scope.
            if k >= args.len() && super::carried::literal(x).is_none() {
                return Err(Refuse::Never);
            }
            (xs[i], ts[i]) = self.ex(x)?;
        }
        self.uses.fns.insert(v, addr(d));
        if ts.contains(&Ty::Bot) {
            return Ok(("0".into(), Ty::Bot));
        }
        if !ts.iter().all(|&t| plain(t)) {
            return Err(Refuse::Types);
        }
        let Some(&k) = self.p.spec_of.get(&(addr(d), ts.clone())) else {
            self.wants.push((d, ts));
            return Ok(("0".into(), Ty::Bot));
        };
        let s = &self.p.specs[k];
        if !s.ok {
            return Err(Refuse::Types);
        }
        let t = s.ret;
        self.uses.callees.insert(k);
        if t == Ty::Bot {
            return Ok(("0".into(), t));
        }
        let r = self.temp(t);
        let args: String = xs.iter().map(|x| format!("{x}, ")).collect();
        let into = if t == Ty::Null { String::new() } else { format!("{r} = ") };
        self.line(format!("{into}tw{k}({args}d - 1);"));
        Ok((r, t))
    }
}

/// `assert(cond)` or `assert(cond, "text")`, whose text has nothing to work out: its condition.
fn assertion(e: &Expr) -> Option<&Expr> {
    match builtin_call(e, "assert")? {
        [Arg::Pos(c)] | [Arg::Pos(c), Arg::Pos(Expr { kind: ExprKind::Str(_), .. })] => Some(c),
        _ => None,
    }
}

/// `type(x) == "int"`, either way round: x and the name.
fn type_test<'a>(a: &'a Expr, b: &'a Expr) -> Option<(&'a Expr, &'a str)> {
    let (call, name) = match (&a.kind, &b.kind) {
        (_, ExprKind::Str(s)) => (a, s),
        (ExprKind::Str(s), _) => (b, s),
        _ => return None,
    };
    match builtin_call(call, "type")? {
        [Arg::Pos(x)] => Some((x, name)),
        _ => None,
    }
}

/// The arguments of a call of the builtin `name`.
fn builtin_call<'a>(e: &'a Expr, name: &str) -> Option<&'a [Arg]> {
    match &e.kind {
        ExprKind::Call { callee, args, .. } if matches!(&callee.kind, ExprKind::Name(n, Loc::Builtin(_)) if &**n == name) => Some(args),
        _ => None,
    }
}

/// `type()` of a value of type `t`.
fn type_name(t: Ty) -> &'static str {
    match t {
        Ty::Int => "int",
        Ty::Float => "float",
        Ty::Bool => "bool",
        Ty::Null => "null",
        _ => "",
    }
}

/// Whether a body's end can't be reached: every way through it returns, raises or loops for ever.
fn ends(ss: &[Stmt]) -> bool {
    match ss.last().map(|s| &s.kind) {
        Some(StmtKind::Return(_) | StmtKind::Throw(_)) => true,
        Some(StmtKind::If { arms, else_: Some(e) }) => arms.iter().all(|(_, b)| ends(&b.stmts)) && ends(&e.stmts),
        Some(StmtKind::While { cond: Expr { kind: ExprKind::Bool(true), .. }, body }) => !breaks(&body.stmts),
        Some(StmtKind::Try { body, catch, finally }) => {
            finally.as_ref().is_some_and(|b| ends(&b.stmts)) || ends(&body.stmts) && catch.as_ref().is_none_or(|(_, b)| ends(&b.stmts))
        }
        _ => false,
    }
}

/// Whether a `break` in the statements of a loop's body leaves that loop.
fn breaks(ss: &[Stmt]) -> bool {
    ss.iter().any(|s| match s.kind {
        StmtKind::Break => true,
        StmtKind::While { .. } | StmtKind::For { .. } => false,
        _ => {
            let mut any = false;
            s.parts(&mut |p| any |= matches!(p, Part::Body(b) if breaks(&b.stmts)));
            any
        }
    })
}
