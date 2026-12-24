//! A function body to register code (INTERNALS 5.12): every node compiled to ops that do what the
//! walker's node does, in its order. A body this doesn't take runs on the walker.

use std::collections::HashMap;
use std::rc::Rc;

use super::vm::{Code, Node, Op, ScopeInfo, Site, Undo, NONE};
use crate::runtime::value::{Keys, Value};
use crate::syntax::ast::{Arg, BinOp, Body, DictKey, Expr, ExprKind, FPart, ForIter, FuncBody, FuncDecl, Layout, Loc, Name, Stmt, StmtKind, Target, UnOp};
use crate::syntax::span::Span;

/// Why a body isn't compiled: it needs heap frames (a closure could capture one of its nested
/// scopes, or it declares names by name), or it holds something not compiled yet. `Frame`: it
/// makes a closure over its own scope, so it compiles again as framed code.
#[derive(Debug, PartialEq)]
pub(super) enum Why {
    Ineligible,
    Unsupported(&'static str),
    Frame,
}

/// A function's code: in a window of its own when it can be, else framed (5.12): run in the call
/// frame the walker makes, binds and leaves, because the function makes closures over it, or its
/// parameters bind as only the binder does (`...rest`, a default making a function).
pub(super) fn compile(decl: &FuncDecl) -> Result<Code, Why> {
    let framed = decl.rest.is_some() || decl.params.iter().any(|(_, d)| d.as_ref().is_some_and(holds_expr));
    match compile_as(decl, framed) {
        Err(Why::Frame) => compile_as(decl, true),
        r => r,
    }
}

fn compile_as(decl: &FuncDecl, framed: bool) -> Result<Code, Why> {
    let mut c = Compiler::new(decl, framed)?;
    match &decl.body {
        FuncBody::Expr(e) => {
            let t = c.value(e)?;
            c.pop_live();
            c.emit(Op::Ret { src: t });
        }
        FuncBody::Block(b) => {
            c.stmts(&b.stmts)?;
            c.emit(Op::RetNull);
        }
    }
    let mut code = c.finish()?;
    if framed {
        // Its calls end by leaving its frame too.
        for op in &mut code.ops {
            match *op {
                Op::Ret { src } => *op = Op::RetFramed { src },
                Op::RetNull => *op = Op::RetFramed { src: NONE },
                _ => {}
            }
        }
    }
    // A function with more parameters than a u16 counts never compiles (too many locals); the
    // cap only keeps the count in range.
    code.nparams = u16::try_from(decl.params.len()).unwrap_or(u16::MAX);
    code.defaults = decl.params.iter().map(|(_, d)| d.as_ref().and_then(super::vm::literal)).collect();
    Ok(code)
}

/// A loop in walked code (a `while` or `for`, the top level's or a walked function's), compiled
/// as a region (5.12): its scopes in registers, the frame it is in its outer frames, a `return`
/// in it leaving as the walker's `Flow::Return`.
pub(super) fn compile_region(s: &Stmt) -> Result<Code, Why> {
    let mut c = Compiler::with(need_stmt(s), 0)?;
    c.region = true;
    c.stmt(s)?;
    c.emit(Op::RetNull);
    c.finish()
}

/// Whether an expression makes a function or holds a block: something a heap frame must serve.
fn holds_expr(e: &Expr) -> bool {
    holds(e, &|k| matches!(k, ExprKind::Func(_) | ExprKind::Block(_)))
}

/// Whether `e` has a node `what` takes, outside the bodies of the functions it makes.
fn holds(e: &Expr, what: &dyn Fn(&ExprKind) -> bool) -> bool {
    // Too deep to look at here: treated as holding one (the walker runs the function).
    if super::vm::stack_too_deep() {
        return true;
    }
    if what(&e.kind) {
        return true;
    }
    let h = |x: &Expr| holds(x, what);
    match &e.kind {
        ExprKind::FStr(parts) => parts.iter().any(|p| matches!(p, crate::syntax::ast::FPart::Expr { expr, .. } if h(expr))),
        ExprKind::List(xs) => xs.iter().any(h),
        ExprKind::Dict(entries) => entries.iter().any(|(k, v)| matches!(k, crate::syntax::ast::DictKey::Computed(k) if h(k)) || h(v)),
        ExprKind::Unary(_, _, x) | ExprKind::OptChain(x) => h(x),
        ExprKind::Binary(_, _, a, b) | ExprKind::And(a, b) | ExprKind::Or(a, b) | ExprKind::Coalesce(a, b) => h(a) || h(b),
        ExprKind::Ternary(c, a, b) => h(c) || h(a) || h(b),
        ExprKind::Call { callee, args, .. } => h(callee) || args.iter().any(|a| match a {
            Arg::Pos(x) | Arg::Named(_, x) | Arg::Spread(x) => h(x),
        }),
        ExprKind::Index { obj, index, .. } => h(obj) || h(index),
        ExprKind::Slice { obj, lo, hi, .. } => h(obj) || lo.as_deref().is_some_and(h) || hi.as_deref().is_some_and(h),
        ExprKind::Member { obj, .. } => h(obj),
        _ => false,
    }
}

/// The locals a body's nested framed scopes need at most, below its own.
fn need_stmts(stmts: &[Stmt]) -> usize {
    stmts.iter().map(need_stmt).max().unwrap_or(0)
}

fn need_body(b: &Body) -> usize {
    b.layout.as_ref().map_or(0, |l| l.len()) + need_stmts(&b.stmts)
}

fn need_stmt(s: &Stmt) -> usize {
    match &s.kind {
        StmtKind::If { arms, else_ } => arms.iter().map(|(_, b)| need_body(b)).chain(else_.iter().map(need_body)).max().unwrap_or(0),
        StmtKind::While { body, .. } | StmtKind::For { body, .. } => need_body(body),
        StmtKind::Try { body, catch, finally } => need_body(body).max(catch.as_ref().map_or(0, |(_, b)| need_body(b))).max(finally.as_ref().map_or(0, need_body)),
        _ => 0,
    }
}

/// Where a name is, here.
enum Place {
    Reg(u16),
    Env { hops: u16, index: u16 },
    Builtin(u16),
    ByName,
}

/// A framed scope open while compiling: its registers and which of its names are declared by
/// now (a scope is entered fresh each time, and nothing jumps back within one).
struct Scope {
    id: u16,
    first: u16,
    declared: Vec<bool>,
}

/// What a failing op unwinds through: the walker's Rust locals at that point.
#[derive(Clone, Copy)]
enum Live {
    Temp(u16),
    /// A call of `argc` arguments with `n` evaluated so far, its callee in `f`.
    Call { f: u16, n: u16, argc: u16 },
    Scope(u16),
    /// A list literal's items so far, from `first` on.
    Items { first: u16, n: u16 },
    /// A method call: its object in `o`, its target found, `n` of its arguments evaluated
    /// (`npos` positional ones first); `plain`: `methods::no_target`'s.
    Method { o: u16, n: u16, npos: u16, plain: bool },
    /// A call of a dict's function (`Op::CallField`): the dict in `o`, the function in the next
    /// register, or else a target found, `n` arguments evaluated.
    Field { o: u16, n: u16 },
    /// A call with named arguments: its callee in `f`, prepared, `n` arguments evaluated.
    CallNamed { f: u16, n: u16, npos: u16, site: u32 },
    /// A dict literal's map, an f-string's text.
    Dict,
    FStr,
    /// A call's gathered arguments, its callee in `f`; a method call's, its object in `o`.
    Args { f: u16 },
    MethodArgs { o: u16 },
    /// A `for` loop's iteration, and the loop's own copies of its variables (`n` registers from
    /// `first`) while an iteration's scope is open.
    Iter,
    Kept { first: u16, n: u16 },
    /// A `try`'s body or catch body: errors go to `handler`; an early exit runs `finally`
    /// first, compiled where the `try` is (`open` scopes, `loops` and `next_local` then).
    Try { handler: u16, finally: Option<*const Body>, open: u16, loops: u16, next_local: u16 },
}

struct Loop {
    /// `live`'s length outside the loop's body scope, and inside it.
    outer: usize,
    body: usize,
    breaks: Vec<usize>,
    continues: Vec<usize>,
}

struct Compiler {
    /// The function scope's registers (none for a loop region).
    fn_len: u16,
    /// A loop region (`compile_region`): `return` leaves it as a flow for the walker.
    region: bool,
    /// Framed code (`compile`): the function scope's names that functions made in it use, and those
    /// functions' own, live in the call frame, the code's `captured`, where the walker has them
    /// (`in_frame`, by slot); its other names, its nested scopes and temporaries in registers.
    framed: bool,
    in_frame: Vec<bool>,
    ops: Vec<Op>,
    sites: Vec<Site>,
    plans: Vec<Box<[Undo]>>,
    plan_ids: HashMap<Vec<Undo>, u32>,
    consts: Vec<Value>,
    keys: Vec<Rc<str>>,
    shapes: Vec<Keys>,
    handlers: Vec<(u32, u16)>,
    scopes: Vec<(u16, Layout, Vec<bool>)>,
    open: Vec<Scope>,
    live: Vec<Live>,
    loops: Vec<Loop>,
    next_local: u16,
    nlocals: u16,
    next_temp: u16,
    max_temp: u16,
    /// The furthest forward jump target patched so far: code past it may be jumped into.
    label: u32,
    /// A `while` or `for` was compiled.
    loops_seen: bool,
}

const UNSUPPORTED_EXPR: Why = Why::Unsupported("an expression not compiled yet");
/// Compiling recurses over the AST: a body nested past the stack guard's line where it is first
/// called stays on the walker (5.12).
const TOO_DEEP: Why = Why::Unsupported("nested too deeply to compile here");
/// A body whose code would pass `MAX_OPS` (a finally is compiled again on each way out of its
/// try, so trys nested in finallys multiply it) stays on the walker.
const TOO_BIG: Why = Why::Unsupported("too big to compile");
const MAX_OPS: usize = 1 << 16;

impl Compiler {
    fn new(decl: &FuncDecl, framed: bool) -> Result<Compiler, Why> {
        let below = match &decl.body {
            FuncBody::Block(b) => need_stmts(&b.stmts),
            FuncBody::Expr(_) => 0,
        };
        let fn_len = u16::try_from(decl.layout.len()).map_err(|_| Why::Unsupported("too many locals"))?;
        let mut c = Compiler::with(decl.layout.len() + below, fn_len)?;
        if framed {
            c.framed = true;
            c.in_frame = (0..decl.layout.len()).map(|i| decl.layout.kept(i)).collect();
        }
        // The function scope: its parameters declared on entry, and the `func`s in it, which the
        // walker hoists before the code runs.
        c.add_scope(&decl.layout)?;
        let scope = c.open.last_mut().expect("just opened");
        for d in scope.declared.iter_mut().take(decl.params.len()) {
            *d = true;
        }
        if let Some(rest) = &decl.rest {
            scope.declared[rest.slot as usize] = true;
        }
        if let FuncBody::Block(b) = &decl.body {
            for &i in &b.funcs {
                if let StmtKind::Func(f) = &b.stmts[i].kind {
                    scope.declared[f.name.as_ref().expect("a `func` statement's name").slot as usize] = true;
                }
            }
        }
        Ok(c)
    }

