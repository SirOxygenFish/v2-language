//! How long what holds a value keeps it (INTERNALS 23.2). A value read from a name, an item or a member needs no count of
//! its own while nothing can take it out of there. This finds, once for the whole program, where each place (a cell)
//! may lose what it holds and which calls get to such code; then whether a value stays where it is during a part of the
//! text: the rest of the block a `let` is in, a loop's body, a call.

use std::cell::{Cell, RefCell};

use super::*;

/// Steps of looking after which nothing more is said to stay: a program may be big.
const MAX_WORK: usize = 50_000_000;

/// Functions, by their numbers.
type Fns = Rc<HashSet<u32>>;

/// A part of the text, by the numbers of the events in it, and the function whose code it is.
#[derive(Clone, Copy)]
struct Span {
    from: u32,
    to: u32,
    of: u32,
}

/// Where a cell may lose something (`gone`: assigned over, popped, removed), or where the lists or dicts it is of may get
/// longer or have what they hold moved.
struct Event {
    at: u32,
    of: u32,
    gone: bool,
}

#[derive(Default)]
pub(super) struct Holds {
    /// By cell, in the order of the text.
    events: HashMap<u32, Vec<Event>>,
    /// The calls of the program's own functions: where, in which function, and which. (A file's top level counts as
    /// one, called where it is imported.)
    calls: Vec<(u32, u32, u32)>,
    callers: HashMap<u32, Vec<u32>>,
    /// By the address of a declared name, of a loop, or of a call's argument: how long that is in use.
    spans: HashMap<usize, Span>,
    /// The functions that get to an event of a cell, by it and whether only `gone` counts.
    risky: RefCell<HashMap<(u32, bool), Fns>>,
    work: Cell<usize>,
}

impl Holds {
    /// Whether an event of `cell` may come during `span`; `own`: only from the function's own statements.
    fn lost(&self, cell: u32, gone: bool, own: bool, span: Span, escaped: &HashSet<u32>) -> bool {
        let Some(events) = self.events.get(&cell) else { return false };
        if self.work.get() > MAX_WORK {
            return true;
        }
        let first = events.partition_point(|e| e.at < span.from);
        if events[first..].iter().take_while(|e| e.at < span.to).any(|e| e.of == span.of && (e.gone || !gone)) {
            return true;
        }
        if own {
            return false;
        }
        let risky = self.risky(cell, gone);
        let first = self.calls.partition_point(|c| c.0 < span.from);
        let calls = self.calls[first..].partition_point(|c| c.0 < span.to);
        self.work.set(self.work.get() + calls + events.len());
        let called = || self.calls[first..first + calls].iter().any(|c| c.1 == span.of && risky.contains(&c.2));
        !risky.is_empty() && (escaped.iter().any(|f| risky.contains(f)) || called())
    }

    fn risky(&self, cell: u32, gone: bool) -> Fns {
        if let Some(known) = self.risky.borrow().get(&(cell, gone)) {
            return known.clone();
        }
        let mut found = HashSet::new();
        let mut todo: Vec<u32> = self.events[&cell].iter().filter(|e| e.gone || !gone).map(|e| e.of).collect();
        while let Some(f) = todo.pop() {
            if found.insert(f) {
                todo.extend(self.callers.get(&f).into_iter().flatten());
            }
        }
        self.work.set(self.work.get() + found.len());
        let found = Rc::new(found);
        self.risky.borrow_mut().insert((cell, gone), found.clone());
        found
    }
}

impl Types {
    /// Whether what `e` gives, a name or an item or member of one, is held there as long as `at` is in use: the name
    /// declared there from its `let` to the end of its block, the argument from when it is worked out to the call's end,
    /// or the loop's body. `moves`: it may be moved to another place in its list or dict.
    pub(in crate::build::typed) fn stays<T>(&self, ix: &Index, e: &Expr, at: &T, moves: bool) -> bool {
        let Some(&span) = self.holds.spans.get(&addr(at)) else { return false };
        let mut cells = Vec::new();
        self.held_in(ix, e, &mut cells) && cells.iter().all(|&(c, own)| !self.holds.lost(c, moves, own, span, &self.escaped))
    }

    /// Whether the lists or dicts that the loop `at` goes over, which `e` gives, are the same all through its body.
    pub(in crate::build::typed) fn same<T>(&self, e: &Expr, at: &T) -> bool {
        let (Some(&span), Some(v)) = (self.holds.spans.get(&addr(at)), self.vals.get(&addr(e))) else { return false };
        let mut cells = Vec::new();
        self.held_at(v, None, &mut cells) && cells.iter().all(|&(c, own)| !self.holds.lost(c, false, own, span, &self.escaped))
    }

