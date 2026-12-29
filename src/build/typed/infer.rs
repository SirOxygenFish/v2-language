//! What each name and expression of a built program can hold, found for the whole program at once before its
//! C is made (INTERNALS 23.2). It is a proof, not a guess: the general code leaves out the tests of what
//! it says. Every way a value gets into a name, a list, a dict, a parameter or a result adds to what
//! that place may hold, over and over until nothing is added. A list is known by the expression that makes it,
//! and its items share one place; so is a dict, whose written-out keys have one each. What this can't follow (a
//! block's or a library's value, what they are given) may hold anything, and so may all that is in it. Of a list
//! or a dict that only literals make, it also finds whether its length or its keys can ever change.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

mod holds;

use super::{addr, ends, Index, Scope, Var};
use crate::syntax::ast::{Arg, BinOp, DictKey, EngineBlock, Expr, ExprKind, FPart, ForIter, FuncBody, FuncDecl, ImportItems, Loc, Name, Part, Selector, Stmt, StmtKind, Target, UnOp};
use crate::syntax::span::FileId;

/// The kinds of value, a bit each: `1 << T_…` of the C runtime (v2rt.h).
pub(in crate::build) const NULL: u16 = 1;
pub(in crate::build) const BOOL: u16 = 1 << 1;
pub(in crate::build) const INT: u16 = 1 << 2;
pub(in crate::build) const FLOAT: u16 = 1 << 3;
pub(in crate::build) const STR: u16 = 1 << 4;
pub(in crate::build) const BYTES: u16 = 1 << 5;
pub(in crate::build) const FOREIGN: u16 = 1 << 6;
pub(in crate::build) const LIST: u16 = 1 << 7;
pub(in crate::build) const DICT: u16 = 1 << 8;
pub(in crate::build) const FUNC: u16 = 1 << 9;
pub(in crate::build) const ERROR: u16 = 1 << 10;
pub(in crate::build) const ALL: u16 = (1 << 11) - 1;
/// Those that hold nothing to let go of.
pub(in crate::build) const PLAIN: u16 = NULL | BOOL | INT | FLOAT;

/// Passes over the program after which it is left unknown.
const MAX_PASSES: usize = 100;
/// Different lists and dicts in one place after which it may hold anything: sets of them cost time.
const MAX_MADE: usize = 1000;

/// What a value may be: its kinds, the lists among them (each by the cell of its items), the dicts (by their
/// shapes) and the functions.
#[derive(Clone, Default)]
struct Val {
    kinds: u16,
    lists: Vec<u32>,
    dicts: Vec<u32>,
    funcs: Vec<u32>,
    /// There may be other functions than `funcs`.
    open: bool,
}

/// Adds `more` to the sorted `to`: whether it has more now.
fn add(to: &mut Vec<u32>, more: &[u32]) -> bool {
    let n = to.len();
    for x in more {
        if let Err(at) = to.binary_search(x) {
            to.insert(at, *x);
        }
    }
    to.len() > n
}

impl Val {
    fn of(kinds: u16) -> Val {
        Val { kinds, ..Val::default() }
    }

    fn list(cell: u32) -> Val {
        Val { kinds: LIST, lists: vec![cell], ..Val::default() }
    }

    fn dict(shape: u32) -> Val {
        Val { kinds: DICT, dicts: vec![shape], ..Val::default() }
    }

    fn any() -> Val {
        Val { kinds: ALL, lists: vec![0], dicts: vec![0], funcs: Vec::new(), open: true }
    }

    /// Adds what `v` may be: whether that is more.
    fn add(&mut self, v: &Val) -> bool {
        let new = v.kinds & !self.kinds != 0 || v.open && !self.open;
        self.kinds |= v.kinds;
        self.open |= v.open;
        new | add(&mut self.lists, &v.lists) | add(&mut self.dicts, &v.dicts) | add(&mut self.funcs, &v.funcs)
    }

    /// This or `v`.
    fn or(mut self, v: &Val) -> Val {
        self.add(v);
        self
    }
}

/// A dict's fields: a cell for each key the program writes out, and one for those worked out as it runs.
struct Shape {
    fields: BTreeMap<Rc<str>, u32>,
    all: u32,
    /// The keys of the literals that make it, in their order.
    order: Option<Rc<[Rc<str>]>>,
    /// They differ, or a key may be removed.
    loose: bool,
}

/// The places values are kept in (cells), and the dicts' shapes. `None`: code this can't follow has it, and
/// it may hold anything; the first of each is that code's own.
#[derive(Default)]
struct Graph {
    cells: Vec<Option<Val>>,
    shapes: Vec<Option<Shape>>,
    /// How many items the lists have whose items are in a cell, each from its start: `None` when they differ, or
    /// that may change.
    lengths: HashMap<u32, Option<usize>>,
    changed: bool,
    /// The functions that code can call.
    out: Vec<u32>,
}

impl Graph {
    fn cell(&mut self) -> u32 {
        self.cells.push(Some(Val::default()));
        self.cells.len() as u32 - 1
    }

    fn shape(&mut self, fields: BTreeMap<Rc<str>, u32>) -> u32 {
        let all = self.cell();
        self.shapes.push(Some(Shape { fields, all, order: None, loose: false }));
        self.shapes.len() as u32 - 1
    }

    /// What the cell holds.
    fn get(&self, cell: u32) -> Val {
        self.cells[cell as usize].clone().unwrap_or_else(Val::any)
    }

    /// `v` gets into the cell.
    fn flow(&mut self, v: &Val, cell: u32) {
        let Some(to) = &mut self.cells[cell as usize] else { return self.give(v) };
        self.changed |= to.add(v);
        if to.lists.len() + to.dicts.len() > MAX_MADE {
            self.give_cell(cell);
        }
    }

    /// Code this can't follow gets `v`, and may do anything with what is in it: the next pass gives it that too,
    /// as what gets into those cells.
    fn give(&mut self, v: &Val) {
        self.out.extend(&v.funcs);
        let mut cells = v.lists.clone();
        for &s in &v.dicts {
            if let Some(s) = self.shapes[s as usize].take() {
                cells.extend(s.fields.values());
                cells.push(s.all);
            }
        }
        for c in cells {
            self.changed |= self.cells[c as usize].take().is_some();
        }
    }