    /// A compiler for `nlocals` registers of scopes, the first `fn_len` the function's own.
    fn with(nlocals: usize, fn_len: u16) -> Result<Compiler, Why> {
        if nlocals > 30_000 {
            return Err(Why::Unsupported("too many locals"));
        }
        Ok(Compiler {
            fn_len,
            region: false,
            framed: false,
            in_frame: Vec::new(),
            ops: Vec::new(),
            sites: Vec::new(),
            plans: Vec::new(),
            plan_ids: HashMap::new(),
            consts: Vec::new(),
            keys: Vec::new(),
            shapes: Vec::new(),
            handlers: Vec::new(),
            scopes: Vec::new(),
            open: Vec::new(),
            live: Vec::new(),
            loops: Vec::new(),
            next_local: 0,
            nlocals: nlocals as u16,
            next_temp: nlocals as u16,
            max_temp: nlocals as u16,
            label: 0,
            loops_seen: false,
        })
    }

    fn add_scope(&mut self, layout: &Layout) -> Result<u16, Why> {
        let id = u16::try_from(self.scopes.len()).map_err(|_| TOO_BIG)?;
        let first = self.next_local;
        self.next_local += layout.len() as u16;
        self.scopes.push((first, layout.clone(), vec![false; layout.len()]));
        self.open.push(Scope { id, first, declared: vec![false; layout.len()] });
        Ok(id)
    }

    fn emit(&mut self, op: Op) -> usize {
        self.ops.push(op);
        self.ops.len() - 1
    }

    fn here(&self) -> u32 {
        self.ops.len() as u32
    }

    fn alloc(&mut self) -> Result<u16, Why> {
        let t = self.next_temp;
        if t >= u16::MAX - 1 {
            return Err(Why::Unsupported("too many temporaries"));
        }
        self.next_temp += 1;
        self.max_temp = self.max_temp.max(self.next_temp);
        Ok(t)
    }

    fn pop_live(&mut self) {
        self.live.pop();
    }

    /// A site: its span and node, and what an op failing there unwinds through now.
    fn site(&mut self, span: Span, node: Node) -> u32 {
        let mut plan = Vec::new();
        for l in self.live.iter().rev() {
            match *l {
                Live::Temp(r) => plan.push(Undo::Clear(r)),
                Live::Call { f, n, argc } => {
                    if n > 0 {
                        plan.push(Undo::Args { first: f + 1, n });
                    }
                    plan.push(Undo::Prep { f, argc });
                    plan.push(Undo::Clear(f));
                }
                Live::Scope(s) => plan.push(Undo::Leave(s)),
                Live::Items { first, n } => {
                    if n > 0 {
                        plan.push(Undo::Args { first, n });
                    }
                }
                Live::Method { o, n, npos, plain } => {
                    if n > 0 {
                        plan.push(Undo::ArgsNamed { first: o + 1, npos, n });
                    }
                    plan.push(Undo::Method { o, plain });
                    plan.push(Undo::Clear(o));
                }
                Live::Field { o, n } => {
                    if n > 0 {
                        plan.push(Undo::Args { first: o + 2, n });
                    }
                    plan.push(Undo::Field { f: o + 1 });
                    plan.push(Undo::Clear(o));
                }
                Live::CallNamed { f, n, npos, site } => {
                    if n > 0 {
                        plan.push(Undo::ArgsNamed { first: f + 1, npos, n });
                    }
                    plan.push(Undo::PrepNamed { f, site });
                    plan.push(Undo::Clear(f));
                }
                Live::Dict => plan.push(Undo::Dict),
                Live::FStr => plan.push(Undo::FStr),
                Live::Args { f } => {
                    plan.push(Undo::Gathered);
                    plan.push(Undo::Clear(f));
                }
                Live::MethodArgs { o } => {
                    plan.push(Undo::Gathered);
                    plan.push(Undo::Method { o, plain: false });
                    plan.push(Undo::Clear(o));
                }
                Live::Iter => plan.push(Undo::Iter),
                Live::Kept { first, n } => plan.push(Undo::Args { first, n }),
                Live::Try { handler, .. } => plan.push(Undo::Catch(handler)),
            }
        }
        let next = self.plans.len() as u32;
        let id = *self.plan_ids.entry(plan.clone()).or_insert(next);
        if id == next {
            self.plans.push(plan.into_boxed_slice());
        }
        let open = self.open.iter().rev().map(|s| s.id).collect();
        self.sites.push(Site { span, node, plan: id, open });
        (self.sites.len() - 1) as u32
    }

    fn key(&mut self, s: Rc<str>) -> u32 {
        self.keys.push(s);
        (self.keys.len() - 1) as u32
    }

    fn konst(&mut self, v: Value) -> u32 {
        self.consts.push(v);
        (self.consts.len() - 1) as u32
    }

    fn place(&self, loc: Loc) -> Place {
        match loc {
            Loc::Slot { hops, index } => {
                let depth = self.open.len() as u32;
                if hops < depth {
                    let at = (depth - 1 - hops) as usize;
                    if at == 0 && self.framed && self.in_frame[index as usize] {
                        return Place::Env { hops: 0, index: index as u16 };
                    }
                    let sc = &self.open[at];
                    if sc.declared[index as usize] {
                        Place::Reg(sc.first + index as u16)
                    } else {
                        Place::ByName
                    }
                } else {
                    // Framed code's own frame is the first of its outer ones.
                    match (u16::try_from(hops - depth + u32::from(self.framed)), u16::try_from(index)) {
                        (Ok(hops), Ok(index)) => Place::Env { hops, index },
                        _ => Place::ByName,
                    }
                }
            }
            Loc::Builtin(i) => Place::Builtin(i as u16),
            Loc::Unresolved => Place::ByName,
        }
    }

    /// Whether compiled code can make a closure here: over its `captured` (framed code's function
    /// scope is that frame), with a stand-in for each scope open in it, whose frame the walker
    /// would make. So nothing made in those scopes may use their names (`Names::hollow`). How many.
    fn closure_here(&self) -> Result<u8, Why> {
        let own = usize::from(self.framed);
        let hollow = |s: &Scope| self.scopes[s.id as usize].1.hollow();
        if !self.open.iter().skip(own.max(usize::from(!self.region))).all(hollow) {
            return Err(Why::Ineligible);
        }
        if !self.region && !self.framed && !hollow(&self.open[0]) {
            return Err(Why::Frame);
        }
        u8::try_from(self.open.len() - own).ok().filter(|&n| n < 200).ok_or(Why::Ineligible)
    }

    /// A closure of the function at `site` made into `dst`, over `over` scopes' stand-ins.
    fn make_closure(&mut self, dst: u16, over: u8, site: u32) {
        self.emit(Op::Frame { what: 2 + over, a: dst, b: site });
    }

    /// A statement the walker runs (`WalkerStmt`) makes its closures over the scopes lent it, so
    /// it may hold one only where compiled code could make it; an engine block needs heap frames
    /// as everywhere else.
    fn walker_value(&self, value: &Expr) -> Result<(), Why> {
        if holds(value, &|k| matches!(k, ExprKind::Block(_))) {
            return Err(Why::Ineligible);
        }
        if holds_expr(value) {
            self.closure_here()?;
        }
        Ok(())
    }

    // -- expressions ------------------------------------------------------------------------------

    /// `e`'s value in a new temporary, live until the caller takes it.
    fn value(&mut self, e: &Expr) -> Result<u16, Why> {
        let dst = self.alloc()?;
        self.into(e, dst)?;
        self.next_temp = dst + 1;
        self.live.push(Live::Temp(dst));
        Ok(dst)
    }

    /// An operand: a declared local's register as it is (ops copy it as the walker reads it),
    /// else a temporary with the value, live.
    fn operand(&mut self, e: &Expr) -> Result<(u16, bool), Why> {
        if let ExprKind::Name(_, loc) = &e.kind {
            if let Place::Reg(r) = self.place(*loc) {
                return Ok((r, false));
            }
        }
        Ok((self.value(e)?, true))
    }

    /// `e` is a declared local of the function's own scope: its register.
    fn fn_local(&self, e: &Expr) -> Option<u16> {
        match &e.kind {
            ExprKind::Name(_, loc) => match self.place(*loc) {
                Place::Reg(r) if r < self.fn_len => Some(r),
                _ => None,
            },
            _ => None,
        }
    }