    /// The cells that hold what `e` gives and what that is in, each with whether only the function's own statements can
    /// assign to it; false when some of it may be anywhere.
    fn held_in(&self, ix: &Index, e: &Expr, cells: &mut Vec<(u32, bool)>) -> bool {
        let (obj, key) = match &e.kind {
            ExprKind::Name(..) => {
                let Some(v) = ix.uses.get(&addr(e)) else { return false };
                let Some(&c) = self.vars.get(v) else { return false };
                cells.push((c, !ix.reached.contains(v)));
                return true;
            }
            ExprKind::Index { obj, index, .. } => (obj, literal(index)),
            ExprKind::Member { obj, name, .. } => (obj, Some(&*name.text)),
            _ => return false,
        };
        self.held_in(ix, obj, cells) && self.vals.get(&addr(&**obj)).is_some_and(|v| self.held_at(v, key, cells))
    }

    /// The cells of what is at `key`, or anywhere (`None`), in the lists and dicts that `v` can be.
    fn held_at(&self, v: &Val, key: Option<&str>, cells: &mut Vec<(u32, bool)>) -> bool {
        if v.kinds & !(NULL | LIST | DICT) != 0 || v.lists.iter().any(|&c| self.g.cells[c as usize].is_none()) {
            return false;
        }
        cells.extend(v.lists.iter().map(|&c| (c, false)));
        v.dicts.iter().all(|&s| {
            let Some(s) = &self.g.shapes[s as usize] else { return false };
            match key {
                Some(key) => cells.extend(s.fields.get(key).map(|&c| (c, false))),
                None => cells.extend(s.fields.values().map(|&c| (c, false))),
            }
            cells.push((s.all, false));
            true
        })
    }

    /// Finds `holds`, once the kinds are known.
    pub(super) fn look<'a>(&mut self, ix: &Index<'a>, files: &[(FileId, &'a [Stmt])], imports: &HashMap<(u32, u32), u32>) {
        let mut w = Look { t: self, ix, imports, h: Holds::default(), at: 0, of: 0 };
        for &(file, program) in files {
            w.of = w.top(file.0);
            w.body(program);
        }
        self.holds = w.h;
    }
}

/// The walk that finds `Holds`.
struct Look<'t, 'i, 'a> {
    t: &'t Types,
    ix: &'i Index<'a>,
    imports: &'i HashMap<(u32, u32), u32>,
    h: Holds,
    /// The next event's number, and the function whose code this is.
    at: u32,
    of: u32,
}

impl<'a> Look<'_, '_, 'a> {
    /// A file's top level, as a function.
    fn top(&self, file: u32) -> u32 {
        u32::MAX - file
    }

    fn event(&mut self, cell: u32, gone: bool) {
        self.h.events.entry(cell).or_default().push(Event { at: self.at, of: self.of, gone });
        self.at += 1;
    }

    fn call(&mut self, f: u32) {
        self.h.calls.push((self.at, self.of, f));
        self.h.callers.entry(f).or_default().push(self.of);
        self.at += 1;
    }

    /// What is known by `at` is in use from `from` to here.
    fn span<T>(&mut self, at: &T, from: u32) {
        self.h.spans.insert(addr(at), Span { from, to: self.at, of: self.of });
    }

    fn body(&mut self, stmts: &'a [Stmt]) {
        let mut names = Vec::new();
        for s in stmts {
            self.stmt(s);
            if let StmtKind::Let(n, Some(e)) | StmtKind::Const(n, e) = &s.kind {
                if matches!(e.kind, ExprKind::Name(..) | ExprKind::Index { .. } | ExprKind::Member { .. }) {
                    names.push((n, self.at));
                }
            }
        }
        names.into_iter().for_each(|(n, from)| self.span(n, from));
    }