    /// That code gets the cell, to read it and write to it.
    fn give_cell(&mut self, cell: u32) {
        self.give(&Val::list(cell));
    }

    /// The cell of a dict's `key`, or that of the keys worked out as the program runs.
    fn field(&mut self, shape: u32, key: Option<&str>) -> u32 {
        let Some(s) = &self.shapes[shape as usize] else { return 0 };
        let Some(key) = key else { return s.all };
        if let Some(&c) = s.fields.get(key) {
            return c;
        }
        let new = self.cell();
        self.changed = true;
        self.shapes[shape as usize].as_mut().expect("it was there").fields.insert(key.into(), new);
        new
    }

    /// `v` gets into a dict under `key`, or under one worked out as the program runs.
    fn put(&mut self, shape: u32, key: Option<&str>, v: &Val) {
        let to = self.field(shape, key);
        self.flow(v, to);
    }

    /// What reading a dict's `key`, or one worked out as the program runs, gives: that one may be any.
    fn read(&self, shape: u32, key: Option<&str>) -> Val {
        let Some(s) = &self.shapes[shape as usize] else { return Val::any() };
        let one = key.and_then(|k| s.fields.get(k));
        let cells = if key.is_some() { Vec::from_iter(one) } else { s.fields.values().collect() };
        cells.into_iter().fold(self.get(s.all), |v, &c| v.or(&self.get(c)))
    }

    /// What is in the lists, all of them.
    fn items(&self, lists: &[u32]) -> Val {
        lists.iter().fold(Val::default(), |v, &c| v.or(&self.get(c)))
    }

    /// The kinds of what the cell holds.
    fn kinds(&self, cell: u32) -> u16 {
        self.cells[cell as usize].as_ref().map_or(ALL, |v| v.kinds)
    }

    /// The lists of the cell get `n` items as they are made, or may get more or fewer later.
    fn long(&mut self, cell: u32, n: Option<usize>) {
        self.lengths.entry(cell).and_modify(|x| *x = x.filter(|_| *x == n)).or_insert(n);
    }

    /// A literal with these entries makes a dict of the shape.
    fn keyed(&mut self, shape: u32, entries: &[(DictKey, Expr)]) {
        let Some(s) = &mut self.shapes[shape as usize] else { return };
        let keys = || entries.iter().filter_map(|(k, _)| if let DictKey::Str(k, _) = k { Some(k) } else { None });
        match &s.order {
            Some(order) if order.len() == entries.len() && order.iter().eq(keys()) => {}
            None if crate::build::program::plain_keys(entries) => s.order = Some(keys().cloned().collect()),
            _ => s.loose = true,
        }
    }

    /// Whether what `v` may be holds nothing to let go of: a list or a dict of plain values, under keys that are the
    /// program's own.
    fn flat(&self, v: &Val) -> bool {
        let plain = |c: &u32| self.kinds(*c) & !PLAIN == 0;
        let own = |s: &u32| self.order(*s).is_some_and(|(_, all)| all) && self.shapes[*s as usize].iter().all(|s| s.fields.values().all(plain));
        v.kinds & !(PLAIN | LIST | DICT) == 0 && v.lists.iter().all(plain) && v.dicts.iter().all(own)
    }

    /// The keys that the shape's dicts begin with, each in its place for good, and whether none is ever added.
    fn order(&self, shape: u32) -> Option<(&[Rc<str>], bool)> {
        let s = self.shapes[shape as usize].as_ref().filter(|s| !s.loose)?;
        let order = s.order.as_deref()?;
        Some((order, order.len() == s.fields.len() && self.kinds(s.all) == 0))
    }
}

/// A function the program can call: one of its own, or one of the library (`decl` is `None`).
struct Fun<'a> {
    decl: Option<&'a FuncDecl>,
    name: Rc<str>,
    result: u32,
    /// The items of its rest parameter's list.
    rest: u32,
}

/// A call's arguments.
#[derive(Default)]
struct Given {
    pos: Vec<Val>,
    named: Vec<(Rc<str>, Val)>,
    /// From the first `...` on: what any of these may be.
    more: Option<Val>,
}

impl Given {
    fn all(&self) -> impl Iterator<Item = &Val> {
        self.pos.iter().chain(self.named.iter().map(|(_, v)| v)).chain(&self.more)
    }
}

/// What the program can hold (see the top of this file).
#[derive(Default)]
pub(super) struct Types {
    g: Graph,
    /// What each expression may give, by its address, and each name's cell.
    vals: HashMap<usize, Val>,
    vars: HashMap<Var, u32>,
    /// The kinds at the member or item an assignment is to, by the address of what has it.
    places: HashMap<usize, u16>,
    /// The method calls, by their addresses, that may be of a dict's own function.
    owned: HashSet<usize>,
    /// The program's functions by their addresses, and those that code this can't follow can call.
    fn_ids: HashMap<usize, u32>,
    escaped: HashSet<u32>,
    holds: holds::Holds,
    /// The one kind of number (or bool) in the lists of a cell whose items are kept as such (`Walk::forms`), and that of
    /// the list of `V`s that the runtime makes for a call.
    forms: HashMap<u32, u16>,
    packs: HashMap<usize, u16>,
}

impl Types {
    /// The kinds of value `e` can give; none, when it never gives one.
    pub(super) fn of(&self, e: &Expr) -> u16 {
        self.vals.get(&addr(e)).map_or(ALL, |v| v.kinds)
    }

    /// The kinds of the items of the lists `e` can give.
    pub(super) fn items(&self, e: &Expr) -> u16 {
        self.vals.get(&addr(e)).map_or(ALL, |v| v.lists.iter().fold(0, |kinds, &c| kinds | self.g.kinds(c)))
    }

    /// The kind of the items that the lists `e` can give have as C's numbers, when they do.
    pub(super) fn form(&self, e: &Expr) -> Option<u16> {
        self.forms.get(self.vals.get(&addr(e))?.lists.first()?).copied()
    }