    /// The op just emitted wrote the temporary `t` and nothing else: make it write the local `r`
    /// instead, as `Set` or `Declare` would have moved it (the old value goes once the new one is
    /// in). Whether it was done.
    fn retarget(&mut self, t: u16, r: u16) -> bool {
        // A jump to here (the end of `?:`, `&&`, `||`, `??`) means another op wrote `t` too.
        if self.label as usize >= self.ops.len() {
            return false;
        }
        let Some(last) = self.ops.last_mut() else { return false };
        match last {
            Op::Int { dst, .. } | Op::Lit { dst, .. } | Op::EnvGet { dst, .. } | Op::BuiltinGet { dst, .. } | Op::Bin { dst, .. } | Op::BinI { dst, .. } if *dst == t => {
                *dst = r;
                true
            }
            Op::Get { dst, src } if *dst == t && *src != t => {
                *dst = r;
                true
            }
            _ => false,
        }
    }

    fn imm(e: &Expr) -> Option<i32> {
        match e.kind {
            ExprKind::Int(n) => i32::try_from(n).ok(),
            _ => None,
        }
    }

    /// A literal's items evaluated into the registers from `first` on. (An error drops those so far as the walker's
    /// vector or map drops them: in order.)
    fn items<'e>(&mut self, first: u16, items: impl Iterator<Item = &'e Expr>) -> Result<(), Why> {
        self.next_temp = first;
        self.live.push(Live::Items { first, n: 0 });
        for (i, x) in items.enumerate() {
            let t = self.value(x)?;
            debug_assert_eq!(t, first + i as u16);
            self.pop_live();
            if let Some(Live::Items { n, .. }) = self.live.last_mut() {
                *n += 1;
            }
        }
        self.pop_live();
        Ok(())
    }

    /// A dict literal whose keys aren't all constant, different and few, into `dst`: an entry at a time.
    fn dict_by_key(&mut self, entries: &[(DictKey, Expr)], dst: u16) -> Result<(), Why> {
        let cap = u16::try_from(entries.len()).map_err(|_| UNSUPPORTED_EXPR)?;
        self.next_temp = dst + 1;
        self.emit(Op::NewDict { cap });
        self.live.push(Live::Dict);
        for (k, x) in entries {
            match k {
                DictKey::Str(text, _) => {
                    let k = self.key(text.clone());
                    let t = self.value(x)?;
                    self.pop_live();
                    self.emit(Op::DictPutK { k, src: t });
                }
                DictKey::Computed(ke) => {
                    let r = self.value(ke)?;
                    let site = self.site(ke.span, Node::None);
                    self.emit(Op::DictKey { r, site });
                    let t = self.value(x)?;
                    self.pop_live();
                    self.pop_live();
                    self.emit(Op::DictPutR { r, src: t });
                }
            }
            self.next_temp = dst + 1;
        }
        self.pop_live();
        self.emit(Op::MakeDict { dst });
        Ok(())
    }

    /// `e` evaluated into `dst`, with temporaries above it.
    fn into(&mut self, e: &Expr, dst: u16) -> Result<(), Why> {
        if super::vm::stack_too_deep() {
            return Err(TOO_DEEP);
        }
        if self.ops.len() > MAX_OPS {
            return Err(TOO_BIG);
        }
        match &e.kind {
            ExprKind::Int(n) => {
                self.emit(Op::Int { dst, v: *n });
            }
            ExprKind::Null => {
                let k = self.konst(Value::Null);
                self.emit(Op::Lit { dst, k });
            }
            ExprKind::Bool(b) => {
                let k = self.konst(Value::Bool(*b));
                self.emit(Op::Lit { dst, k });
            }
            ExprKind::Float(x) => {
                let k = self.konst(Value::Float(*x));
                self.emit(Op::Lit { dst, k });
            }
            ExprKind::Str(s) => {
                let k = self.konst(Value::Str(s.clone().into()));
                self.emit(Op::Lit { dst, k });
            }
            ExprKind::Bytes(b) => {
                let k = self.konst(Value::Bytes(b.clone()));
                self.emit(Op::Lit { dst, k });
            }
            ExprKind::Name(_, loc) => match self.place(*loc) {
                Place::Reg(r) => {
                    self.emit(Op::Get { dst, src: r });
                }
                Place::Env { hops, index } => {
                    let site = self.site(e.span, Node::Expr(e));
                    self.emit(Op::EnvGet { dst, hops, index, site });
                }
                Place::Builtin(index) => {
                    self.emit(Op::BuiltinGet { dst, index });
                }
                Place::ByName => {
                    let site = self.site(e.span, Node::Expr(e));
                    self.emit(Op::NameGet { dst, site });
                }
            },
            ExprKind::Binary(op, span, a, b) => {
                let (x, xt) = self.operand(a)?;
                match Self::imm(b) {
                    Some(imm) => {
                        if xt {
                            self.pop_live();
                        }
                        let site = self.site(*span, Node::Expr(e));
                        self.emit(Op::BinI { op: *op, dst, a: x, imm, site });
                    }
                    None => {
                        let (y, yt) = self.operand(b)?;
                        if yt {
                            self.pop_live();
                        }
                        if xt {
                            self.pop_live();
                        }
                        let site = self.site(*span, Node::Expr(e));
                        self.emit(Op::Bin { op: *op, dst, a: x, b: y, site });
                    }
                }
            }
            ExprKind::Unary(op, span, x) => {
                let (a, at) = self.operand(x)?;
                if at {
                    self.pop_live();
                }
                match op {
                    UnOp::Neg => {
                        let site = self.site(*span, Node::None);
                        self.emit(Op::Neg { dst, a, site });
                    }
                    UnOp::Not => {
                        self.emit(Op::Not { dst, a });
                    }
                }
            }
            ExprKind::And(a, b) | ExprKind::Or(a, b) => {
                // The first value is kept while the second is evaluated, and goes after (5.3).
                self.into(a, dst)?;
                self.next_temp = dst + 1;
                self.live.push(Live::Temp(dst));
                let j = match &e.kind {
                    ExprKind::And(..) => self.emit(Op::JumpIfFalsy { c: dst, to: 0 }),
                    _ => self.emit(Op::JumpIfTruthy { c: dst, to: 0 }),
                };
                let t = self.value(b)?;
                self.pop_live();
                self.pop_live();
                self.emit(Op::Move { dst, src: t });
                let end = self.here();
                self.patch(j, end);
            }
            ExprKind::Coalesce(a, b) => {
                self.into(a, dst)?;
                self.next_temp = dst + 1;
                let j = self.emit(Op::JumpIfNotNull { c: dst, to: 0 });
                self.emit(Op::Clear { r: dst });
                self.into(b, dst)?;
                let end = self.here();
                self.patch(j, end);
            }
            ExprKind::Ternary(c, a, b) => {
                let mut no = Vec::new();
                self.branch(c, false, &mut no)?;
                self.into(a, dst)?;
                self.next_temp = dst + 1;
                let skip = self.emit(Op::Jump { to: 0 });
                let other = self.here();
                for j in no {
                    self.patch(j, other);
                }
                self.into(b, dst)?;
                let end = self.here();
                self.patch(skip, end);
            }
            ExprKind::Call { .. } | ExprKind::Index { .. } | ExprKind::Slice { .. } | ExprKind::Member { .. } | ExprKind::OptChain(_) => {
                // A chain's end: a `?.` that met null in it jumps here, null its value (5.5).
                let x = match &e.kind {
                    ExprKind::OptChain(x) => &**x,
                    _ => e,
                };
                let mut exits = Vec::new();
                self.chain(x, dst, &mut exits)?;
                let end = self.here();
                for j in exits {
                    self.patch(j, end);
                }
            }
            ExprKind::List(items) => {
                let n = u16::try_from(items.len()).map_err(|_| UNSUPPORTED_EXPR)?;
                self.items(dst + 1, items.iter())?;
                self.emit(Op::MakeList { dst, first: dst + 1, n });
            }
            ExprKind::Dict(entries) => {
                let constant = |(k, _): &(DictKey, Expr)| if let DictKey::Str(text, _) = k { Some(text.clone()) } else { None };
                match entries.iter().map(constant).collect::<Option<_>>().and_then(Keys::new) {
                    Some(keys) => {
                        self.items(dst + 1, entries.iter().map(|(_, x)| x))?;
                        self.emit(Op::MakeDictK { dst, first: dst + 1, shape: self.shapes.len() as u32 });
                        self.shapes.push(keys);
                    }
                    None => self.dict_by_key(entries, dst)?,
                }
            }
            ExprKind::FStr(parts) => {
                self.next_temp = dst + 1;
                self.emit(Op::FStrNew);
                self.live.push(Live::FStr);
                for p in parts {
                    match p {
                        FPart::Lit(text) => {
                            let k = self.key(text.clone());
                            self.emit(Op::FStrLit { k });
                        }
                        FPart::Expr { expr, fixed } => {
                            let t = self.value(expr)?;
                            self.pop_live();
                            let site = self.site(expr.span, Node::None);
                            self.emit(Op::FStrPart { src: t, fixed: fixed.map_or(NONE, u16::from), site });
                            self.next_temp = dst + 1;
                        }
                    }
                }
                self.pop_live();
                self.emit(Op::FStrEnd { dst });
            }
            ExprKind::Func(_) => {
                let over = self.closure_here()?;
                let site = self.site(e.span, Node::Expr(e));
                self.make_closure(dst, over, site);
            }
            ExprKind::Block(_) => return Err(Why::Ineligible),
        }
        self.next_temp = dst + 1;
        Ok(())
    }