    fn stmt(&mut self, s: &'a Stmt) {
        match &s.kind {
            StmtKind::Func(d) => self.func(d),
            StmtKind::Import { .. } => {
                if let Some(&file) = self.imports.get(&(s.span.file.0, s.span.lo)) {
                    self.call(self.top(file));
                }
            }
            StmtKind::For { iter, body, .. } => {
                match iter {
                    ForIter::Value(e) => self.expr(e),
                    ForIter::Range(a, b) => {
                        self.expr(a);
                        self.expr(b);
                    }
                }
                let from = self.at;
                self.body(&body.stmts);
                self.span(s, from);
            }
            _ => s.parts(&mut |p| match p {
                Part::Expr(e) => self.expr(e),
                Part::Body(b) => self.body(&b.stmts),
            }),
        }
        match &s.kind {
            StmtKind::Assign { target: Target::Name(n, _), .. } => {
                let more = self.ix.further.get(&addr(n)).into_iter().flatten();
                let cells: Vec<u32> = self.ix.uses.get(&addr(n)).into_iter().chain(more).filter_map(|v| self.t.vars.get(v).copied()).collect();
                cells.into_iter().for_each(|c| self.event(c, true));
            }
            StmtKind::Assign { target: Target::Member(o, name), .. } => self.store(o, Some(&name.text)),
            StmtKind::Assign { target: Target::Index(o, i, _), .. } => self.store(o, literal(i)),
            _ => {}
        }
    }

    /// An assignment to `key`, or to one worked out as the program runs, of what `obj` gives.
    fn store(&mut self, obj: &Expr, key: Option<&str>) {
        let Some(v) = self.t.vals.get(&addr(obj)) else { return };
        for &c in &v.lists {
            self.event(c, true);
        }
        // (A key it may not have yet makes the dict longer, which moves the others.)
        let longer = key.is_some_and(|k| self.t.entry(obj, k).is_none());
        for &s in &v.dicts {
            if let Some(s) = &self.t.g.shapes[s as usize] {
                self.event(key.and_then(|k| s.fields.get(k)).copied().unwrap_or(s.all), true);
                if longer {
                    self.event(s.all, false);
                }
            }
        }
    }

    fn func(&mut self, d: &'a FuncDecl) {
        let Some(&id) = self.t.fn_ids.get(&addr(d)) else { return };
        let outer = std::mem::replace(&mut self.of, id);
        d.params.iter().filter_map(|(_, e)| e.as_ref()).for_each(|e| self.expr(e));
        match &d.body {
            FuncBody::Expr(e) => self.expr(e),
            FuncBody::Block(b) => self.body(&b.stmts),
        }
        self.of = outer;
    }

    fn expr(&mut self, e: &'a Expr) {
        match &e.kind {
            ExprKind::Func(d) => self.func(d),
            ExprKind::Call { callee, args, .. } => {
                match &callee.kind {
                    ExprKind::Member { obj, .. } => self.expr(obj),
                    _ => self.expr(callee),
                }
                let mut lent = Vec::new();
                for a in args {
                    let (Arg::Pos(x) | Arg::Named(_, x) | Arg::Spread(x)) = a;
                    self.expr(x);
                    if matches!(x.kind, ExprKind::Index { .. } | ExprKind::Member { .. }) {
                        lent.push((x, self.at));
                    }
                }
                self.called(callee, args);
                lent.into_iter().for_each(|(x, from)| self.span(x, from));
            }
            _ => e.children(|x| self.expr(x)),
        }
    }

    /// What a call changes itself, and the functions of the program it may run.
    fn called(&mut self, callee: &Expr, args: &[Arg]) {
        let t = self.t;
        let mut runs = Vec::new();
        if let ExprKind::Member { obj, name, .. } = &callee.kind {
            let Some(o) = t.vals.get(&addr(&**obj)) else { return };
            if matches!(&*name.text, "push" | "insert" | "pop" | "sort" | "reverse") {
                o.lists.iter().for_each(|&c| self.event(c, &*name.text == "pop"));
            }
            for &s in &o.dicts {
                if let ("remove", Some(s)) = (&*name.text, &t.g.shapes[s as usize]) {
                    s.fields.values().chain([&s.all]).for_each(|&c| self.event(c, true));
                }
                runs.extend(t.g.read(s, Some(&name.text)).funcs);
            }
            // (A list's methods run what they are given.)
            for a in args {
                let (Arg::Pos(x) | Arg::Named(_, x) | Arg::Spread(x)) = a;
                let Some(v) = t.vals.get(&addr(x)) else { continue };
                match a {
                    Arg::Spread(_) => runs.extend(t.g.items(&v.lists).funcs),
                    _ => runs.extend(&v.funcs),
                }
            }
        } else {
            runs.extend(t.vals.get(&addr(callee)).into_iter().flat_map(|v| &v.funcs));
        }
        runs.into_iter().for_each(|f| self.call(f));
    }
}