    /// The same of the list that the runtime makes for the call `e`, with `V`s in it.
    pub(super) fn packs(&self, e: &Expr) -> Option<u16> {
        self.packs.get(&addr(e)).copied()
    }

    /// How many items the lists `e` can give have for good, the fewest and the most, when each does.
    pub(super) fn lengths(&self, e: &Expr) -> Option<(usize, usize)> {
        let lists = &self.vals.get(&addr(e))?.lists;
        lists.iter().try_fold((usize::MAX, 0), |(least, most), c| {
            let n = self.g.cells[*c as usize].as_ref().and(self.g.lengths.get(c).copied())??;
            Some((least.min(n), most.max(n)))
        })
    }

    /// The place of `key` among the entries of each dict that `e` can give, for good, and the most entries one can have.
    pub(super) fn entry(&self, e: &Expr, key: &str) -> Option<(usize, usize)> {
        let mut found = None;
        for &s in &self.vals.get(&addr(e))?.dicts {
            let (order, all) = self.g.order(s)?;
            let at = order.iter().position(|k| **k == *key)?;
            let (first, most) = found.unwrap_or((at, 0));
            if at != first {
                return None;
            }
            found = Some((at, if all { order.len().max(most) } else { usize::MAX }));
        }
        found
    }

    /// Whether what `e` gives, or what a name holds, has nothing in it to let go of (`Graph::flat`).
    pub(super) fn flat(&self, e: &Expr) -> bool {
        self.vals.get(&addr(e)).is_some_and(|v| self.g.flat(v))
    }

    pub(super) fn flat_name(&self, v: Var) -> bool {
        self.vars.get(&v).is_some_and(|&c| self.g.cells[c as usize].as_ref().is_some_and(|v| self.g.flat(v)))
    }

    pub(super) fn owned(&self, call: &Expr) -> bool {
        self.owned.contains(&addr(call))
    }

    pub(super) fn place(&self, obj: &Expr) -> u16 {
        self.places.get(&addr(obj)).copied().unwrap_or(ALL)
    }

    /// The kinds of value a name can hold once it is declared.
    pub(super) fn name(&self, v: Var) -> u16 {
        self.vars.get(&v).map_or(ALL, |&c| self.g.kinds(c))
    }

    /// `imports`, `asks`: `Plan::new`'s.
    pub(super) fn new<'a>(ix: &Index<'a>, files: &[(FileId, &'a [Stmt])], imports: &HashMap<(u32, u32), u32>, asks: bool) -> Types {
        let mut w = Walk {
            ix,
            imports,
            asks,
            g: Graph { cells: vec![None], shapes: vec![None], ..Graph::default() },
            vars: HashMap::new(),
            known: HashSet::new(),
            lists: HashMap::new(),
            alike: HashSet::new(),
            values: HashMap::new(),
            loose: HashSet::new(),
            dicts: HashMap::new(),
            inner: HashMap::new(),
            modules: HashMap::new(),
            fns: Vec::new(),
            fn_ids: HashMap::new(),
            lib_ids: HashMap::new(),
            escaped: HashSet::new(),
            result: None,
            file: 0,
            vals: HashMap::new(),
            places: HashMap::new(),
            owned: HashSet::new(),
        };
        for pass in 0.. {
            w.g.changed = false;
            for &(file, program) in files {
                w.file = file.0;
                for s in program {
                    w.stmt(s);
                }
            }
            if pass == 0 {
                w.others();
            }
            w.escape_out();
            if !w.g.changed {
                break;
            }
            if pass == MAX_PASSES {
                return Types::default();
            }
        }
        let forms = w.forms();
        let packs = w.values.iter().filter_map(|(c, at)| Some((*at, *forms.get(c)?))).collect();
        let mut t = Types { g: w.g, vals: w.vals, vars: w.vars, places: w.places, owned: w.owned, fn_ids: w.fn_ids, escaped: w.escaped, holds: holds::Holds::default(), forms, packs };
        t.look(ix, files, imports);
        t
    }
}

struct Walk<'a, 'i> {
    ix: &'i Index<'a>,
    imports: &'i HashMap<(u32, u32), u32>,
    asks: bool,
    g: Graph,
    /// Each name's cell, and the names whose declaration says what they hold.
    vars: HashMap<Var, u32>,
    known: HashSet<Var>,
    /// The items' cell of the lists an expression makes, the shape of its dicts, by its address; and those of
    /// the literals in the literal that has the cell, which share one: a table can have thousands.
    lists: HashMap<usize, u32>,
    dicts: HashMap<usize, u32>,
    inner: HashMap<(u32, bool), u32>,
    /// Of the lists that the runtime makes, by their cells: those that it gives the form of others, and those of `V`s, each
    /// with what `new_list` got for `at`.
    alike: HashSet<(u32, u32)>,
    values: HashMap<u32, usize>,
    /// The lists that something goes over, or reads or sets an item of, where what it does that with may also be no list,
    /// or the index no int.
    loose: HashSet<u32>,
    /// A file's names as the dict an import of it gives.
    modules: HashMap<u32, u32>,
    fns: Vec<Fun<'a>>,
    fn_ids: HashMap<usize, u32>,
    lib_ids: HashMap<&'static str, u32>,
    escaped: HashSet<u32>,
    /// The result's cell of the function whose body this is in, and the file.
    result: Option<u32>,
    file: u32,
    /// What the last pass found.
    vals: HashMap<usize, Val>,
    places: HashMap<usize, u16>,
    owned: HashSet<usize>,
}

impl<'a> Walk<'a, '_> {
    fn var(&mut self, v: Var) -> u32 {
        *self.vars.entry(v).or_insert_with(|| self.g.cell())
    }

    /// The name declared at `n` gets `v`.
    fn declare(&mut self, n: &Name, v: Val) {
        if let Some(&var) = self.ix.uses.get(&addr(n)) {
            self.known.insert(var);
            let c = self.var(var);
            self.g.flow(&v, c);
        }
    }