    /// A postfix chain into `dst` (5.5): each step takes the value in `dst` and leaves its own
    /// there; a `?.` that meets null jumps to one of `exits` (the chain's end), the null kept.
    fn chain(&mut self, e: &Expr, dst: u16, exits: &mut Vec<usize>) -> Result<(), Why> {
        if super::vm::stack_too_deep() {
            return Err(TOO_DEEP);
        }
        match &e.kind {
            ExprKind::Member { obj, name, optional } => {
                self.chain(obj, dst, exits)?;
                self.next_temp = dst + 1;
                if *optional {
                    exits.push(self.emit(Op::JumpIfNull { c: dst, to: 0 }));
                }
                let site = self.site(name.span, Node::Expr(e));
                self.emit(Op::Member { dst, site });
            }
            ExprKind::Index { obj, index, bracket } => {
                self.chain(obj, dst, exits)?;
                self.next_temp = dst + 1;
                self.live.push(Live::Temp(dst));
                let k = self.value(index)?;
                self.pop_live();
                self.pop_live();
                let site = self.site(*bracket, Node::Expr(e));
                self.emit(Op::Index { dst, k, site });
            }
            ExprKind::Slice { obj, lo, hi, bracket } => {
                self.chain(obj, dst, exits)?;
                self.next_temp = dst + 1;
                self.live.push(Live::Temp(dst));
                let l = match lo {
                    Some(x) => self.value(x)?,
                    None => NONE,
                };
                let h = match hi {
                    Some(x) => self.value(x)?,
                    None => NONE,
                };
                if h != NONE {
                    self.pop_live();
                }
                if l != NONE {
                    self.pop_live();
                }
                self.pop_live();
                let site = self.site(*bracket, Node::Expr(e));
                self.emit(Op::Slice { dst, lo: l, hi: h, site });
            }
            ExprKind::Call { callee, args, paren } => {
                let spread = args.iter().any(|a| matches!(a, Arg::Spread(_)));
                let argc = u16::try_from(args.len()).map_err(|_| UNSUPPORTED_EXPR)?;
                let npos = args.iter().take_while(|a| matches!(a, Arg::Pos(_))).count() as u16;
                if let ExprKind::Member { obj, name, optional } = &callee.kind {
                    // A method: the object, then its target, then the arguments (5.5).
                    self.chain(obj, dst, exits)?;
                    self.next_temp = dst + 1;
                    if *optional {
                        exits.push(self.emit(Op::JumpIfNull { c: dst, to: 0 }));
                    }
                    self.live.push(Live::Temp(dst));
                    let site = self.site(name.span, Node::Expr(e));
                    if npos == argc && !crate::runtime::methods::is_method(&name.text) {
                        // No type's method: a dict's function (or a handle's method, or an error).
                        // The function goes in the next register and is called as `f(…)` is; the
                        // dict stays in `dst` until the result takes its place.
                        let f = self.alloc()?;
                        self.emit(Op::PrepMethod { o: dst, plain: false, field: true, site });
                        self.pop_live();
                        self.live.push(Live::Field { o: dst, n: 0 });
                        for (i, a) in args.iter().enumerate() {
                            let Arg::Pos(x) = a else { unreachable!("all by position") };
                            let t = self.value(x)?;
                            debug_assert_eq!(t, f + 1 + i as u16);
                            self.pop_live();
                            if let Some(Live::Field { n, .. }) = self.live.last_mut() {
                                *n += 1;
                            }
                        }
                        self.pop_live();
                        self.live.push(Live::Temp(dst));
                        let site = self.site(name.span, Node::Expr(e));
                        self.pop_live();
                        let j = self.emit(Op::CallField { o: dst, argc, to: 0, site });
                        self.emit(Op::Call { dst, f, argc, site });
                        let end = self.here();
                        self.patch(j, end);
                        self.next_temp = dst + 1;
                        return Ok(());
                    }
                    // A dict method's name, and arguments that run no code: `methods::no_target`.
                    let plain = !spread && crate::runtime::methods::is_dict_method(&name.text) && args.iter().all(|a| matches!(a, Arg::Pos(x) if matches!(x.kind, ExprKind::Name(..) | ExprKind::Int(_) | ExprKind::Str(_) | ExprKind::Null | ExprKind::Bool(_) | ExprKind::Float(_))));
                    self.emit(Op::PrepMethod { o: dst, plain, field: false, site });
                    self.pop_live();
                    if spread {
                        self.emit(Op::NewArgs);
                        self.live.push(Live::MethodArgs { o: dst });
                        self.gather(args, dst)?;
                        self.pop_live();
                        let site = self.site(name.span, Node::Expr(e));
                        self.emit(Op::CallMethodArgs { o: dst, site });
                        self.next_temp = dst + 1;
                        return Ok(());
                    }
                    self.live.push(Live::Method { o: dst, n: 0, npos, plain });
                    for (i, a) in args.iter().enumerate() {
                        let (Arg::Pos(x) | Arg::Named(_, x)) = a else { unreachable!("checked above") };
                        let t = self.value(x)?;
                        debug_assert_eq!(t, dst + 1 + i as u16);
                        self.pop_live();
                        if let Some(Live::Method { n, .. }) = self.live.last_mut() {
                            *n += 1;
                        }
                    }
                    self.pop_live();
                    let site = self.site(name.span, Node::Expr(e));
                    self.emit(Op::CallMethod { o: dst, argc, npos, plain, site });
                    self.next_temp = dst + 1;
                    return Ok(());
                }
                // The callee in `dst`, then its arguments in the registers after it. The caret
                // goes at a callee's name, else at the `(` (2.2).
                let at = match &callee.kind {
                    ExprKind::Name(..) => {
                        self.into(callee, dst)?;
                        callee.span
                    }
                    _ => {
                        self.chain(callee, dst, exits)?;
                        *paren
                    }
                };
                self.next_temp = dst + 1;
                if npos != argc && !spread {
                    // Named arguments: in registers, as positional ones are.
                    self.live.push(Live::Temp(dst));
                    let site = self.site(at, Node::Expr(e));
                    self.emit(Op::PrepNamed { f: dst, site });
                    self.pop_live();
                    self.live.push(Live::CallNamed { f: dst, n: 0, npos, site });
                    for (i, a) in args.iter().enumerate() {
                        let (Arg::Pos(x) | Arg::Named(_, x)) = a else { unreachable!("no spread here") };
                        let t = self.value(x)?;
                        debug_assert_eq!(t, dst + 1 + i as u16);
                        self.pop_live();
                        if let Some(Live::CallNamed { n, .. }) = self.live.last_mut() {
                            *n += 1;
                        }
                    }
                    self.pop_live();
                    let site = self.site(at, Node::Expr(e));
                    self.emit(Op::CallNamed { dst, f: dst, argc, npos, site });
                    self.next_temp = dst + 1;
                    return Ok(());
                }
                if npos != argc {
                    // Spread arguments: gathered as `args` gathers them.
                    self.live.push(Live::Temp(dst));
                    let site = self.site(at, Node::Expr(e));
                    self.emit(Op::PrepArgs { f: dst, site });
                    self.pop_live();
                    self.live.push(Live::Args { f: dst });
                    self.gather(args, dst)?;
                    self.pop_live();
                    let site = self.site(at, Node::Expr(e));
                    self.emit(Op::CallArgs { dst, f: dst, site });
                    self.next_temp = dst + 1;
                    return Ok(());
                }
                // A builtin (a name nothing can assign to): one op, its arguments after `dst`, which
                // stays empty. (Not the last side of `(c ? min : max)(x)`: a jump ends after its op.)
                if let Some(&Op::BuiltinGet { dst: d, index }) = self.ops.last() {
                    if d == dst && (self.label as usize) < self.ops.len() {
                        self.ops.pop();
                        self.live.push(Live::Items { first: dst + 1, n: 0 });
                        for a in args {
                            let Arg::Pos(x) = a else { unreachable!("checked above") };
                            self.value(x)?;
                            self.pop_live();
                            if let Some(Live::Items { n, .. }) = self.live.last_mut() {
                                *n += 1;
                            }
                        }
                        self.pop_live();
                        let site = self.site(at, Node::Expr(e));
                        self.emit(Op::CallBuiltin { dst, index, argc, site });
                        self.next_temp = dst + 1;
                        return Ok(());
                    }
                }
                self.live.push(Live::Temp(dst));
                let site = self.site(at, Node::Expr(e));
                match self.ops.last() {
                    // The callee read from an outer frame just before, at the site before: one op.
                    Some(&Op::EnvGet { dst: d, hops, index, site: s }) if d == dst && s + 1 == site && (self.label as usize) < self.ops.len() => {
                        *self.ops.last_mut().expect("checked") = Op::PrepEnv { f: dst, hops, index, argc, site: s };
                    }
                    _ => {
                        self.emit(Op::Prep { f: dst, argc, site });
                    }
                }
                self.pop_live();
                self.live.push(Live::Call { f: dst, n: 0, argc });
                for (i, a) in args.iter().enumerate() {
                    let Arg::Pos(x) = a else { unreachable!("checked above") };
                    let t = self.value(x)?;
                    debug_assert_eq!(t, dst + 1 + i as u16);
                    self.pop_live();
                    if let Some(Live::Call { n, .. }) = self.live.last_mut() {
                        *n += 1;
                    }
                }
                self.pop_live();
                let site = self.site(at, Node::Expr(e));
                self.emit(Op::Call { dst, f: dst, argc, site });
            }
            // The chain's start: any value.
            _ => self.into(e, dst)?,
        }
        self.next_temp = dst + 1;
        Ok(())
    }

    /// A call's arguments, each evaluated and gathered in order (the gathering is live).
    fn gather(&mut self, args: &[Arg], dst: u16) -> Result<(), Why> {
        for a in args {
            match a {
                Arg::Pos(x) => {
                    let t = self.value(x)?;
                    self.pop_live();
                    self.emit(Op::ArgPos { src: t });
                }
                Arg::Named(n, x) => {
                    let k = self.key(n.text.clone());
                    let t = self.value(x)?;
                    self.pop_live();
                    self.emit(Op::ArgNamed { k, src: t });
                }
                Arg::Spread(x) => {
                    let t = self.value(x)?;
                    self.pop_live();
                    let site = self.site(x.span, Node::Expr(x));
                    self.emit(Op::ArgSpread { src: t, site });
                }
            }
            self.next_temp = dst + 1;
        }
        Ok(())
    }

    /// Whether `cond`'s value is a bool, or a local's, which holds it: nothing is let go of when a
    /// jump on it takes the place of keeping it (5.3).
    fn is_test(&self, cond: &Expr) -> bool {
        match &cond.kind {
            ExprKind::Binary(op, ..) => matches!(op, BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge | BinOp::Eq | BinOp::Ne | BinOp::In | BinOp::NotIn),
            ExprKind::Unary(UnOp::Not, ..) | ExprKind::Bool(_) => true,
            ExprKind::Name(_, loc) => matches!(self.place(*loc), Place::Reg(_)),
            _ => false,
        }
    }

    /// Jumps taken where `cond` (`condition`'s reading of it) is `when`, to patch, into `out`; the
    /// ops go on where it isn't.
    fn branch(&mut self, cond: &Expr, when: bool, out: &mut Vec<usize>) -> Result<(), Why> {
        if super::vm::stack_too_deep() {
            return Err(TOO_DEEP);
        }
        match &cond.kind {
            ExprKind::Unary(UnOp::Not, _, x) => return self.branch(x, !when, out),
            ExprKind::And(a, b) | ExprKind::Or(a, b) if self.is_test(a) || matches!(a.kind, ExprKind::And(..) | ExprKind::Or(..)) && self.all_tests(a) => {
                // What `a` is when it decides alone.
                let alone = matches!(cond.kind, ExprKind::Or(..));
                if when == alone {
                    self.branch(a, alone, out)?;
                    return self.branch(b, when, out);
                }
                let mut past = Vec::new();
                self.branch(a, alone, &mut past)?;
                self.branch(b, when, out)?;
                let end = self.here();
                for j in past {
                    self.patch(j, end);
                }
                return Ok(());
            }
            // Only null equals null (`ops::eq`), so this can't fail.
            ExprKind::Binary(op @ (BinOp::Eq | BinOp::Ne), _, x, null) | ExprKind::Binary(op @ (BinOp::Eq | BinOp::Ne), _, null, x) if matches!(null.kind, ExprKind::Null) => {
                let (c, temp) = self.operand(x)?;
                if temp {
                    self.pop_live();
                    self.next_temp = c;
                }
                out.push(self.emit(Op::JumpNull { c, when: when == (*op == BinOp::Eq), to: 0 }));
                return Ok(());
            }
            _ => {}
        }
        let j = self.jump_unless(cond)?;
        if when {
            out.push(self.emit(Op::Jump { to: 0 }));
            let end = self.here();
            self.patch(j, end);
        } else {
            out.push(j);
        }
        Ok(())
    }

    /// `is_test` of each part of `&&` and `||`.
    fn all_tests(&self, cond: &Expr) -> bool {
        match &cond.kind {
            ExprKind::And(a, b) | ExprKind::Or(a, b) => !super::vm::stack_too_deep() && self.all_tests(a) && self.all_tests(b),
            _ => self.is_test(cond),
        }
    }

    /// A jump taken unless `cond` holds (`condition`'s reading of it), to patch.
    fn jump_unless(&mut self, cond: &Expr) -> Result<usize, Why> {
        if let ExprKind::Binary(op @ (BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge | BinOp::Eq | BinOp::Ne), span, a, b) = &cond.kind {
            let (x, xt) = self.operand(a)?;
            if let Some(imm) = Self::imm(b) {
                if xt {
                    self.pop_live();
                }
                let site = self.site(*span, Node::Expr(cond));
                let j = self.emit(Op::JumpCmpI { op: *op, a: x, imm, to: 0, site });
                if xt {
                    self.next_temp = x;
                }
                return Ok(j);
            }
            let (y, yt) = self.operand(b)?;
            if yt {
                self.pop_live();
            }
            if xt {
                self.pop_live();
            }
            let site = self.site(*span, Node::Expr(cond));
            let j = self.emit(Op::JumpCmp { op: *op, a: x, b: y, to: 0, site });
            if xt {
                self.next_temp = x;
            } else if yt {
                self.next_temp = y;
            }
            return Ok(j);
        }
        let t = self.value(cond)?;
        self.pop_live();
        self.next_temp = t;
        Ok(self.emit(Op::JumpIfNot { c: t, to: 0 }))
    }

    fn patch(&mut self, at: usize, target: u32) {
        self.label = self.label.max(target);
        match &mut self.ops[at] {
            Op::Jump { to } | Op::JumpIfNot { to, .. } | Op::JumpCmp { to, .. } | Op::JumpCmpI { to, .. } | Op::JumpIfFalsy { to, .. } | Op::JumpIfTruthy { to, .. } | Op::JumpIfNotNull { to, .. } | Op::JumpIfNull { to, .. } | Op::JumpNull { to, .. } | Op::CallField { to, .. } | Op::LoopLt { to, .. } | Op::IsRange { to, .. } | Op::IterNext { to, .. } => *to = target,
            _ => unreachable!("a jump"),
        }
    }

    // -- statements -------------------------------------------------------------------------------

    /// A body's statements, its `func`s made first (5.6); the walker makes those of framed code's own scope.
    fn stmts(&mut self, stmts: &[Stmt]) -> Result<(), Why> {
        let made = self.framed && self.open.len() == 1;
        for s in stmts.iter().filter(|_| !made) {
            if let StmtKind::Func(decl) = &s.kind {
                let over = self.closure_here()?;
                let dst = self.declare(decl.name.as_ref().expect("a `func` statement's name"), false);
                let site = self.site(s.span, Node::Stmt(s));
                self.make_closure(dst, over, site);
            }
        }
        for s in stmts {
            self.stmt(s)?;
        }
        Ok(())
    }

    /// A body: in a scope of its own when it has a frame (5.6).
    fn body(&mut self, b: &Body) -> Result<(), Why> {
        match &b.layout {
            Some(layout) => {
                let s = self.open_scope(layout)?;
                self.stmts(&b.stmts)?;
                self.close_scope(s);
            }
            None => self.stmts(&b.stmts)?,
        }
        Ok(())
    }

    fn open_scope(&mut self, layout: &Layout) -> Result<u16, Why> {
        let s = self.add_scope(layout)?;
        self.emit(Op::Enter { scope: s });
        self.live.push(Live::Scope(s));
        Ok(s)
    }

    fn close_scope(&mut self, s: u16) {
        self.emit(Op::Leave { scope: s });
        self.pop_live();
        let scope = self.open.pop().expect("an open scope");
        self.next_local -= scope.declared.len() as u16;
    }

    /// The register a declaration in the innermost scope goes to, now declared.
    fn declare(&mut self, name: &Name, is_const: bool) -> u16 {
        let scope = self.open.last_mut().expect("a scope");
        scope.declared[name.slot as usize] = true;
        let r = scope.first + name.slot as u16;
        if is_const {
            self.scopes[scope.id as usize].2[name.slot as usize] = true;
        }
        r
    }

    /// Whether the declared local `loc` names is a constant.
    fn decl_const(&self, loc: Loc) -> bool {
        matches!(self.place(loc), Place::Reg(r) if self.is_const(r))
    }

    /// Whether the local in register `r` is a constant.
    fn is_const(&self, r: u16) -> bool {
        self.open.iter().any(|s| r >= s.first && ((r - s.first) as usize) < s.declared.len() && self.scopes[s.id as usize].2[(r - s.first) as usize])
    }

    /// Everything live above `keep` let go of, as an early exit does: scopes left, temporaries
    /// cleared, innermost first.
    fn cleanup_to(&mut self, keep: usize, pending: Option<u16>) -> Result<(), Why> {
        for idx in (keep..self.live.len()).rev() {
            match self.live[idx] {
                Live::Try { finally, open, loops, next_local, .. } => {
                    // Leaving a `try` early: its finally, the outcome (`pending`) waiting (5.8).
                    self.emit(Op::StopIfInterrupted);
                    if let Some(f) = finally {
                        // SAFETY: the body is in the AST the compiled function owns.
                        self.finally_at(unsafe { &*f }, idx, open, loops, next_local, pending)?;
                    }
                }
                Live::Scope(s) => {
                    self.emit(Op::Leave { scope: s });
                }
                Live::Temp(r) => {
                    self.emit(Op::Clear { r });
                }
                Live::Iter => {
                    self.emit(Op::IterEnd);
                }
                Live::Kept { first, n } => {
                    for k in 0..n {
                        self.emit(Op::Clear { r: first + k });
                    }
                }
                Live::Call { .. } | Live::CallNamed { .. } | Live::Items { .. } | Live::Method { .. } | Live::Field { .. } | Live::Dict | Live::FStr | Live::Args { .. } | Live::MethodArgs { .. } => unreachable!("no expression is live between statements"),
            }
        }
        Ok(())
    }

    /// A `finally` compiled for an early exit from inside its `try`: as if where the `try` is
    /// (what was live inside it is let go of by now), the exit's value (`pending`) live.
    fn finally_at(&mut self, f: &Body, live: usize, open: u16, loops: u16, next_local: u16, pending: Option<u16>) -> Result<(), Why> {
        let live_tail = self.live.split_off(live);
        let open_tail = self.open.split_off(open as usize);
        let loops_tail = self.loops.split_off(loops as usize);
        let local = std::mem::replace(&mut self.next_local, next_local);
        if let Some(t) = pending {
            self.live.push(Live::Temp(t));
        }
        let r = self.body(f);
        if pending.is_some() {
            self.live.pop();
        }
        self.live.extend(live_tail);
        self.open.extend(open_tail);
        self.loops.extend(loops_tail);
        self.next_local = local;
        r
    }

    fn handler(&mut self, r: u16) -> Result<u16, Why> {
        self.handlers.push((0, r));
        u16::try_from(self.handlers.len() - 1).map_err(|_| TOO_BIG)
    }