    /// The names some other way binds (an engine's import, `extern`, a language): anything.
    fn others(&mut self) {
        for (&sc, names) in &self.ix.names {
            for i in 0..names.len() as u32 {
                if !self.known.contains(&(sc, i)) {
                    let c = self.var((sc, i));
                    self.g.give_cell(c);
                }
            }
        }
    }

    /// What that code can call it calls with anything, and gets the result.
    fn escape_out(&mut self) {
        while let Some(f) = self.g.out.pop() {
            if !self.escaped.insert(f) {
                continue;
            }
            self.g.changed = true;
            let (rest, result) = (self.fns[f as usize].rest, self.fns[f as usize].result);
            self.g.give_cell(rest);
            self.g.give_cell(result);
            for i in 0..self.fns[f as usize].decl.map_or(0, |d| d.params.len()) {
                let p = self.param(f, i);
                self.g.give_cell(p);
            }
        }
    }

    fn param(&mut self, f: u32, i: usize) -> u32 {
        let d = self.fns[f as usize].decl.expect("a function of the program");
        self.var((Scope::Func(addr(d)), d.params[i].0.slot))
    }

    fn list_at(&mut self, at: usize) -> u32 {
        *self.lists.entry(at).or_insert_with(|| self.g.cell())
    }

    fn dict_at(&mut self, at: usize) -> u32 {
        *self.dicts.entry(at).or_insert_with(|| self.g.shape(BTreeMap::new()))
    }

    /// A new list made by the expression at `at`, with the items `v` can be: the runtime makes it, in the form of `from`.
    fn new_list(&mut self, at: usize, v: &Val, from: &[u32]) -> Val {
        let c = self.list_at(at);
        self.alike.extend(from.iter().map(|&x| (c, x)));
        if from.is_empty() {
            self.values.insert(c, at);
        }
        self.g.long(c, None);
        self.g.flow(v, c);
        Val::list(c)
    }

    /// The lists that have their items as C's numbers (v2rt.h's `form`), by their cells: those that hold nothing but ints,
    /// but floats or but bools, or nothing at all. Lists that one expression can give all have the same form, or none has one.
    fn forms(&self) -> HashMap<u32, u16> {
        let mut top: Vec<u32> = (0..self.g.cells.len() as u32).collect();
        fn find(top: &mut [u32], mut c: u32) -> u32 {
            while top[c as usize] != c {
                top[c as usize] = top[top[c as usize] as usize];
                c = top[c as usize];
            }
            c
        }
        for (c, x) in self.vals.values().flat_map(|v| v.lists.windows(2).map(|two| (two[0], two[1]))).chain(self.alike.iter().copied()) {
            let (a, b) = (find(&mut top, c), find(&mut top, x));
            top[a as usize] = b;
        }
        // (A list of `V`s that no expression of the program gets first stays one. So does a rest parameter's, and one that
        // is also used by the code for any value, which is slow with the other forms.)
        let made = self.values.iter().filter(|(_, at)| !self.vals.contains_key(at)).map(|(c, _)| *c);
        let values = made.chain(self.fns.iter().map(|f| f.rest)).chain(self.loose.iter().copied());
        let mut kinds = vec![0; top.len()];
        for (c, k) in (0..top.len() as u32).map(|c| (c, self.g.kinds(c))).chain(values.map(|c| (c, ALL))) {
            kinds[find(&mut top, c) as usize] |= k;
        }
        (0..top.len() as u32).filter_map(|c| Some((c, kinds[find(&mut top, c) as usize])).filter(|(_, k)| matches!(*k, BOOL | INT | FLOAT))).collect()
    }

    /// What `x` gives, written in a literal whose cell `c` it gets into.
    fn part(&mut self, x: &'a Expr, c: u32) {
        let dict = matches!(x.kind, ExprKind::Dict(_));
        if dict || matches!(x.kind, ExprKind::List(_)) {
            let made = if dict { &self.dicts } else { &self.lists }.get(&addr(x)).copied();
            if made.is_none() {
                let shared = self.inner.get(&(c, dict)).copied();
                let id = shared.unwrap_or_else(|| if dict { self.g.shape(BTreeMap::new()) } else { self.g.cell() });
                self.inner.insert((c, dict), id);
                if dict { &mut self.dicts } else { &mut self.lists }.insert(addr(x), id);
            }
        }
        let v = self.expr(x);
        self.g.flow(&v, c);
    }

    fn function(&mut self, d: &'a FuncDecl) -> Val {
        let id = match self.fn_ids.get(&addr(d)) {
            Some(&id) => id,
            None => self.new_fn(addr(d), Some(d), "".into()),
        };
        Val { kinds: FUNC, funcs: vec![id], ..Val::default() }
    }

    fn new_fn(&mut self, at: usize, decl: Option<&'a FuncDecl>, name: Rc<str>) -> u32 {
        let id = self.fns.len() as u32;
        let (result, rest) = (self.g.cell(), self.g.cell());
        self.fns.push(Fun { decl, name, result, rest });
        if decl.is_some() {
            self.fn_ids.insert(at, id);
        }
        id
    }

    /// The library's function `name`, if it has one.
    fn library(&mut self, name: &str) -> Option<Val> {
        let name = crate::runtime::builtins::BUILTINS.iter().find(|b| b.name == name)?.name;
        let id = match self.lib_ids.get(name) {
            Some(&id) => id,
            None => {
                let id = self.new_fn(0, None, name.into());
                self.lib_ids.insert(name, id);
                id
            }
        };
        Some(Val { kinds: FUNC, funcs: vec![id], ..Val::default() })
    }

    /// The names a use may mean: the one the resolver found, and those further out it means while that one
    /// isn't declared yet (5.6).
    fn meant(&self, at: usize) -> Vec<Var> {
        let more = self.ix.further.get(&at).into_iter().flatten();
        self.ix.uses.get(&at).into_iter().chain(more).copied().collect()
    }