    fn stmt(&mut self, s: &Stmt) -> Result<(), Why> {
        if super::vm::stack_too_deep() {
            return Err(TOO_DEEP);
        }
        if self.ops.len() > MAX_OPS {
            return Err(TOO_BIG);
        }
        match &s.kind {
            StmtKind::Expr(e) => {
                let t = self.value(e)?;
                self.pop_live();
                self.emit(Op::Clear { r: t });
                self.next_temp = t;
            }
            StmtKind::Let(name, value) => self.declaration(name, value.as_ref(), false)?,
            StmtKind::Const(name, value) => self.declaration(name, Some(value), true)?,
            StmtKind::Assign { target: Target::Name(n, loc), op: None, value } => match self.place(*loc) {
                Place::Reg(_) if self.decl_const(*loc) => {
                    // The value, then the walker's error (`write` refuses a constant).
                    let t = self.value(value)?;
                    self.pop_live();
                    let site = self.site(n.span, Node::Name(n));
                    self.emit(Op::ConstSet { src: t, site });
                    self.next_temp = t;
                }
                Place::Reg(r) => {
                    let t = self.value(value)?;
                    self.pop_live();
                    if !self.retarget(t, r) {
                        self.emit(Op::Set { r, src: t });
                    }
                    self.next_temp = t;
                }
                Place::Env { hops, index } => {
                    let t = self.value(value)?;
                    self.pop_live();
                    let site = self.site(n.span, Node::Name(n));
                    self.emit(Op::EnvSet { hops, index, src: t, site });
                    self.next_temp = t;
                }
                Place::Builtin(_) | Place::ByName => {
                    let t = self.value(value)?;
                    self.pop_live();
                    let site = self.site(n.span, Node::Name(n));
                    self.emit(Op::NameSet { src: t, site });
                    self.next_temp = t;
                }
            },
            StmtKind::Assign { target: Target::Name(_, loc), op: Some((op, op_span)), value } => match self.place(*loc) {
                Place::Reg(_) if self.decl_const(*loc) => {
                    self.walker_value(value)?;
                    let site = self.site(s.span, Node::Stmt(s));
                    self.emit(Op::WalkerStmt { site });
                }
                Place::Reg(r) if !self.is_const(r) && Self::imm(value).is_some() => {
                    let site = self.site(*op_span, Node::None);
                    self.emit(Op::CompoundI { op: *op, r, imm: Self::imm(value).expect("checked"), site });
                }
                Place::Reg(r) if !self.is_const(r) => {
                    let (rhs, rt) = self.operand(value)?;
                    if rt {
                        self.pop_live();
                    }
                    let site = self.site(*op_span, Node::None);
                    self.emit(Op::Compound { op: *op, r, rhs, site });
                    if rt {
                        self.next_temp = rhs;
                    }
                }
                Place::Env { hops, index } if Self::imm(value).is_some() => {
                    let site = self.site(s.span, Node::Stmt(s));
                    self.emit(Op::CompoundEnvI { op: *op, hops, index, imm: Self::imm(value).expect("checked"), site });
                }
                Place::Env { hops, index } if matches!(&value.kind, ExprKind::Name(_, l) if matches!(self.place(*l), Place::Reg(_) | Place::Env { .. })) => {
                    let ExprKind::Name(_, l) = &value.kind else { unreachable!("checked") };
                    let site = self.site(s.span, Node::Stmt(s));
                    match self.place(*l) {
                        Place::Reg(rhs) => self.emit(Op::CompoundEnvR { op: *op, hops, index, rhs, site }),
                        Place::Env { hops: rh, index: ri } => self.emit(Op::CompoundEnvN { op: *op, hops, index, rh, ri, site }),
                        _ => unreachable!("checked"),
                    };
                }
                Place::Env { hops, index } => {
                    // `compound_slot`: the old value, the right side, the store.
                    let o = self.alloc()?;
                    let site = self.site(s.span, Node::Stmt(s));
                    self.emit(Op::CompoundOld { dst: o, hops, index, site });
                    self.live.push(Live::Temp(o));
                    let t = self.value(value)?;
                    debug_assert_eq!(t, o + 1);
                    self.pop_live();
                    self.pop_live();
                    let site = self.site(s.span, Node::Stmt(s));
                    self.emit(Op::CompoundStore { old: o, hops, index, site });
                    self.next_temp = o;
                }
                // A builtin or a name by name: as the walker runs the statement.
                _ => {
                    self.walker_value(value)?;
                    let site = self.site(s.span, Node::Stmt(s));
                    self.emit(Op::WalkerStmt { site });
                }
            },
            StmtKind::Assign { target: Target::Member(obj, name), op, value } => {
                // The object, (its old value,) the value: as `assign` evaluates them (5.3).
                let o = self.value(obj)?;
                if op.is_some() {
                    let site = self.site(name.span, Node::Stmt(s));
                    self.emit(Op::MemberOld { o, site });
                    let old = self.alloc()?;
                    debug_assert_eq!(old, o + 1);
                    self.live.push(Live::Temp(old));
                }
                let t = self.value(value)?;
                debug_assert_eq!(t, if op.is_some() { o + 2 } else { o + 1 });
                self.pop_live();
                if op.is_some() {
                    self.pop_live();
                }
                self.pop_live();
                let site = self.site(name.span, Node::Stmt(s));
                self.emit(if op.is_some() { Op::CompoundMember { o, site } } else { Op::SetMember { o, site } });
                self.next_temp = o;
            }
            StmtKind::Assign { target: Target::Index(obj, index, bracket), op, value } => {
                let o = self.value(obj)?;
                let k = self.value(index)?;
                debug_assert_eq!(k, o + 1);
                if op.is_some() {
                    let site = self.site(*bracket, Node::Stmt(s));
                    self.emit(Op::IndexOld { o, site });
                    let old = self.alloc()?;
                    debug_assert_eq!(old, o + 2);
                    self.live.push(Live::Temp(old));
                }
                let t = self.value(value)?;
                debug_assert_eq!(t, if op.is_some() { o + 3 } else { o + 2 });
                self.pop_live();
                if op.is_some() {
                    self.pop_live();
                }
                self.pop_live();
                self.pop_live();
                let site = self.site(*bracket, Node::Stmt(s));
                self.emit(if op.is_some() { Op::CompoundIndex { o, site } } else { Op::SetIndex { o, site } });
                self.next_temp = o;
            }
            StmtKind::If { arms, else_ } => {
                let mut ends = Vec::new();
                for (cond, b) in arms {
                    let mut no = Vec::new();
                    self.branch(cond, false, &mut no)?;
                    self.body(b)?;
                    ends.push(self.emit(Op::Jump { to: 0 }));
                    let next = self.here();
                    for j in no {
                        self.patch(j, next);
                    }
                }
                if let Some(b) = else_ {
                    self.body(b)?;
                }
                let end = self.here();
                for j in ends {
                    self.patch(j, end);
                }
            }
            StmtKind::While { cond, body } => {
                self.loops_seen = true;
                let top = self.here();
                let mut no = Vec::new();
                self.branch(cond, false, &mut no)?;
                let outer = self.live.len();
                let scope = body.layout.as_ref().map(|l| self.open_scope(l)).transpose()?;
                self.loops.push(Loop { outer, body: self.live.len(), breaks: Vec::new(), continues: Vec::new() });
                self.stmts(&body.stmts)?;
                let lp = self.loops.pop().expect("this loop");
                let cont = self.here();
                if let Some(s) = scope {
                    self.close_scope(s);
                }
                self.emit(Op::Jump { to: top });
                let end = self.here();
                for j in no {
                    self.patch(j, end);
                }
                for j in lp.continues {
                    self.patch(j, cont);
                }
                for j in lp.breaks {
                    self.patch(j, end);
                }
            }
            StmtKind::For { first, second: None, iter: ForIter::Range(a, b), body } => {
                self.loops_seen = true;
                let lo = self.value(a)?;
                let hi = self.value(b)?;
                let site = self.site(a.span, Node::None);
                let _ = self.site(b.span, Node::None);
                self.emit(Op::RangeCheck { lo, hi, site });
                let head = self.here();
                let top = self.emit(Op::LoopLt { i: lo, end: hi, to: 0 });
                let layout = body.layout.as_ref().ok_or(Why::Unsupported("a for body without a frame"))?;
                let outer = self.live.len();
                let scope = self.open_scope(layout)?;
                let var = self.declare(first, false);
                self.emit(Op::DeclareInt { r: var, from: lo });
                self.loops.push(Loop { outer, body: self.live.len(), breaks: Vec::new(), continues: Vec::new() });
                self.stmts(&body.stmts)?;
                let lp = self.loops.pop().expect("this loop");
                let cont = self.here();
                self.close_scope(scope);
                self.emit(Op::Inc { r: lo });
                self.emit(Op::Jump { to: head });
                let end = self.here();
                self.patch(top, end);
                for j in lp.continues {
                    self.patch(j, cont);
                }
                for j in lp.breaks {
                    self.patch(j, end);
                }
                // The bounds, ints, let go of.
                self.pop_live();
                self.pop_live();
                self.emit(Op::Clear { r: hi });
                self.emit(Op::Clear { r: lo });
                self.next_temp = lo;
            }
            StmtKind::For { first, second, iter: ForIter::Value(e), body } => {
                self.loops_seen = true;
                let layout = body.layout.as_ref().ok_or(Why::Unsupported("a for body without a frame"))?;
                let start = self.next_temp;
                // `for i in range(…)` counts without making the list, when `range` is the builtin
                // (5.8); else, as for any value, the iterable is evaluated once and walked.
                let mut to_loop = None;
                if let ExprKind::Call { callee, args, .. } = &e.kind {
                    if matches!(&callee.kind, ExprKind::Name(n, _) if &**n == "range") && args.iter().all(|a| matches!(a, Arg::Pos(_))) {
                        let n = u16::try_from(args.len()).map_err(|_| UNSUPPORTED_EXPR)?;
                        let f = self.value(callee)?;
                        let not_range = self.emit(Op::IsRange { r: f, to: 0 });
                        self.live.push(Live::Items { first: f + 1, n: 0 });
                        for (i, a) in args.iter().enumerate() {
                            let Arg::Pos(x) = a else { unreachable!("checked above") };
                            let t = self.value(x)?;
                            debug_assert_eq!(t, f + 1 + i as u16);
                            self.pop_live();
                            if let Some(Live::Items { n, .. }) = self.live.last_mut() {
                                *n += 1;
                            }
                        }
                        self.pop_live();
                        let site = self.site(e.span, Node::Expr(e));
                        self.emit(Op::IterRange { first: f + 1, n, site });
                        self.pop_live();
                        self.emit(Op::Clear { r: f });
                        to_loop = Some(self.emit(Op::Jump { to: 0 }));
                        let other = self.here();
                        self.patch(not_range, other);
                        // Not the builtin: its value goes, and the call is evaluated as written.
                        self.emit(Op::Clear { r: f });
                        self.next_temp = start;
                    }
                }
                let t = self.value(e)?;
                self.pop_live();
                let site = self.site(e.span, Node::Stmt(s));
                self.emit(Op::IterStart { src: t, site });
                if let Some(j) = to_loop {
                    let here = self.here();
                    self.patch(j, here);
                }
                self.live.push(Live::Iter);
                self.next_temp = start;
                // The variables' next values, then the loop's own copies of them.
                let a = self.alloc()?;
                self.alloc()?;
                let keep = self.alloc()?;
                self.alloc()?;
                self.alloc()?;
                let two = second.is_some();
                let top = self.here();
                let site = self.site(e.span, Node::Stmt(s));
                let next = self.emit(Op::IterNext { a, keep, two, to: 0, site });
                let outer = self.live.len();
                self.live.push(Live::Kept { first: keep, n: 3 });
                let scope = self.open_scope(layout)?;
                let r = self.declare(first, false);
                self.emit(Op::Declare { r, src: a });
                if let Some(n) = second {
                    let r = self.declare(n, false);
                    self.emit(Op::Declare { r, src: a + 1 });
                }
                self.loops.push(Loop { outer, body: self.live.len(), breaks: Vec::new(), continues: Vec::new() });
                self.stmts(&body.stmts)?;
                let lp = self.loops.pop().expect("this loop");
                let cont = self.here();
                self.close_scope(scope);
                for k in keep..keep + 3 {
                    self.emit(Op::Clear { r: k });
                }
                self.pop_live();
                self.emit(Op::Jump { to: top });
                let end = self.here();
                self.patch(next, end);
                for j in lp.continues {
                    self.patch(j, cont);
                }
                for j in lp.breaks {
                    self.patch(j, end);
                }
                self.emit(Op::IterEnd);
                self.pop_live();
                self.next_temp = start;
            }
            StmtKind::For { .. } => return Err(Why::Unsupported("a for of two variables over a range")),
            StmtKind::Return(Some(e)) if self.fn_local(e).is_some() && !self.live.iter().any(|l| matches!(l, Live::Try { .. })) => {
                // A function-scope local: read by `Ret` itself (no scope that cleanup leaves
                // holds it, and no finally runs before it is read).
                let src = self.fn_local(e).expect("checked");
                self.cleanup_to(0, None)?;
                self.emit(Op::Ret { src });
            }
            StmtKind::Return(value) => {
                let t = match value {
                    Some(e) => Some(self.value(e)?),
                    None => None,
                };
                if t.is_some() {
                    self.pop_live();
                }
                self.cleanup_to(0, t)?;
                if self.region {
                    // Out of the loop as the walker's return, to the walker running it.
                    self.emit(Op::ReturnOut { src: t.unwrap_or(NONE) });
                    if let Some(src) = t {
                        self.next_temp = src;
                    }
                    return Ok(());
                }
                match t {
                    Some(src) => {
                        self.emit(Op::Ret { src });
                        self.next_temp = src;
                    }
                    None => {
                        self.emit(Op::RetNull);
                    }
                }
            }
            StmtKind::Break | StmtKind::Continue => {
                let lp = self.loops.last().ok_or(Why::Unsupported("a break outside a loop"))?;
                let keep = if matches!(s.kind, StmtKind::Break) { lp.outer } else { lp.body };
                self.cleanup_to(keep, None)?;
                let j = self.emit(Op::Jump { to: 0 });
                let lp = self.loops.last_mut().expect("checked above");
                if matches!(s.kind, StmtKind::Break) {
                    lp.breaks.push(j);
                } else {
                    lp.continues.push(j);
                }
            }
            StmtKind::Throw(e) => {
                let t = self.value(e)?;
                self.pop_live();
                // At the keyword (5.9).
                let keyword = Span { hi: s.span.lo + 5, ..s.span };
                let site = self.site(keyword, Node::None);
                self.emit(Op::Throw { src: t, site });
                self.next_temp = t;
            }
            // Made already (`stmts`).
            StmtKind::Func(_) => {}
            StmtKind::Import { .. } | StmtKind::EngineImport(_) | StmtKind::Extern(_) | StmtKind::Block(_) | StmtKind::Lang { .. } => return Err(Why::Ineligible),
            StmtKind::Try { body, catch, finally } => {
                // `exec_try` (5.8): the error, kept while a catch or finally runs, in `perr`.
                let perr = self.alloc()?;
                let fin = finally.as_ref().map(|b| b as *const Body);
                let level = |c: &Self, handler| Live::Try { handler, finally: fin, open: c.open.len() as u16, loops: c.loops.len() as u16, next_local: c.next_local };
                let h_body = self.handler(perr)?;
                self.live.push(level(self, h_body));
                self.body(body)?;
                self.pop_live();
                self.emit(Op::StopIfInterrupted);
                if let Some(f) = finally {
                    self.body(f)?;
                }
                let mut ends = vec![self.emit(Op::Jump { to: 0 })];
                // The body's error, in `perr`.
                self.handlers[h_body as usize].0 = self.here();
                self.label = self.label.max(self.here());
                self.emit(Op::StopIfInterrupted);
                if let Some((name, cbody)) = catch {
                    let layout = cbody.layout.as_ref().ok_or(Why::Unsupported("a catch body without a frame"))?;
                    // The catch body's own errors and early exits: the error it caught goes, then
                    // its scope (with the name's copy), then the finally runs. Without a name,
                    // `exec_try`'s copy of the error is let go of after the scope.
                    let h_catch = self.handler(perr)?;
                    self.live.push(level(self, h_catch));
                    if name.is_none() {
                        self.live.push(Live::Temp(perr));
                    }
                    let scope = self.open_scope(layout)?;
                    if let Some(n) = name {
                        let r = self.declare(n, false);
                        self.emit(Op::Dup { dst: r, src: perr });
                        self.live.push(Live::Temp(perr));
                    }
                    self.stmts(&cbody.stmts)?;
                    if name.is_some() {
                        self.pop_live();
                        self.emit(Op::Clear { r: perr });
                        self.close_scope(scope);
                    } else {
                        self.close_scope(scope);
                        self.pop_live();
                        self.emit(Op::Clear { r: perr });
                    }
                    self.pop_live();
                    self.emit(Op::StopIfInterrupted);
                    if let Some(f) = finally {
                        self.body(f)?;
                    }
                    ends.push(self.emit(Op::Jump { to: 0 }));
                    // The catch body's error, in `perr`.
                    self.handlers[h_catch as usize].0 = self.here();
                    self.label = self.label.max(self.here());
                    self.emit(Op::StopIfInterrupted);
                }
                // A pending error: the finally, then the error on its way.
                self.live.push(Live::Temp(perr));
                if let Some(f) = finally {
                    self.body(f)?;
                }
                self.pop_live();
                let site = self.site(s.span, Node::None);
                self.emit(Op::Rethrow { r: perr, site });
                let end = self.here();
                for j in ends {
                    self.patch(j, end);
                }
                self.next_temp = perr;
            }
        }
        Ok(())
    }