    /// What reading the name `text` at `at` gives.
    fn read(&mut self, at: usize, text: &str, loc: Loc) -> Val {
        if let Loc::Unresolved = loc {
            return Val::any();
        }
        let mut v = Val::default();
        for var in self.meant(at) {
            let c = self.var(var);
            v.add(&self.g.get(c));
        }
        if !self.ix.sure.contains(&at) {
            if let Some(f) = self.library(text) {
                v.add(&f);
            }
        }
        v
    }

    // -- statements ------------------------------------------------------------------------------

    fn body(&mut self, stmts: &'a [Stmt]) {
        for s in stmts {
            self.stmt(s);
        }
    }

    fn stmt(&mut self, s: &'a Stmt) {
        match &s.kind {
            StmtKind::Let(n, e) => {
                let v = e.as_ref().map_or(Val::of(NULL), |e| self.expr(e));
                self.declare(n, v);
            }
            StmtKind::Const(n, e) => {
                let v = self.expr(e);
                self.declare(n, v);
            }
            StmtKind::Return(Some(e)) => {
                let v = self.expr(e);
                self.g.flow(&v, self.result.unwrap_or(0));
            }
            StmtKind::Return(None) => self.g.flow(&Val::of(NULL), self.result.unwrap_or(0)),
            StmtKind::Assign { target, op, value } => {
                let v = self.expr(value);
                self.assign(target, op.map(|(op, _)| op), v, value);
            }
            StmtKind::For { first, second, iter, body } => {
                let (a, b) = match iter {
                    ForIter::Range(x, y) => {
                        self.expr(x);
                        self.expr(y);
                        (Val::of(INT), Val::of(INT))
                    }
                    ForIter::Value(e) => {
                        let v = self.expr(e);
                        if v.kinds & !(LIST | NULL) != 0 || range_args(e).is_some() {
                            self.loose.extend(&v.lists);
                        }
                        self.each(&v)
                    }
                };
                match second {
                    Some(second) => {
                        self.declare(first, a);
                        self.declare(second, b);
                    }
                    // A dict's one variable is the key; any other's is the item.
                    None => {
                        let v = if let ForIter::Value(e) = iter { self.vals[&addr(e)].kinds } else { 0 };
                        let v = if v & DICT == 0 { b } else { b.or(&Val::of(STR)) };
                        self.declare(first, v);
                    }
                }
                self.body(&body.stmts);
            }
            StmtKind::Try { body, catch, finally } => {
                self.body(&body.stmts);
                if let Some((name, b)) = catch {
                    if let Some(n) = name {
                        self.declare(n, Val::of(ERROR));
                    }
                    self.body(&b.stmts);
                }
                if let Some(b) = finally {
                    self.body(&b.stmts);
                }
            }
            StmtKind::Func(d) => {
                let f = self.func(d);
                if let Some(n) = &d.name {
                    self.declare(n, f);
                }
            }
            StmtKind::Import { alias, .. } => {
                if let Some(&file) = self.imports.get(&(s.span.file.0, s.span.lo)) {
                    let v = self.module(file);
                    self.declare(alias, v);
                }
            }
            StmtKind::Lang { entries, .. } => {
                for (_, e) in entries {
                    let v = self.expr(e);
                    self.g.give(&v);
                }
            }
            StmtKind::Block(b) => {
                self.block(b);
            }
            StmtKind::Expr(_) | StmtKind::Throw(_) | StmtKind::If { .. } | StmtKind::While { .. } | StmtKind::Break | StmtKind::Continue | StmtKind::EngineImport(_) | StmtKind::Extern(_) => s.parts(&mut |p| match p {
                Part::Expr(e) => {
                    self.expr(e);
                }
                Part::Body(b) => self.body(&b.stmts),
            }),
        }
    }

    /// What a loop over `v` with two variables gives them: a place or a key, and what is there.
    fn each(&mut self, v: &Val) -> (Val, Val) {
        let first = if v.kinds & DICT != 0 { STR } else { 0 } | if v.kinds & (LIST | STR | BYTES) != 0 { INT } else { 0 };
        (if v.kinds & FOREIGN != 0 { Val::any() } else { Val::of(first) }, self.item(v, None))
    }

    fn assign(&mut self, target: &'a Target, op: Option<BinOp>, v: Val, value: &'a Expr) {
        match target {
            Target::Name(n, loc) => {
                let v = match op {
                    Some(op) => {
                        let old = self.read(addr(n), &n.text, *loc);
                        self.op(op, &old, &v, value, addr(value))
                    }
                    None => v,
                };
                for var in self.meant(addr(n)) {
                    let c = self.var(var);
                    self.g.flow(&v, c);
                }
            }
            Target::Member(o, name) => {
                self.assign_at(o, Some(&name.text), op, v, value);
            }
            Target::Index(o, i, _) => {
                let at = self.expr(i);
                self.assign_at(o, literal(i), op, v, value);
                self.ask(o, &at);
            }
        }
    }

    fn assign_at(&mut self, obj: &'a Expr, key: Option<&str>, op: Option<BinOp>, v: Val, value: &'a Expr) {
        let o = &self.expr(obj);
        let v = match op {
            Some(op) => {
                let old = self.item(o, key);
                self.op(op, &old, &v, value, addr(value))
            }
            None => v,
        };
        if o.kinds & FOREIGN != 0 || o.open {
            self.g.give(&v);
        }
        o.lists.iter().for_each(|&c| self.g.flow(&v, c));
        o.dicts.iter().for_each(|&s| self.g.put(s, key, &v));
        let there = self.item(o, key).kinds;
        self.places.insert(addr(obj), there);
    }

    /// An index of `obj`, worked out before: its language gets it when that is a handle.
    fn ask(&mut self, obj: &Expr, index: &Val) {
        let of = &self.vals[&addr(obj)];
        if of.kinds & !(LIST | NULL) != 0 || index.kinds & !INT != 0 {
            self.loose.extend(&of.lists);
        }
        if of.kinds & FOREIGN != 0 {
            self.g.give(index);
        }
    }

    /// A block: it gets its arguments and the names it takes from V2, and gives anything.
    fn block(&mut self, b: &'a EngineBlock) -> Val {
        for (_, x) in &b.args {
            let v = self.expr(x);
            self.g.give(&v);
        }
        for i in b.directives.imports.iter().filter(|i| matches!(i.selector, Selector::V2 { .. })) {
            let sc = Scope::Module(self.file);
            let names = self.ix.names.get(&sc).map_or(&[][..], |n| n);
            for (k, n) in names.iter().enumerate() {
                if matches!(&i.items, ImportItems::Names(of) if !of.iter().any(|x| x.name == *n)) {
                    continue;
                }
                let c = self.var((sc, k as u32));
                self.g.give_cell(c);
            }
        }
        Val::any()
    }

    /// The dict an import of `file` gives: its names.
    fn module(&mut self, file: u32) -> Val {
        let shape = match self.modules.get(&file) {
            Some(&s) => s,
            None => {
                let sc = Scope::Module(file);
                let names = self.ix.names.get(&sc).cloned().unwrap_or_default();
                let fields = names.into_iter().enumerate().map(|(i, n)| (n, self.var((sc, i as u32)))).collect();
                let s = self.g.shape(fields);
                self.modules.insert(file, s);
                s
            }
        };
        Val::dict(shape)
    }

    // -- functions and calls ---------------------------------------------------------------------

    /// A function made here: its body too.
    fn func(&mut self, d: &'a FuncDecl) -> Val {
        let f = self.function(d);
        let (result, rest) = (self.fns[f.funcs[0] as usize].result, self.fns[f.funcs[0] as usize].rest);
        for (p, default) in &d.params {
            let v = default.as_ref().map_or(Val::default(), |e| self.expr(e));
            self.declare(p, v);
        }
        if let Some(r) = &d.rest {
            self.declare(r, Val::list(rest));
        }
        let outer = self.result.replace(result);
        match &d.body {
            FuncBody::Expr(e) => {
                let v = self.expr(e);
                self.g.flow(&v, result);
            }
            FuncBody::Block(b) => {
                self.body(&b.stmts);
                if !ends(&b.stmts) {
                    self.g.flow(&Val::of(NULL), result);
                }
            }
        }
        self.result = outer;
        f
    }

    fn args(&mut self, args: &'a [Arg]) -> Given {
        let mut given = Given::default();
        for a in args {
            let (Arg::Pos(x) | Arg::Named(_, x) | Arg::Spread(x)) = a;
            let v = self.expr(x);
            let v = match (a, &mut given.more) {
                (Arg::Named(n, _), _) => {
                    given.named.push((n.text.clone(), v));
                    continue;
                }
                (Arg::Pos(_), None) => {
                    given.pos.push(v);
                    continue;
                }
                (Arg::Pos(_), _) => v,
                _ => self.g.items(&v.lists),
            };
            given.more.get_or_insert_default().add(&v);
        }
        given
    }

    /// What the parameter `i` called `name` of a library function or method gets.
    fn arg(&self, given: &Given, i: usize, name: &str) -> Option<Val> {
        let one = given.pos.get(i).or_else(|| given.named.iter().find(|(n, _)| &**n == name).map(|(_, v)| v)).cloned();
        match (one, &given.more) {
            (None, Some(more)) => Some(more.clone().or(&Val::of(NULL))),
            (one, _) => one,
        }
    }

    /// A call of `f`; a list or dict it makes is `at`'s.
    fn call(&mut self, f: &Val, given: &Given, at: usize) -> Val {
        let mut r = Val::default();
        for &id in &f.funcs {
            let Some(d) = self.fns[id as usize].decl else {
                let name = self.fns[id as usize].name.clone();
                r.add(&self.call_library(&name, given, at));
                continue;
            };
            let (result, rest) = (self.fns[id as usize].result, self.fns[id as usize].rest);
            let n = d.params.len();
            for (i, v) in given.pos.iter().enumerate() {
                let c = if i < n { self.param(id, i) } else { rest };
                self.g.flow(v, c);
            }
            for (name, v) in &given.named {
                if let Some(i) = d.params.iter().position(|(p, _)| p.text == *name) {
                    let c = self.param(id, i);
                    self.g.flow(v, c);
                }
            }
            if let Some(v) = &given.more {
                for i in given.pos.len()..n {
                    let c = self.param(id, i);
                    self.g.flow(v, c);
                }
                self.g.flow(v, rest);
            }
            r.add(&self.g.get(result));
        }
        if f.open || f.kinds & FOREIGN != 0 {
            self.give_all(given);
            r.add(&Val::any());
        }
        r
    }

    fn give_all(&mut self, given: &Given) {
        given.all().for_each(|v| self.g.give(v));
    }

    fn call_library(&mut self, name: &str, given: &Given, at: usize) -> Val {
        const NUMBER: u16 = INT | FLOAT;
        let first = self.arg(given, 0, "x").map_or(0, |v| v.kinds);
        Val::of(match name {
            "print" | "sleep" | "assert" | "write_file" | "make_dir" | "remove_file" => NULL,
            "input" => NULL | STR,
            "len" | "int" | "div" => INT,
            "float" | "time" => FLOAT,
            "str" | "type" | "to_json" | "script_dir" => STR,
            "bool" | "exists" | "has_lang" => BOOL,
            "read_file" => if given.pos.len() == 1 && given.named.is_empty() && given.more.is_none() { STR } else { STR | BYTES },
            "abs" => first & NUMBER,
            // (To no digits, a float gives an int.)
            "round" => if given.pos.len() + given.named.len() == 1 && given.more.is_none() { INT } else { INT | first & FLOAT },
            "exit" => 0,
            "range" => return self.new_list(at, &Val::of(INT), &[]),
            "list_dir" | "args" => return self.new_list(at, &Val::of(STR), &[]),
            "min" | "max" | "sum" => {
                let mut of = 0;
                for v in given.all() {
                    of |= v.kinds | self.g.items(&v.lists).kinds;
                }
                if name == "sum" { INT | of & FLOAT } else { of & (NUMBER | STR) }
            }
            "error" => {
                self.give_all(given);
                ERROR
            }
            "exec" => {
                self.give_all(given);
                let new = self.dict_at(at);
                for (key, kind) in [("code", INT), ("stdout", STR), ("stderr", STR)] {
                    self.g.put(new, Some(key), &Val::of(kind));
                }
                return Val::dict(new);
            }
            _ => {
                self.give_all(given);
                return Val::any();
            }
        })
    }