    /// `let`/`const`: the value, then the name declared (`let x = x + 1` reads the outer `x`).
    fn declaration(&mut self, name: &Name, value: Option<&Expr>, is_const: bool) -> Result<(), Why> {
        let t = match value {
            Some(e) => self.value(e)?,
            None => {
                let t = self.alloc()?;
                let k = self.konst(Value::Null);
                self.emit(Op::Lit { dst: t, k });
                self.live.push(Live::Temp(t));
                t
            }
        };
        self.pop_live();
        if self.open.len() == 1 && self.framed && self.in_frame[name.slot as usize] {
            // Into the frame, as the walker declares it.
            self.emit(Op::Frame { what: u8::from(is_const), a: name.slot as u16, b: u32::from(t) });
            self.next_temp = t;
            return Ok(());
        }
        let r = self.declare(name, is_const);
        if !self.retarget(t, r) {
            self.emit(Op::Declare { r, src: t });
        }
        self.next_temp = t;
        Ok(())
    }

    fn finish(self) -> Result<Code, Why> {
        // One at least: machine code returns a null in the first.
        let nregs = self.max_temp.max(1);
        let n = self.ops.len() as u32;
        for op in self.ops.iter() {
            let to = match *op {
                Op::Jump { to } | Op::JumpIfNot { to, .. } | Op::JumpCmp { to, .. } | Op::JumpCmpI { to, .. } | Op::JumpIfFalsy { to, .. } | Op::JumpIfTruthy { to, .. } | Op::JumpIfNotNull { to, .. } | Op::JumpIfNull { to, .. } | Op::JumpNull { to, .. } | Op::CallField { to, .. } | Op::LoopLt { to, .. } | Op::IsRange { to, .. } | Op::IterNext { to, .. } => Some(to),
                _ => None,
            };
            if to.is_some_and(|t| t >= n) {
                return Err(Why::Unsupported("a jump out of the code"));
            }
        }
        let scopes = self.scopes.into_iter().map(|(first, layout, consts)| ScopeInfo { first, layout, consts: consts.into_boxed_slice() }).collect();
        Ok(Code {
            ops: self.ops.into_boxed_slice(),
            sites: self.sites.into_boxed_slice(),
            plans: self.plans.into_boxed_slice(),
            consts: self.consts.into_boxed_slice(),
            keys: self.keys.into_boxed_slice(),
            shapes: self.shapes.into_boxed_slice(),
            handlers: self.handlers.into_boxed_slice(),
            scopes,
            nregs,
            nparams: 0,
            defaults: Box::default(),
            nlocals: self.nlocals,
            fn_scope_len: self.fn_len,
            loops: self.loops_seen,
            framed: self.framed,
            in_frame: self.in_frame.into_boxed_slice(),
            machine: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::ast::{FuncBody, FuncDecl};

    /// The loops at any depth, each a region if the walker reaches it (4.5).
    fn loops_in_stmt<'a>(s: &'a Stmt, out: &mut Vec<&'a Stmt>) {
        let bodies: Vec<&Body> = match &s.kind {
            StmtKind::While { body, .. } | StmtKind::For { body, .. } => {
                out.push(s);
                vec![body]
            }
            StmtKind::If { arms, else_ } => arms.iter().map(|(_, b)| b).chain(else_.iter()).collect(),
            StmtKind::Try { body, catch, finally } => std::iter::once(body).chain(catch.iter().map(|(_, b)| b)).chain(finally.iter()).collect(),
            StmtKind::Func(d) => match &d.body {
                FuncBody::Block(b) => vec![b],
                FuncBody::Expr(_) => vec![],
            },
            _ => vec![],
        };
        for b in bodies {
            b.stmts.iter().for_each(|s| loops_in_stmt(s, out));
        }
    }

    fn funcs_in_stmt<'a>(s: &'a Stmt, out: &mut Vec<&'a FuncDecl>) {
        match &s.kind {
            StmtKind::Let(_, e) | StmtKind::Return(e) => e.iter().for_each(|e| funcs_in_expr(e, out)),
            StmtKind::Const(_, e) | StmtKind::Expr(e) | StmtKind::Throw(e) => funcs_in_expr(e, out),
            StmtKind::Lang { entries, .. } => entries.iter().for_each(|(_, e)| funcs_in_expr(e, out)),
            StmtKind::Assign { target, value, .. } => {
                match target {
                    Target::Name(..) => {}
                    Target::Member(o, _) => funcs_in_expr(o, out),
                    Target::Index(o, k, _) => {
                        funcs_in_expr(o, out);
                        funcs_in_expr(k, out);
                    }
                }
                funcs_in_expr(value, out);
            }
            StmtKind::If { arms, else_ } => {
                for (c, b) in arms {
                    funcs_in_expr(c, out);
                    b.stmts.iter().for_each(|s| funcs_in_stmt(s, out));
                }
                else_.iter().for_each(|b| b.stmts.iter().for_each(|s| funcs_in_stmt(s, out)));
            }
            StmtKind::While { cond, body } => {
                funcs_in_expr(cond, out);
                body.stmts.iter().for_each(|s| funcs_in_stmt(s, out));
            }
            StmtKind::For { iter, body, .. } => {
                match iter {
                    ForIter::Value(e) => funcs_in_expr(e, out),
                    ForIter::Range(a, b) => {
                        funcs_in_expr(a, out);
                        funcs_in_expr(b, out);
                    }
                }
                body.stmts.iter().for_each(|s| funcs_in_stmt(s, out));
            }
            StmtKind::Try { body, catch, finally } => {
                for b in std::iter::once(body).chain(catch.iter().map(|(_, b)| b)).chain(finally.iter()) {
                    b.stmts.iter().for_each(|s| funcs_in_stmt(s, out));
                }
            }
            StmtKind::Func(d) => funcs_in_decl(d, out),
            _ => {}
        }
    }

    fn funcs_in_decl<'a>(d: &'a FuncDecl, out: &mut Vec<&'a FuncDecl>) {
        out.push(d);
        d.params.iter().filter_map(|(_, x)| x.as_ref()).for_each(|x| funcs_in_expr(x, out));
        match &d.body {
            FuncBody::Expr(e) => funcs_in_expr(e, out),
            FuncBody::Block(b) => b.stmts.iter().for_each(|s| funcs_in_stmt(s, out)),
        }
    }

    fn funcs_in_expr<'a>(e: &'a Expr, out: &mut Vec<&'a FuncDecl>) {
        match &e.kind {
            ExprKind::FStr(parts) => parts.iter().for_each(|p| {
                if let FPart::Expr { expr, .. } = p {
                    funcs_in_expr(expr, out)
                }
            }),
            ExprKind::List(xs) => xs.iter().for_each(|x| funcs_in_expr(x, out)),
            ExprKind::Dict(entries) => entries.iter().for_each(|(k, v)| {
                if let DictKey::Computed(k) = k {
                    funcs_in_expr(k, out);
                }
                funcs_in_expr(v, out);
            }),
            ExprKind::Unary(_, _, x) | ExprKind::OptChain(x) | ExprKind::Member { obj: x, .. } => funcs_in_expr(x, out),
            ExprKind::Binary(_, _, a, b) | ExprKind::And(a, b) | ExprKind::Or(a, b) | ExprKind::Coalesce(a, b) | ExprKind::Index { obj: a, index: b, .. } => {
                funcs_in_expr(a, out);
                funcs_in_expr(b, out);
            }
            ExprKind::Ternary(a, b, c) => [a, b, c].iter().for_each(|x| funcs_in_expr(x, out)),
            ExprKind::Call { callee, args, .. } => {
                funcs_in_expr(callee, out);
                args.iter().for_each(|a| match a {
                    Arg::Pos(x) | Arg::Named(_, x) | Arg::Spread(x) => funcs_in_expr(x, out),
                });
            }
            ExprKind::Slice { obj, lo, hi, .. } => {
                funcs_in_expr(obj, out);
                lo.iter().chain(hi.iter()).for_each(|x| funcs_in_expr(x, out));
            }
            ExprKind::Func(d) => funcs_in_decl(d, out),
            _ => {}
        }
    }

    /// The review of 5.7: an engine block in a statement compiled code hands to the walker (`op=`
    /// on a name nothing declares, or a builtin) keeps its function on the walker, as a block
    /// anywhere else does (5.12), while a `func` there makes it framed.
    #[test]
    fn a_walker_statement_holding_a_block_needs_heap_frames() {
        let compiled = |src: &str| {
            let program = crate::syntax::parser::parse_str(src).unwrap();
            let mut decls = Vec::new();
            program.iter().for_each(|s| funcs_in_stmt(s, &mut decls));
            compile(decls[0]).map(|c| c.framed)
        };
        assert_eq!(compiled("func f(k) {\n    nope += @py(k) { k }\n    return k\n}\n"), Err(Why::Ineligible));
        assert_eq!(compiled("func f(k) {\n    nope += len([() => k])\n    return k\n}\n"), Ok(true));
    }

    /// ROADMAP 4.3 and 5.7: every function in the tests and the benchmarks compiles, framed when
    /// it makes closures over its own scope, unless it needs heap frames the walker makes (a
    /// closure made in a nested scope, a name declared by name): nothing is left to the walker as
    /// `Unsupported` but a body too big on purpose.
    #[test]
    fn every_function_that_can_compile_does() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        let mut dirs = vec![root.join("tests"), root.join("bench")];
        while let Some(d) = dirs.pop() {
            for entry in std::fs::read_dir(&d).unwrap() {
                let p = entry.unwrap().path();
                if p.is_dir() {
                    if p.file_name().is_some_and(|n| n != "fixtures") {
                        dirs.push(p);
                    }
                } else if p.extension().is_some_and(|x| x == "v2") {
                    files.push(p);
                }
            }
        }
        let (mut compiled, mut framed, mut left) = (0, 0, Vec::new());
        for p in &files {
            let Ok(text) = std::fs::read_to_string(p) else { continue };
            // A file the parser refuses (a test of a parse error) has no functions to compile.
            let Ok(program) = crate::syntax::parser::parse_str(&text) else { continue };
            let mut loops = Vec::new();
            program.iter().for_each(|s| loops_in_stmt(s, &mut loops));
            for s in loops {
                match compile_region(s) {
                    Ok(_) => compiled += 1,
                    Err(Why::Ineligible) | Err(TOO_BIG) => {}
                    Err(Why::Unsupported(what)) => left.push(format!("{} line {}: a loop: {what}", p.display(), s.span.line)),
                    Err(Why::Frame) => left.push(format!("{} line {}: a loop asked for a frame", p.display(), s.span.line)),
                }
            }
            let mut decls = Vec::new();
            program.iter().for_each(|s| funcs_in_stmt(s, &mut decls));
            for d in decls {
                match compile(d) {
                    Ok(code) => {
                        compiled += 1;
                        framed += usize::from(code.framed);
                    }
                    // Needs heap frames, or past the size limit on purpose (vm_nested_try.v2).
                    Err(Why::Ineligible) | Err(TOO_BIG) => {}
                    Err(Why::Unsupported(what)) => left.push(format!("{} line {}: {what}", p.display(), d.span.line)),
                    Err(Why::Frame) => left.push(format!("{} line {}: asked for a frame", p.display(), d.span.line)),
                }
            }
        }
        assert!(left.is_empty(), "left to the walker:\n{}", left.join("\n"));
        assert!(compiled > 300, "only {compiled} functions compiled");
        assert!(framed > 50, "only {framed} framed functions compiled");
    }
}