    /// `o.name(args)`: a function under that name in a dict, and the methods of what `o` may be.
    fn method(&mut self, o: &Val, name: &str, args: &'a [Arg], at: usize) -> Val {
        let given = self.args(args);
        let mut r = Val::default();
        if o.kinds & FOREIGN != 0 || o.open {
            self.give_all(&given);
            r = Val::any();
        }
        for &s in &o.dicts {
            r.add(&match name {
                "keys" => self.new_list(at, &Val::of(STR), &[]),
                "values" => {
                    let v = self.g.read(s, None);
                    self.new_list(at, &v, &[])
                }
                "get" | "remove" => {
                    if let ("remove", Some(s)) = (name, &mut self.g.shapes[s as usize]) {
                        s.loose = true;
                    }
                    let key = args.first().and_then(|a| if let Arg::Pos(e) = a { literal(e) } else { None });
                    let default = if name == "get" { self.arg(&given, 1, "default").unwrap_or(Val::of(NULL)) } else { Val::default() };
                    self.g.read(s, key).or(&default)
                }
                "copy" => {
                    let new = self.dict_at(at);
                    let keys: Vec<Rc<str>> = self.g.shapes[s as usize].iter().flat_map(|s| s.fields.keys().cloned()).collect();
                    for key in keys {
                        let v = self.g.read(s, Some(&key));
                        self.g.put(new, Some(&key), &v);
                    }
                    let (v, all) = (self.g.shapes[s as usize].as_ref().map_or_else(Val::any, |s| self.g.get(s.all)), self.g.field(new, None));
                    self.g.flow(&v, all);
                    Val::dict(new)
                }
                _ => Val::default(),
            });
            let f = self.g.read(s, Some(name));
            if f.kinds & (FUNC | FOREIGN) != 0 {
                self.owned.insert(at);
                r.add(&self.call(&f, &given, at));
            }
        }
        if o.kinds & STR != 0 {
            r.add(&match name {
                "upper" | "lower" | "trim" | "replace" => Val::of(STR),
                "split" | "lines" => self.new_list(at, &Val::of(STR), &[]),
                "starts_with" | "ends_with" => Val::of(BOOL),
                "index_of" => Val::of(INT),
                "encode" => Val::of(BYTES),
                _ => Val::default(),
            });
        }
        if o.kinds & BYTES != 0 && matches!(name, "decode" | "hex") {
            r.add(&Val::of(STR));
        }
        if o.kinds & LIST != 0 {
            r.add(&self.list_method(&o.lists, name, &given, at));
        }
        r
    }

    fn list_method(&mut self, lists: &[u32], name: &str, given: &Given, at: usize) -> Val {
        let items = self.g.items(lists);
        if matches!(name, "push" | "insert" | "pop") {
            lists.iter().for_each(|&c| self.g.long(c, None));
        }
        match name {
            "push" | "insert" => {
                let new = if name == "push" { given.pos.iter().chain(&given.more).fold(Val::default(), |v, x| v.or(x)) } else { self.arg(given, 1, "x").unwrap_or_default() };
                lists.iter().for_each(|&c| self.g.flow(&new, c));
                Val::of(NULL)
            }
            "pop" => items,
            "get" => items.or(&self.arg(given, 1, "default").unwrap_or(Val::of(NULL))),
            "reverse" => Val::of(NULL),
            "sort" | "map" | "filter" => {
                let mut x = Val::default();
                if let Some(f) = self.arg(given, 0, if name == "sort" { "key" } else { "f" }) {
                    // (What the library's function makes for `map` is its own.)
                    let own = f.funcs.first().map_or(0, |&f| self.fns[f as usize].result) as usize;
                    x = self.call(&f, &Given { pos: vec![items.clone()], ..Given::default() }, own);
                }
                match name {
                    "sort" => Val::of(NULL),
                    "map" => self.new_list(at, &x, &[]),
                    _ => self.new_list(at, &items, lists),
                }
            }
            "join" => Val::of(STR),
            "index_of" => Val::of(INT),
            "copy" => self.new_list(at, &items, lists),
            _ => Val::default(),
        }
    }

    // -- expressions -----------------------------------------------------------------------------

    fn expr(&mut self, e: &'a Expr) -> Val {
        let v = self.value(e);
        self.vals.insert(addr(e), v.clone());
        v
    }

    fn value(&mut self, e: &'a Expr) -> Val {
        match &e.kind {
            ExprKind::Null => Val::of(NULL),
            ExprKind::Bool(_) => Val::of(BOOL),
            ExprKind::Int(_) => Val::of(INT),
            ExprKind::Float(_) => Val::of(FLOAT),
            ExprKind::Str(_) => Val::of(STR),
            ExprKind::Bytes(_) => Val::of(BYTES),
            ExprKind::Name(n, Loc::Builtin(_)) => self.library(n).unwrap_or_else(Val::any),
            ExprKind::Name(n, loc) => self.read(addr(e), n, *loc),
            ExprKind::FStr(parts) => {
                for p in parts {
                    if let FPart::Expr { expr, .. } = p {
                        self.expr(expr);
                    }
                }
                Val::of(STR)
            }
            ExprKind::List(items) => {
                let c = self.list_at(addr(e));
                self.g.long(c, Some(items.len()));
                items.iter().for_each(|x| self.part(x, c));
                Val::list(c)
            }
            ExprKind::Dict(entries) => {
                let shape = self.dict_at(addr(e));
                self.g.keyed(shape, entries);
                for (k, x) in entries {
                    let key = match k {
                        DictKey::Str(text, _) => Some(&**text),
                        DictKey::Computed(k) => {
                            self.expr(k);
                            literal(k)
                        }
                    };
                    let c = self.g.field(shape, key);
                    self.part(x, c);
                }
                Val::dict(shape)
            }
            ExprKind::Unary(UnOp::Not, _, x) => {
                self.expr(x);
                Val::of(BOOL)
            }
            ExprKind::Unary(UnOp::Neg, _, x) => {
                let kinds = self.expr(x).kinds;
                if self.asks && kinds & FOREIGN != 0 { Val::any() } else { Val::of(kinds & (INT | FLOAT)) }
            }
            ExprKind::Binary(op, _, a, b) => {
                let (x, y) = (self.expr(a), self.expr(b));
                self.op(*op, &x, &y, b, addr(e))
            }
            ExprKind::And(a, b) | ExprKind::Or(a, b) => {
                let x = self.expr(a);
                x.or(&self.expr(b))
            }
            ExprKind::Coalesce(a, b) => {
                let (mut x, y) = (self.expr(a), self.expr(b));
                if x.kinds != 0 && x.kinds & NULL == 0 {
                    return x;
                }
                x.kinds &= !NULL;
                x.or(&y)
            }
            ExprKind::Ternary(c, a, b) => {
                self.expr(c);
                let x = self.expr(a);
                x.or(&self.expr(b))
            }
            ExprKind::Index { obj, index, .. } => {
                let o = self.expr(obj);
                let at = self.expr(index);
                self.ask(obj, &at);
                self.item(&o, literal(index))
            }
            ExprKind::Slice { obj, lo, hi, .. } => {
                let o = self.expr(obj);
                for x in [lo, hi].into_iter().flatten() {
                    self.expr(x);
                }
                let v = Val::of(o.kinds & (STR | BYTES));
                if o.kinds & LIST == 0 {
                    return v;
                }
                let items = self.g.items(&o.lists);
                v.or(&self.new_list(addr(e), &items, &o.lists))
            }
            ExprKind::Member { obj, name, .. } => {
                let o = self.expr(obj);
                self.member(&o, &name.text)
            }
            // (A `?.` that meets a null makes the whole chain null.)
            ExprKind::OptChain(x) => {
                self.expr(x).or(&Val::of(NULL))
            }
            ExprKind::Call { callee, args, .. } => match &callee.kind {
                ExprKind::Member { obj, name, .. } => {
                    let o = self.expr(obj);
                    self.method(&o, &name.text, args, addr(e))
                }
                _ => {
                    let f = self.expr(callee);
                    let given = self.args(args);
                    self.call(&f, &given, addr(e))
                }
            },
            ExprKind::Func(d) => self.func(d),
            ExprKind::Block(b) => self.block(b),
        }
    }

    /// What is at a place of `o`: under `key`, or at one worked out as the program runs. (One that may be anything
    /// may also be what the program itself has there, in a list or a dict that no other code has.)
    fn item(&self, o: &Val, key: Option<&str>) -> Val {
        let v = if o.kinds & FOREIGN != 0 { Val::any() } else { Val::of(o.kinds & STR | if o.kinds & BYTES != 0 { INT } else { 0 }) };
        o.dicts.iter().fold(v.or(&self.g.items(&o.lists)), |v, &s| v.or(&self.g.read(s, key)))
    }

    fn member(&self, o: &Val, name: &str) -> Val {
        let v = if o.kinds & (FOREIGN | ERROR) != 0 || o.open { Val::any() } else { Val::default() };
        o.dicts.iter().fold(v, |v, &s| v.or(&self.g.read(s, Some(name))))
    }

    /// `a op b`; a list it makes is `at`'s.
    fn op(&mut self, op: BinOp, a: &Val, b: &Val, right: &Expr, at: usize) -> Val {
        const NUMBER: u16 = INT | FLOAT;
        // (Another language's object: its code gets both, and gives anything but for a comparison.)
        let asked = self.asks && if matches!(op, BinOp::In | BinOp::NotIn) { b.kinds } else { a.kinds | b.kinds } & FOREIGN != 0;
        if asked {
            self.g.give(a);
            self.g.give(b);
        }
        let both = |x: u16, y: u16| a.kinds & x != 0 && b.kinds & y != 0;
        let either = |x: u16, y: u16| both(x, y) || both(y, x);
        let ints = if both(INT, INT) { INT } else { 0 };
        let floats = if either(FLOAT, NUMBER) { FLOAT } else { 0 };
        let mut v = Val::of(match op {
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge | BinOp::In | BinOp::NotIn => BOOL,
            _ if asked => return Val::any(),
            BinOp::Div => if both(NUMBER, NUMBER) { FLOAT } else { 0 },
            // (An int to a negative power is a float.)
            BinOp::Pow => ints | floats | if ints != 0 && !matches!(right.kind, ExprKind::Int(n) if n >= 0) { FLOAT } else { 0 },
            BinOp::Sub | BinOp::Rem => ints | floats,
            BinOp::Add => ints | floats | if both(STR, STR) { STR } else { 0 } | if both(BYTES, BYTES) { BYTES } else { 0 },
            BinOp::Mul => ints | floats | if either(STR, INT) { STR } else { 0 },
        });
        if op == BinOp::Add && both(LIST, LIST) || op == BinOp::Mul && either(LIST, INT) {
            let items = self.g.items(&a.lists).or(&self.g.items(&b.lists));
            v.add(&self.new_list(at, &items, &[&a.lists[..], &b.lists].concat()));
        }
        v
    }
}

/// What is called and the arguments of a loop's `range(…)` with only positional ones: a counter, when it is the builtin (5.8).
pub(in crate::build) fn range_args(e: &Expr) -> Option<(&Expr, &[Arg])> {
    match &e.kind {
        ExprKind::Call { callee, args, .. } if matches!(&callee.kind, ExprKind::Name(n, _) if &**n == "range") && args.iter().all(|a| matches!(a, Arg::Pos(_))) => Some((callee, args)),
        _ => None,
    }
}

/// The text of a key written out.
fn literal(e: &Expr) -> Option<&str> {
    match &e.kind {
        ExprKind::Str(text) => Some(text),
        _ => None,
    }
}
