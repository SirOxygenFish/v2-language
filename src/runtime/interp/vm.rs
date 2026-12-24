//! Compiled code (INTERNALS 5.12): register code for function bodies, run on the interpreter's
//! register stack (framed code in the walker's call frame too). The walker stays the definition:
//! every op does what the walker's node does, in its order, releasing what it releases when it
//! does.

use std::rc::Rc;

use super::{int_op, Interp};
use crate::runtime::builtins::BUILTINS;
use crate::runtime::env::{self, declare_at, lookup, new_frame, AssignError, Env, Slot};
use crate::runtime::error::{Exec, Flow};
use crate::runtime::methods::{self, DICT_METHODS, LIST_METHODS, STR_METHODS};
use crate::runtime::ops;
use crate::runtime::value::{Callable, Value};
use crate::syntax::ast::{Arg, BinOp, Expr, ExprKind, ForIter, FuncBody, FuncDecl, Layout, Name, Stmt, StmtKind, UnOp};
use crate::syntax::span::Span;

/// A function body's register code. Its `FuncDecl` owns it and the AST its sites point into.
pub struct Code {
    pub(super) ops: Box<[Op]>,
    pub(super) sites: Box<[Site]>,
    pub(super) plans: Box<[Box<[Undo]>]>,
    pub(super) consts: Box<[Value]>,
    /// Constant texts: dict literal keys and f-string pieces.
    pub(super) keys: Box<[Rc<str>]>,
    pub(super) shapes: Box<[crate::runtime::value::Keys]>,
    /// Where an error goes in a `try` (`Undo::Catch`): the handler's op and the register that
    /// takes the error.
    pub(super) handlers: Box<[(u32, u16)]>,
    pub(super) scopes: Box<[ScopeInfo]>,
    /// Registers a call's window has.
    pub(super) nregs: u16,
    /// The function's parameters (none for a loop region): a call in a window gives exactly these.
    pub(super) nparams: u16,
    /// Each parameter's default when it is a literal (`filled`).
    pub(super) defaults: Box<[Option<Value>]>,
    /// Registers below are locals (read by copy), the rest temporaries (read by move).
    pub(super) nlocals: u16,
    /// The function scope's registers (its layout): what the call leaves (5.12); none for a
    /// loop region.
    pub(super) fn_scope_len: u16,
    /// Whether the body loops: only then does running it from a walker's frame (`run_in_frame`)
    /// pay for moving the frame's values.
    pub(super) loops: bool,
    /// Framed code (`compile`): it runs in the walker's call frame (`run_framed`), never in a
    /// window of its own; that frame has its function scope's names marked here, by slot, and
    /// registers the others.
    pub(super) framed: bool,
    pub(super) in_frame: Box<[bool]>,
    /// Its machine code (5.13), made once it is compiled.
    pub(super) machine: Option<crate::runtime::jit::Machine>,
}

impl Drop for Code {
    fn drop(&mut self) {
        // Its function's address is free for another's: call sites' caches go stale (5.13).
        crate::runtime::jit::forget_callees();
    }
}

impl std::fmt::Debug for Code {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<code: {} ops, {} registers>", self.ops.len(), self.nregs)
    }
}

/// A source scope with a frame: its registers and names.
pub(super) struct ScopeInfo {
    pub first: u16,
    pub layout: Layout,
    pub consts: Box<[bool]>,
}

/// Where an op is in the source, for its errors and the walker's hints: the span the walker
/// raises at, the AST node, what to release if the op fails (`plans`), and the framed scopes open
/// there, innermost first (for names looked up by name).
pub(super) struct Site {
    pub span: Span,
    pub node: Node,
    pub plan: u32,
    pub open: Box<[u16]>,
}

/// An AST node a site points into. The `FuncDecl` that owns this code owns the node, and the AST
/// never moves or changes after it is resolved.
#[derive(Clone, Copy)]
pub(super) enum Node {
    None,
    Expr(*const Expr),
    Name(*const Name),
    Stmt(*const Stmt),
}

impl Node {
    pub(super) fn expr(self) -> &'static Expr {
        match self {
            // SAFETY: see `Node`; the reference doesn't outlive the call that uses it.
            Node::Expr(p) => unsafe { &*p },
            _ => unreachable!("a site of an expression"),
        }
    }

    pub(super) fn stmt(self) -> &'static Stmt {
        match self {
            // SAFETY: as for `expr`.
            Node::Stmt(p) => unsafe { &*p },
            _ => unreachable!("a site of a statement"),
        }
    }

    fn name(self) -> &'static Name {
        match self {
            // SAFETY: as for `expr`.
            Node::Name(p) => unsafe { &*p },
            _ => unreachable!("a site of a name"),
        }
    }
}

/// What a failing op releases, in order: the walker's Rust locals the error unwinds through.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) enum Undo {
    /// A temporary, dropped.
    Clear(u16),
    /// A call's arguments so far, dropped first to last (as a frame or a vector drops them).
    Args { first: u16, n: u16 },
    /// A call's preparation (its frame, a waiting callee's target), if it made one: the callee
    /// is in `f` (see `window_code`).
    Prep { f: u16, argc: u16 },
    /// A scope, left.
    Leave(u16),
    /// A call's arguments so far as `args` holds them: the named ones (from `npos` on) dropped
    /// first, then the positional ones, each in order (its two vectors, the later first).
    ArgsNamed { first: u16, npos: u16, n: u16 },
    /// A call's preparation with named arguments, if it was pushed (`filled`): its callee's register, its site.
    PrepNamed { f: u16, site: u32 },
    /// A method call's target, popped (`Vm.methods`), if the object in this register has one there
    /// (`methods::no_target`).
    Method { o: u16, plain: bool },
    /// `Live::Field`'s function in `f`, or its target.
    Field { f: u16 },
    /// A dict literal's map so far, popped and dropped (`Vm.dicts`).
    Dict,
    /// An f-string's text so far (`Vm.strings`).
    FStr,
    /// A call's gathered arguments (`Vm.args`).
    Gathered,
    /// A `for` loop's iteration: what is left of its snapshot, then its iterable (`Vm.iters`).
    Iter,
    /// A `try` (5.8): an error stops unwinding here and goes to the handler (its catch, or its
    /// finally with the error pending); `exit` goes on.
    Catch(u16),
}

/// One instruction. Registers are window offsets; `site` indexes `Code.sites`.
#[derive(Clone, Copy, Debug)]
pub(super) enum Op {
    Int { dst: u16, v: i64 },
    Lit { dst: u16, k: u32 },
    /// A local's value (a copy, as the walker reads one) or a temporary's (moved).
    Get { dst: u16, src: u16 },
    Move { dst: u16, src: u16 },
    EnvGet { dst: u16, hops: u16, index: u16, site: u32 },
    BuiltinGet { dst: u16, index: u16 },
    /// A builtin called with positional arguments, in the registers after `dst`.
    CallBuiltin { dst: u16, index: u16, argc: u16, site: u32 },
    NameGet { dst: u16, site: u32 },
    Bin { op: BinOp, dst: u16, a: u16, b: u16, site: u32 },
    BinI { op: BinOp, dst: u16, a: u16, imm: i32, site: u32 },
    Neg { dst: u16, a: u16, site: u32 },
    Not { dst: u16, a: u16 },
    Jump { to: u32 },
    /// Jump unless the temporary `c` is truthy; `c` is dropped.
    JumpIfNot { c: u16, to: u32 },
    /// Jump unless `a op b` holds, the operands read as `Bin` reads them.
    JumpCmp { op: BinOp, a: u16, b: u16, to: u32, site: u32 },
    JumpCmpI { op: BinOp, a: u16, imm: i32, to: u32, site: u32 },
    /// `&&`, `||`, `??`: jump keeping `c` as the result when it decides.
    JumpIfFalsy { c: u16, to: u32 },
    JumpIfTruthy { c: u16, to: u32 },
    JumpIfNotNull { c: u16, to: u32 },
    /// A `?.` that met null: jump, the null kept as the chain's value (5.5).
    JumpIfNull { c: u16, to: u32 },
    /// `x == null` in a condition: to `to` when `c`'s being null is `when`; a temporary is let go of.
    JumpNull { c: u16, when: bool, to: u32 },
    /// `dst.name`, the step at `site` (a `Member`): the object in `dst` replaced by the value.
    Member { dst: u16, site: u32 },
    /// `dst[k]` (an `Index` at `site`).
    Index { dst: u16, k: u16, site: u32 },
    /// `dst[lo:hi]` (a `Slice` at `site`); `NONE` for a bound not given.
    Slice { dst: u16, lo: u16, hi: u16, site: u32 },
    /// `o.name(…)` (a `Call` at `site`): `o` settled, the method found, before the arguments.
    PrepMethod { o: u16, plain: bool, field: bool, site: u32 },
    /// The arguments in `o + 1 ..`, `npos` positional then named: the call, its value in `o`.
    CallMethod { o: u16, argc: u16, npos: u16, plain: bool, site: u32 },
    /// After `PrepMethod` with `field` and the arguments (from `o` + 2 on): on to the `Call` after this op
    /// when the function in `o` + 1 runs in a window; else the call as `CallMethod` makes it, and to `to`.
    CallField { o: u16, argc: u16, to: u32, site: u32 },
    /// A list of the `n` values from `first` on, moved.
    MakeList { dst: u16, first: u16, n: u16 },
    /// A dict of a literal's constant keys (`Code::shapes`), its values in the registers from `first` on.
    MakeDictK { dst: u16, first: u16, shape: u32 },
    /// A dict literal's map begins (`Vm.dicts`).
    NewDict { cap: u16 },
    /// A computed key in `r` must be a str (`site`: the key expression).
    DictKey { r: u16, site: u32 },
    /// `src` under the constant key `k`, or under the str in register `r`.
    DictPutK { k: u32, src: u16 },
    DictPutR { r: u16, src: u16 },
    MakeDict { dst: u16 },
    /// An f-string's text begins (`Vm.strings`), grows by a constant or a part's value (`fixed`:
    /// its `:.Nf`, `NONE` without), and ends in `dst`.
    FStrNew,
    FStrLit { k: u32 },
    FStrPart { src: u16, fixed: u16, site: u32 },
    FStrEnd { dst: u16 },
    /// A call whose arguments are gathered as the walker's `args` gathers them (named, spread,
    /// or not exactly a closure's parameters): the callee in `f` checked, the gathering begun
    /// (`Vm.args`, with a settled import's target, as `direct_call` holds it).
    PrepArgs { f: u16, site: u32 },
    /// A call with named arguments (no spread): the callee in `f` checked and prepared as
    /// `direct_call` does before evaluating them (a settled import's target held).
    PrepNamed { f: u16, site: u32 },
    /// Its `argc` arguments in `f + 1 ..`, `npos` positional then named: `direct_call_named`'s
    /// path when it applies (the arguments straight into their parameters), else `call_value`.
    CallNamed { dst: u16, f: u16, argc: u16, npos: u16, site: u32 },
    /// A method call's gathering begun.
    NewArgs,
    ArgPos { src: u16 },
    ArgNamed { k: u32, src: u16 },
    /// `...src`: a list's items as positional arguments (`site`: the spread expression).
    ArgSpread { src: u16, site: u32 },
    /// The call with the gathered arguments, its value in `dst`.
    CallArgs { dst: u16, f: u16, site: u32 },
    CallMethodArgs { o: u16, site: u32 },
    /// `for … in src` (the `For` at `site`): its iteration begins (`Vm.iters`).
    IterStart { src: u16, site: u32 },
    /// Unless `r` is the builtin `range`, jump to `to` (`for i in range(…)` counts without a list).
    IsRange { r: u16, to: u32 },
    /// `range`'s `n` arguments from `first` on (the call at `site`): its counting begins.
    IterRange { first: u16, n: u16, site: u32 },
    /// The next item into `a` (and `a + 1` for a second variable), the loop's own copies of
    /// them into `keep ..` when the walker keeps some (5.8), and into `keep + 2` what the walker's
    /// loop holds through the iteration besides (a dict entry's value, a worker's pair, with one
    /// variable); none left: jump to `to`.
    IterNext { a: u16, keep: u16, two: bool, to: u32, site: u32 },
    /// The loop's iteration let go of.
    IterEnd,
    /// `stop_if_interrupted` (6.5), where `exec_try` calls it.
    StopIfInterrupted,
    /// The error in `r`, pending through a `finally`, on its way again (`site`: what is live
    /// outside the `try`).
    Rethrow { r: u16, site: u32 },
    /// A copy of `src` (a caught error, for the catch's name).
    Dup { dst: u16, src: u16 },
    /// `o.name = v` (the `Assign` at `site`; `v` in `o + 1`).
    SetMember { o: u16, site: u32 },
    /// `o[k] = v` (`k`, `v` in `o + 1`, `o + 2`).
    SetIndex { o: u16, site: u32 },
    /// `o.name op= …`: the old value into `o + 1`, before the right side.
    MemberOld { o: u16, site: u32 },
    /// `o.name op= rhs` (`old`, `rhs` in `o + 1`, `o + 2`).
    CompoundMember { o: u16, site: u32 },
    /// `o[k] op= …`: the old value into `o + 2`.
    IndexOld { o: u16, site: u32 },
    /// `o[k] op= rhs` (`k`, `old`, `rhs` in `o + 1 ..`).
    CompoundIndex { o: u16, site: u32 },
    /// An assignment to a constant: its value goes, then the error (the name at `site`).
    ConstSet { src: u16, site: u32 },
    /// `name op= imm` on an outer int, in place as the walker's fast path does; else the whole
    /// statement as the walker runs it (`walker_stmt`).
    CompoundEnvI { op: BinOp, hops: u16, index: u16, imm: i32, site: u32 },
    /// `name op= x` on an outer name, `x` a name: the walker's fast path (an int update in place,
    /// `x` read as an int: a register `rhs`, or the outer slot at `rh`, `ri`), else, `x` having
    /// nothing to evaluate, `compound_slot`'s way (`CompoundOld`, `CompoundStore`) in one op.
    CompoundEnvR { op: BinOp, hops: u16, index: u16, rhs: u16, site: u32 },
    CompoundEnvN { op: BinOp, hops: u16, index: u16, rh: u16, ri: u16, site: u32 },
    /// `name op= …` on an outer name (the `Assign` at `site`): its old value into `dst` as
    /// `compound_slot` reads it (an int in place, else a copy, else by name), before the right side.
    CompoundOld { dst: u16, hops: u16, index: u16, site: u32 },
    /// Then the store (`old`, the right side in `old + 1`): ints in place, else `compound`.
    CompoundStore { old: u16, hops: u16, index: u16, site: u32 },
    /// A statement the walker runs (a rare assignment by name), the window's scopes lent to it as
    /// frames.
    WalkerStmt { site: u32 },
    Clear { r: u16 },
    /// A local declared (`let`, `const`): the temporary `src` moved in.
    Declare { r: u16, src: u16 },
    /// A declared local assigned: the old value goes once the new one is in.
    Set { r: u16, src: u16 },
    EnvSet { hops: u16, index: u16, src: u16, site: u32 },
    NameSet { src: u16, site: u32 },
    /// `r op= rhs` on a declared local (5.3): ints in place, a string grown in place, else
    /// `old op rhs`.
    Compound { op: BinOp, r: u16, rhs: u16, site: u32 },
    /// `r op= imm`, as `Compound` with an int literal.
    CompoundI { op: BinOp, r: u16, imm: i32, site: u32 },
    Enter { scope: u16 },
    Leave { scope: u16 },
    /// A call's callee is in `f`: how it will be called is decided now, before its arguments
    /// (5.7: a direct call makes its frame first).
    Prep { f: u16, argc: u16, site: u32 },
    /// `EnvGet` into `f` (at `site`), then `Prep` (at `site + 1`): a call of an outer name.
    PrepEnv { f: u16, hops: u16, index: u16, argc: u16, site: u32 },
    /// The arguments are in `f + 1 ..`: the call, its result in `dst` (which may be `f`).
    Call { dst: u16, f: u16, argc: u16, site: u32 },
    Ret { src: u16 },
    RetNull,
    /// Framed code's `Ret`, or `RetNull` (`src` is `NONE`).
    RetFramed { src: u16 },
    /// A loop region's `return` (`src`'s value, or null for `NONE`), as `Flow::Return`.
    ReturnOut { src: u16 },
    Throw { src: u16, site: u32 },
    /// `a..b`'s bounds: both ints, else the walker's TypeError (at `site`'s span for `a`,
    /// `site + 1`'s for `b`).
    RangeCheck { lo: u16, hi: u16, site: u32 },
    /// Unless `i < end`, jump to `to`.
    LoopLt { i: u16, end: u16, to: u32 },
    DeclareInt { r: u16, from: u16 },
    Inc { r: u16 },
    /// What only code with a frame of its own does, out of the dispatch loop (`frame_op`): a
    /// `let` (`what` 0) or `const` (1) of framed code's own scope declared in the frame, from
    /// register `b` into slot `a` (`declare_at`). A closure (2 and more), of the `func` at site `b`,
    /// into register `a`: over `captured`, with `what - 2` scopes' stand-ins between (`stand_ins`).
    Frame { what: u8, a: u16, b: u32 },
}

// An op stays two words: the dispatch loop reads one per step.
const _: () = assert!(std::mem::size_of::<Op>() == 16);

/// A register operand that isn't there (a slice bound, an f-string part's format).
pub(super) const NONE: u16 = u16::MAX;

/// How a prepared call goes (5.7's paths).
pub(super) enum PrepKind {
    /// A compiled closure given exactly its positional arguments: a window.
    Window,
    /// A walker closure given exactly its positional arguments: its frame, made now.
    Frame(Env),
    /// Anything else: `call_value`.
    Generic,
}

/// A prepared call: its kind, then the target of a waiting `import` the walker holds while
/// calling it (dropped after the frame, as the walker drops them).
pub(super) struct Prep {
    kind: PrepKind,
    target: Option<Value>,
}

/// A call's arguments gathered as the walker's `args` gathers them (5.7): an error drops the
/// named ones first, then the positional ones (the fields' order), then the settled import's
/// target `direct_call` held.
#[derive(Default)]
struct ArgBuf {
    named: crate::runtime::call::Named,
    pos: Vec<Value>,
    target: Option<Value>,
}

/// Where an error went: out of this code, or to a handler here (5.8).
enum Unwound {
    Out(Flow),
    Caught(u32),
}

/// Where an error went from the dispatch loop: out of it, or to a handler in the activation
/// that caught it.
pub(super) enum Thrown {
    Out(Flow),
    Caught { code: *const Code, base: usize, pc: usize, captured: *const Env },
}

/// A `for` loop's iteration (5.8): what is left of its snapshot, dropped first, then the
/// iterable, as the walker's loop drops its iterator and then the value it matched on.
#[repr(C)]
pub(super) struct IterState {
    items: Items,
    it: Iter,
    value: Value,
}

impl IterState {
    fn new(it: Iter, value: Value) -> IterState {
        IterState { items: Items::of(Vec::new(), false), it, value }
    }
}

/// What is left of a list's or a dict's snapshot, which machine code takes from too (stencils.c
/// `Items`): the values from `at` to `end`; empty for any other iteration.
#[repr(C)]
struct Items {
    at: *mut Value,
    end: *mut Value,
    /// The next item's index.
    i: i64,
    /// A dict's: a key, then its value.
    pairs: u64,
    /// Their memory: its length is 0.
    room: Vec<Value>,
}

const _: () = {
    use std::mem::offset_of;
    assert!(offset_of!(IterState, items) == 0 && offset_of!(Items, at) == 0 && offset_of!(Items, end) == 8 && offset_of!(Items, i) == 16 && offset_of!(Items, pairs) == 24);
};

impl Items {
    fn of(mut room: Vec<Value>, pairs: bool) -> Items {
        let (at, n) = (room.as_mut_ptr(), room.len());
        // SAFETY: the vector's own values; with its length 0 they are this one's to drop.
        unsafe {
            room.set_len(0);
            Items { at, end: at.add(n), i: 0, pairs: u64::from(pairs), room }
        }
    }

    #[inline(always)]
    fn next(&mut self) -> Option<Value> {
        if self.at == self.end {
            return None;
        }
        // SAFETY: a value not taken yet, taken once.
        unsafe {
            let v = self.at.read();
            self.at = self.at.add(1);
            Some(v)
        }
    }
}

impl Drop for Items {
    fn drop(&mut self) {
        while let Some(v) = self.next() {
            drop(v);
        }
        debug_assert!(self.room.is_empty());
    }
}

enum Iter {
    /// The state's `items`.
    Items,
    /// `range(…)`: `count` values from `x` by `step`.
    Range { x: i128, step: i128, i: u64, count: u64 },
    /// The iterable's text from byte `at`, the `i`th character next.
    Str { at: usize, i: i64 },
    Bytes { i: usize },
    /// A worker's iterator (11.4): its current batch, then more until `done`.
    Handle { batch: std::vec::IntoIter<Value>, it: Rc<crate::engines::handles::HandleRef>, mapping: bool, done: bool, index: i64 },
}

/// A compiled call made from compiled code, in progress: where its caller resumes, and the
/// callee value the walker would hold until the call ends (it owns the callee's code and frame
/// chain, which `code` and `captured` point into while it runs). It is the call's record too
/// (5.8): its callee names it, its call op's site is where it was called from.
struct Activation {
    code: *const Code,
    base: usize,
    pc: u32,
    /// How many `CallRecord`s were below it when it began: where it goes among them in a trace.
    calls_at: u32,
    captured: *const Env,
    /// The caller's register holding the callee until the call ends, and the one its result goes to.
    f: u16,
    dst: u16,
    site: u32,
}

// Machine code reads and writes activations by these offsets (stencils.c `Act`).
const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(offset_of!(Activation, code) == 0 && offset_of!(Activation, base) == 8 && offset_of!(Activation, captured) == 16);
    assert!(offset_of!(Activation, pc) == 24 && offset_of!(Activation, calls_at) == 28 && offset_of!(Activation, site) == 32);
    assert!(offset_of!(Activation, f) == 36 && offset_of!(Activation, dst) == 38 && size_of::<Activation>() == 40);
};

/// Whether the activations' vector and the loops' have the layout of the others machine code reads.
pub(super) fn frames_vec_is(vec: crate::runtime::jit::VecWords) -> bool {
    let a = || Activation { code: std::ptr::null(), base: 0, pc: 0, calls_at: 0, captured: std::ptr::null(), f: 0, dst: 0, site: 0 };
    let mut v = Vec::with_capacity(7);
    v.extend([a(), a()]);
    let mut iters = Vec::with_capacity(7);
    iters.extend([IterState::new(Iter::Items, Value::Null), IterState::new(Iter::Items, Value::Null)]);
    crate::runtime::jit::vec_words(&v) == Some(vec) && crate::runtime::jit::vec_words(&iters) == Some(vec)
}

/// The words of the VM's state machine code reads and writes in place (5.13).
pub(super) fn words(vec: crate::runtime::jit::VecWords) -> crate::runtime::jit::VmWords {
    use std::mem::offset_of;
    crate::runtime::jit::VmWords {
        top: offset_of!(Vm, top),
        regs_len: offset_of!(Vm, regs) + vec.len,
        frames: offset_of!(Vm, frames) + vec.ptr,
        frames_len: offset_of!(Vm, frames) + vec.len,
        iters: offset_of!(Vm, iters) + vec.ptr,
        iters_len: offset_of!(Vm, iters) + vec.len,
    }
}

/// What an op came to (`machine_op`): the next op, a jump, an error at a site (to go where the
/// loop's `fail!` sends it), or the run left (a region's `return`); the flow of the last two is
/// given apart, so this stays two words.
pub(super) enum OpEnd {
    Next,
    Jump(u32),
    Fail(u32),
    Out,
}

/// What a call from machine code came to (`machine_call`).
pub(super) enum Called {
    /// A compiled callee's activation, pushed: its machine code goes on.
    Machine(Resume),
    /// The same for a callee without machine code: the VM runs it.
    Vm(Resume),
    /// A call `Prep` prepared (a builtin, a worker's function…): nothing done yet.
    Prepared,
    /// Too deep: nothing done, the VM raises it.
    No,
}

/// Where machine code goes on (5.13): a code, its window, its frame chain, the op.
#[derive(Clone, Copy)]
pub(super) struct Resume {
    pub code: *const Code,
    pub base: usize,
    pub captured: *const Env,
    pub pc: usize,
}

/// What an op does (5.12), for every op but the jump, the calls and the returns, which move the
/// dispatch loop's own state (the caller's own arms, first in the same `match`): one text,
/// expanded in `vm_loop` and in `machine_op` (machine code's way to the VM's own code for an op,
/// 5.13), each defining `next!`, `jump!`, `out!`, `fail!` and `check!` (`prep_op!` is below). In
/// `vm_loop` they are its `continue`s and `return`s and its own arms join the match, so the loop
/// compiles as when the arms were written in it (an op returning what it came to cost every op of
/// the loop about 14 instructions, and a second `match` around this one 2 to 6, measured).
macro_rules! op_arms {
    ($s:ident, $op:expr, $code:ident, $base:ident, $captured:ident, { $($own:tt)* }) => {
        match $op {
            $($own)*
            Op::Int { dst, v } => $s.put($base + dst as usize, Value::Int(v)),
            Op::Lit { dst, k } => {
                let v = $code.consts[k as usize].clone();
                $s.put($base + dst as usize, v);
            }
            Op::Get { dst, src } => {
                let v = $s.get($code, $base, src);
                $s.put($base + dst as usize, v);
            }
            Op::Move { dst, src } => {
                let v = $s.take_reg($base + src as usize);
                *$s.reg($base + dst as usize) = v;
            }
            Op::EnvGet { dst, hops, index, site } => {
                if !$s.env_get($captured, hops, index, $base + dst as usize) {
                    let v = check!(site, $s.name_get($code, $base, site, $captured));
                    $s.put($base + dst as usize, v);
                }
            }
            Op::BuiltinGet { dst, index } => {
                let v = env::read(&$s.builtins, 0, index as u32).expect("a builtin");
                $s.put($base + dst as usize, v);
            }
            Op::CallBuiltin { dst, index, argc, site } => check!(site, $s.call_builtin($code, $base + dst as usize, index, argc, site)),
            Op::NameGet { dst, site } => {
                let v = check!(site, $s.name_get($code, $base, site, $captured));
                $s.put($base + dst as usize, v);
            }
            Op::Bin { op, dst, a, b, site } => {
                if let (Some(p), Some(q)) = ($s.peek_reg_int($base, a), $s.peek_reg_int($base, b)) {
                    if let Some(v) = int_op(op, p, q) {
                        if a >= $code.nlocals {
                            $s.forget_reg($base + a as usize);
                        }
                        if b >= $code.nlocals {
                            $s.forget_reg($base + b as usize);
                        }
                        $s.put($base + dst as usize, v);
                        next!();
                    }
                }
                let x = $s.get($code, $base, a);
                let y = $s.get($code, $base, b);
                let v = check!(site, $s.bin_slow($code, site, op, x, y));
                $s.put($base + dst as usize, v);
            }
            Op::BinI { op, dst, a, imm, site } => {
                if let Some(p) = $s.peek_reg_int($base, a) {
                    if let Some(v) = int_op(op, p, imm as i64) {
                        if a >= $code.nlocals {
                            $s.forget_reg($base + a as usize);
                        }
                        $s.put($base + dst as usize, v);
                        next!();
                    }
                }
                let x = $s.get($code, $base, a);
                let v = check!(site, $s.bin_slow($code, site, op, x, Value::Int(imm as i64)));
                $s.put($base + dst as usize, v);
            }
            Op::Neg { dst, a, site } => {
                let x = $s.get($code, $base, a);
                let r = ops::neg(&x);
                // The operand goes now, before an error leaves any scope (the walker's `?`).
                drop(x);
                let v = check!(site, $s.at(r, $code.sites[site as usize].span));
                $s.put($base + dst as usize, v);
            }
            Op::Not { dst, a } => {
                let x = $s.get($code, $base, a);
                $s.put($base + dst as usize, Value::Bool(!x.truthy()));
            }
            Op::JumpIfNot { c, to } => {
                let v = $s.take_reg($base + c as usize).expect("a condition");
                let yes = match v {
                    Value::Bool(b) => b,
                    other => other.truthy(),
                };
                if !yes {
                    jump!(to);
                }
            }
            Op::JumpCmp { op, a, b, to, site } => {
                let yes = match ($s.peek_reg_int($base, a), $s.peek_reg_int($base, b)) {
                    (Some(p), Some(q)) => {
                        if a >= $code.nlocals {
                            $s.forget_reg($base + a as usize);
                        }
                        if b >= $code.nlocals {
                            $s.forget_reg($base + b as usize);
                        }
                        int_cmp(op, p, q)
                    }
                    _ => {
                        let x = $s.get($code, $base, a);
                        let y = $s.get($code, $base, b);
                        match check!(site, $s.bin_slow($code, site, op, x, y)) {
                            Value::Bool(b) => b,
                            other => other.truthy(),
                        }
                    }
                };
                if !yes {
                    jump!(to);
                }
            }
            Op::JumpCmpI { op, a, imm, to, site } => {
                let yes = match $s.peek_reg_int($base, a) {
                    Some(p) => {
                        if a >= $code.nlocals {
                            $s.forget_reg($base + a as usize);
                        }
                        int_cmp(op, p, imm as i64)
                    }
                    None => {
                        let x = $s.get($code, $base, a);
                        match check!(site, $s.bin_slow($code, site, op, x, Value::Int(imm as i64))) {
                            Value::Bool(b) => b,
                            other => other.truthy(),
                        }
                    }
                };
                if !yes {
                    jump!(to);
                }
            }
            Op::JumpIfFalsy { c, to } => {
                if !$s.reg($base + c as usize).as_ref().expect("a value").truthy() {
                    jump!(to);
                }
            }
            Op::JumpIfTruthy { c, to } => {
                if $s.reg($base + c as usize).as_ref().expect("a value").truthy() {
                    jump!(to);
                }
            }
            Op::JumpNull { c, when, to } => {
                let null = matches!($s.reg($base + c as usize), Some(Value::Null));
                if c >= $code.nlocals {
                    drop($s.reg($base + c as usize).take());
                }
                if null == when {
                    jump!(to);
                }
            }
            Op::JumpIfNull { c, to } => {
                if matches!($s.reg($base + c as usize), Some(Value::Null)) {
                    jump!(to);
                }
            }
            Op::Member { dst, site } => {
                let ExprKind::Member { name, .. } = &$code.sites[site as usize].node.expr().kind else { unreachable!("a member's site") };
                let o = $s.take_reg($base + dst as usize).expect("an object");
                let v = check!(site, $s.member_step(o, name));
                $s.put($base + dst as usize, v);
            }
            Op::Index { dst, k, site } => {
                // `xs[i]` in range and `d[k]` present, the commonest reads: the item cloned
                // straight into the register, the object and key left as they are and dropped
                // after (9.2); anything else is `index_step`, with its errors.
                if $s.index_fast($base, dst, k) {
                    next!();
                }
                let ExprKind::Index { obj, bracket, .. } = &$code.sites[site as usize].node.expr().kind else { unreachable!("an index's site") };
                let kv = $s.take_reg($base + k as usize).expect("a key");
                let o = $s.take_reg($base + dst as usize).expect("an object");
                let v = check!(site, $s.index_step(obj, *bracket, o, kv));
                $s.put($base + dst as usize, v);
            }
            Op::Slice { dst, lo, hi, site } => {
                let ExprKind::Slice { bracket, .. } = &$code.sites[site as usize].node.expr().kind else { unreachable!("a slice's site") };
                let h = if hi == NONE { None } else { $s.take_reg($base + hi as usize) };
                let l = if lo == NONE { None } else { $s.take_reg($base + lo as usize) };
                let o = $s.take_reg($base + dst as usize).expect("an object");
                let v = check!(site, $s.slice_step(*bracket, o, l, h));
                $s.put($base + dst as usize, v);
            }
            Op::PrepMethod { o, plain, field, site } => {
                let e = $code.sites[site as usize].node.expr();
                let ExprKind::Call { callee, .. } = &e.kind else { unreachable!("a call's site") };
                let ExprKind::Member { obj, name, .. } = &callee.kind else { unreachable!("a method call") };
                if field && $s.field_callee($base + o as usize, name) || $s.prep_method_fast($base + o as usize, name, plain) {
                    next!();
                }
                // Not a function (an import waiting, a proxy): nothing to settle or follow,
                // so the object stays in its register.
                let held = $s.vm.regs[$base + o as usize].as_ref().expect("an object");
                if !matches!(held, Value::Func(_)) {
                    let known = methods::no_target(held, plain);
                    let target = $s.method_target_step(held, obj, name);
                    let target = check!(site, target);
                    if !known {
                        $s.vm.methods.push(target);
                    }
                    next!();
                }
                let ov = $s.take_reg($base + o as usize).expect("an object");
                let ov = check!(site, $s.settled(ov, name.span));
                // An imported class's own method: the object is the receiver (13.4).
                let ov = match $s.members_of(&ov, name.span) {
                    Ok(m) => m.unwrap_or(ov),
                    // The object goes before the error leaves any scope (the walker's `?`).
                    Err(flow) => {
                        drop(ov);
                        fail!(site, flow)
                    }
                };
                let target = $s.method_target_step(&ov, obj, name);
                // What it stands for may be a value whose method `CallMethod` looks for itself.
                let known = methods::no_target(&ov, plain);
                $s.put($base + o as usize, ov);
                let target = check!(site, target);
                if !known {
                    $s.vm.methods.push(target);
                }
            }
            Op::CallField { o, argc, to, site } => {
                let f = $base + o as usize + 1;
                if $s.field_window(f, argc).is_some() {
                    next!();
                }
                let ExprKind::Call { callee, .. } = &$code.sites[site as usize].node.expr().kind else { unreachable!("a call's site") };
                let ExprKind::Member { name, .. } = &callee.kind else { unreachable!("a method call") };
                let target = match $s.take_reg(f) {
                    Some(f) => super::MethodTarget::Func(f),
                    None => $s.vm.methods.pop().expect("a method"),
                };
                let pos: Vec<Value> = (0..argc as usize).map(|i| $s.take_reg(f + 1 + i).expect("an argument")).collect();
                let ov = $s.take_reg(f - 1).expect("an object");
                let r = $s.call_method(&ov, name, target, pos, Vec::new());
                // As `CallMethod`.
                drop(ov);
                let v = check!(site, r);
                $s.put(f - 1, v);
                jump!(to);
            }
            Op::CallMethod { o, argc, npos, plain, site } => {
                let e = $code.sites[site as usize].node.expr();
                let ExprKind::Call { callee, args, .. } = &e.kind else { unreachable!("a call's site") };
                let ExprKind::Member { name, .. } = &callee.kind else { unreachable!("a method call") };
                let first = $base + o as usize + 1;
                if argc == npos {
                    if $s.call_method_fast(first, npos, name, plain) {
                        next!();
                    }
                    if let Some(r) = $s.call_table_method(first, npos, name, plain) {
                        let v = check!(site, r);
                        $s.put($base + o as usize, v);
                        next!();
                    }
                }
                let target = $s.take_target($base + o as usize, name, plain);
                let pos: Vec<Value> = (0..npos as usize).map(|i| $s.take_reg(first + i).expect("an argument")).collect();
                let mut named: crate::runtime::call::Named = Vec::with_capacity((argc - npos) as usize);
                for (i, a) in args[npos as usize..].iter().enumerate() {
                    let Arg::Named(n, _) = a else { unreachable!("named after positional") };
                    let v = $s.take_reg(first + npos as usize + i).expect("an argument");
                    named.push((n.text.clone(), v));
                }
                let ov = $s.take_reg($base + o as usize).expect("an object");
                let r = $s.call_method(&ov, name, target, pos, named);
                // The object goes after the call, as the walker's local did.
                drop(ov);
                let v = check!(site, r);
                $s.put($base + o as usize, v);
            }
            Op::MakeList { dst, first, n } => {
                let items: Vec<Value> = (0..n as usize).map(|i| $s.take_reg($base + first as usize + i).expect("an item")).collect();
                $s.put($base + dst as usize, Value::list(items));
            }
            Op::MakeDictK { dst, first, shape } => {
                let keys = &$code.shapes[shape as usize];
                let map = keys.dict((0..keys.len()).map(|i| $s.take_reg($base + first as usize + i).expect("a value")));
                $s.put($base + dst as usize, Value::dict(map));
            }
            Op::NewDict { cap } => $s.vm.dicts.push(crate::runtime::value::DictMap::with_capacity(cap as usize)),
            Op::DictKey { r, site } => {
                let reg = $s.reg($base + r as usize).as_ref().expect("a key");
                if !matches!(reg, Value::Str(_)) {
                    let msg = format!("dict keys must be str, got {}", reg.type_name());
                    let flow = $s.fail_at::<()>("TypeError", msg, $code.sites[site as usize].span).unwrap_err();
                    fail!(site, flow)
                }
            }
            Op::DictPutK { k, src } => {
                let v = $s.take_reg($base + src as usize).expect("a value");
                let key = $code.keys[k as usize].clone();
                drop($s.vm.dicts.last_mut().expect("a dict").insert(key, v));
            }
            Op::DictPutR { r, src } => {
                let v = $s.take_reg($base + src as usize).expect("a value");
                let Some(Value::Str(s)) = $s.take_reg($base + r as usize) else { unreachable!("a checked key") };
                let old = $s.vm.dicts.last_mut().expect("a dict").insert(Rc::from(&s), v);
                drop(old);
            }
            Op::MakeDict { dst } => {
                let map = $s.vm.dicts.pop().expect("a dict");
                $s.put($base + dst as usize, Value::dict(map));
            }
            Op::PrepArgs { f, site } => {
                let fv = $s.reg_ref($base + f as usize).as_ref().expect("a callee");
                if !matches!(fv, Value::Func(_) | Value::Handle(_)) {
                    let callee = match &$code.sites[site as usize].node.expr().kind {
                        ExprKind::Call { callee, .. } => &**callee,
                        _ => unreachable!("a call's site"),
                    };
                    if let Some(flow) = $s.hidden_builtin(callee, fv) {
                        fail!(site, flow);
                    }
                }
                let target = match fv {
                    Value::Func(c) => match &**c {
                        Callable::Waiting { resolved, .. } => resolved.get().cloned(),
                        _ => None,
                    },
                    _ => None,
                };
                $s.vm.args.push(ArgBuf { target, ..ArgBuf::default() });
            }
            Op::NewArgs => $s.vm.args.push(ArgBuf::default()),
            Op::PrepNamed { f, site } => {
                let fv = $s.reg_ref($base + f as usize).as_ref().expect("a callee");
                if !matches!(fv, Value::Func(_) | Value::Handle(_)) {
                    let callee = match &$code.sites[site as usize].node.expr().kind {
                        ExprKind::Call { callee, .. } => &**callee,
                        _ => unreachable!("a call's site"),
                    };
                    if let Some(flow) = $s.hidden_builtin(callee, fv) {
                        fail!(site, flow);
                    }
                }
                let p = prep_named(fv, args_at(&$code, site));
                $s.vm.preps.extend(p);
            }
            Op::CallNamed { dst, f, argc, npos, site } => {
                let v = check!(site, $s.call_named(&$code, $base + f as usize, argc, npos, site));
                $s.put($base + dst as usize, v);
            }
            Op::ArgPos { src } => {
                let v = $s.take_reg($base + src as usize).expect("an argument");
                $s.vm.args.last_mut().expect("a call").pos.push(v);
            }
            Op::ArgNamed { k, src } => {
                let v = $s.take_reg($base + src as usize).expect("an argument");
                $s.vm.args.last_mut().expect("a call").named.push(($code.keys[k as usize].clone(), v));
            }
            Op::ArgSpread { src, site } => match $s.take_reg($base + src as usize).expect("an argument") {
                Value::List(l) => {
                    let items = l.borrow();
                    $s.vm.args.last_mut().expect("a call").pos.extend(items.iter().cloned());
                }
                other => {
                    let span = $code.sites[site as usize].span;
                    let flow = $s.fail_at::<()>("TypeError", format!("spread argument must be a list, got {}", other.type_name()), span).unwrap_err();
                    // JavaScript's `f(...opts)` for named arguments.
                    if let (Value::Dict(_), Flow::Error(e)) = (&other, &flow) {
                        let _ = e.hint.set(crate::syntax::lexer::KWARGS_HINT.into());
                    }
                    drop(other);
                    fail!(site, flow)
                }
            },
            Op::CallArgs { dst, f, site } => {
                let args = args_at(&$code, site);
                let buf = $s.vm.args.pop().expect("a call");
                let fv = $s.reg($base + f as usize).take().expect("a callee");
                let r = $s.call_gathered(&fv, buf.target.as_ref(), buf.pos, buf.named, args, $code.sites[site as usize].span);
                // The target, then the callee, as `direct_call` and `call_name` let go of them.
                drop(buf.target);
                drop(fv);
                let v = check!(site, r);
                $s.put($base + dst as usize, v);
            }
            Op::CallMethodArgs { o, site } => {
                let e = $code.sites[site as usize].node.expr();
                let ExprKind::Call { callee, .. } = &e.kind else { unreachable!("a call's site") };
                let ExprKind::Member { name, .. } = &callee.kind else { unreachable!("a method call") };
                let buf = $s.vm.args.pop().expect("a call");
                let target = $s.take_target($base + o as usize, name, false);
                let ov = $s.take_reg($base + o as usize).expect("an object");
                let r = $s.call_method(&ov, name, target, buf.pos, buf.named);
                drop(ov);
                let v = check!(site, r);
                $s.put($base + o as usize, v);
            }
            Op::IterStart { src, site } => {
                let StmtKind::For { first, second, iter: ForIter::Value(e), .. } = &$code.sites[site as usize].node.stmt().kind else { unreachable!("a for's site") };
                let v = $s.take_reg($base + src as usize).expect("an iterable");
                let st = check!(site, $s.iter_start(v, e, first, second.as_ref()));
                $s.vm.iters.push(st);
            }
            Op::IsRange { r, to } => {
                let is = matches!($s.reg($base + r as usize), Some(Value::Func(c)) if matches!(&**c, Callable::Builtin(def) if def.name == "range"));
                if !is {
                    jump!(to);
                }
            }
            Op::IterRange { first, n, site } => {
                let args: Vec<Value> = (0..n as usize).map(|i| $s.take_reg($base + first as usize + i).expect("an argument")).collect();
                let r = crate::runtime::builtins::range_bounds(&args);
                let r = $s.at(r, $code.sites[site as usize].span);
                drop(args);
                let (start, step, count) = check!(site, r);
                $s.vm.iters.push(IterState::new(Iter::Range { x: start as i128, step: step as i128, i: 0, count }, Value::Null));
            }
            Op::IterNext { a, keep, two, to, site } => {
                match $s.iter_next_fast($base + a as usize, $base + keep as usize, two) {
                    Some(true) => next!(),
                    Some(false) => jump!(to),
                    None => {}
                }
                let StmtKind::For { iter: ForIter::Value(e), .. } = &$code.sites[site as usize].node.stmt().kind else { unreachable!("a for's site") };
                match check!(site, $s.iter_next(two, e.span)) {
                    None => jump!(to),
                    Some((x, y, kept, held)) => {
                        if let Some(h) = held {
                            $s.put($base + keep as usize + 2, h);
                        }
                        let scalar = |v: &Value| matches!(v, Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_));
                        if kept && !(scalar(&x) && y.as_ref().is_none_or(scalar)) {
                            // The loop's own copies, let go of after the iteration's scope.
                            $s.put($base + keep as usize, x.clone());
                            if let Some(y) = &y {
                                $s.put($base + keep as usize + 1, y.clone());
                            }
                        }
                        $s.put($base + a as usize, x);
                        if let Some(y) = y {
                            $s.put($base + a as usize + 1, y);
                        }
                    }
                }
            }
            Op::IterEnd => drop($s.vm.iters.pop()),
            Op::ReturnOut { src } => {
                let v = if src == NONE { Value::Null } else { $s.take_reg($base + src as usize).expect("a value") };
                out!(Flow::Return(v));
            }
            Op::StopIfInterrupted => crate::engines::process::stop_if_interrupted(),
            Op::Rethrow { r, site } => {
                let Some(Value::Error(e)) = $s.reg($base + r as usize).take() else { unreachable!("a pending error") };
                fail!(site, Flow::Error(e))
            }
            Op::SetMember { o, site } => {
                let StmtKind::Assign { target: crate::syntax::ast::Target::Member(_, name), .. } = &$code.sites[site as usize].node.stmt().kind else { unreachable!("an assignment's site") };
                let v = $s.take_reg($base + o as usize + 1).expect("a value");
                let ov = $s.take_reg($base + o as usize).expect("an object");
                check!(site, $s.set_member_step(ov, name, v));
            }
            Op::SetIndex { o, site } => {
                if $s.set_key_fast($base + o as usize) {
                    next!();
                }
                let StmtKind::Assign { target: crate::syntax::ast::Target::Index(_, _, bracket), .. } = &$code.sites[site as usize].node.stmt().kind else { unreachable!("an assignment's site") };
                let v = $s.take_reg($base + o as usize + 2).expect("a value");
                let k = $s.take_reg($base + o as usize + 1).expect("a key");
                let ov = $s.take_reg($base + o as usize).expect("an object");
                check!(site, $s.set_index_step(ov, k, v, *bracket));
            }
            Op::MemberOld { o, site } => {
                let StmtKind::Assign { target: crate::syntax::ast::Target::Member(_, name), .. } = &$code.sites[site as usize].node.stmt().kind else { unreachable!("an assignment's site") };
                let ov = $s.reg($base + o as usize).take().expect("an object");
                let r = $s.member(&ov, name);
                *$s.reg($base + o as usize) = Some(ov);
                let old = check!(site, $s.at(r, name.span));
                $s.put($base + o as usize + 1, old);
            }
            Op::CompoundMember { o, site } => {
                let StmtKind::Assign { target: crate::syntax::ast::Target::Member(_, name), op: Some((op, op_span)), .. } = &$code.sites[site as usize].node.stmt().kind else { unreachable!("an assignment's site") };
                let rhs = $s.take_reg($base + o as usize + 2).expect("a value");
                let old = $s.take_reg($base + o as usize + 1).expect("a value");
                let ov = $s.take_reg($base + o as usize).expect("an object");
                check!(site, $s.member_compound_step(ov, name, *op, *op_span, old, rhs));
            }
            Op::IndexOld { o, site } => {
                let StmtKind::Assign { target: crate::syntax::ast::Target::Index(_, _, bracket), .. } = &$code.sites[site as usize].node.stmt().kind else { unreachable!("an assignment's site") };
                let ov = $s.reg($base + o as usize).take().expect("an object");
                let k = $s.reg($base + o as usize + 1).take().expect("a key");
                let r = $s.index(&ov, &k, *bracket);
                *$s.reg($base + o as usize) = Some(ov);
                *$s.reg($base + o as usize + 1) = Some(k);
                let old = check!(site, $s.at(r, *bracket));
                $s.put($base + o as usize + 2, old);
            }
            Op::CompoundIndex { o, site } => {
                let StmtKind::Assign { target: crate::syntax::ast::Target::Index(_, _, bracket), op: Some((op, op_span)), .. } = &$code.sites[site as usize].node.stmt().kind else { unreachable!("an assignment's site") };
                let rhs = $s.take_reg($base + o as usize + 3).expect("a value");
                let old = $s.take_reg($base + o as usize + 2).expect("a value");
                let k = $s.take_reg($base + o as usize + 1).expect("a key");
                let ov = $s.take_reg($base + o as usize).expect("an object");
                check!(site, $s.index_compound_step(ov, k, *bracket, *op, *op_span, old, rhs));
            }
            Op::ConstSet { src, site } => {
                let n = $code.sites[site as usize].node.name();
                drop($s.take_reg($base + src as usize));
                let flow = $s.fail_at::<()>("TypeError", format!("cannot assign to constant '{}'", n.text), n.span).unwrap_err();
                fail!(site, flow)
            }
            Op::CompoundEnvI { op, hops, index, imm, site } => {
                let q = imm as i64;
                if !env::update_int($captured, hops as u32, index as u32, |p| int_fast(op, p, q)) {
                    check!(site, $s.walker_stmt($code, $base, site, $captured));
                }
            }
            Op::CompoundOld { dst, hops, index, site } => {
                let v = check!(site, $s.compound_old($code, $base, site, $captured, hops, index));
                $s.put($base + dst as usize, v);
            }
            Op::CompoundEnvR { op, hops, index, rhs, site } => {
                let done = match $s.peek_reg_int($base, rhs) {
                    Some(q) => env::update_int($captured, hops as u32, index as u32, |p| int_fast(op, p, q)),
                    None => false,
                };
                if !done {
                    let old = check!(site, $s.compound_old($code, $base, site, $captured, hops, index));
                    let x = copy($s.reg($base + rhs as usize).as_ref().expect("a declared local"));
                    check!(site, $s.compound_store($code, $base, site, $captured, (hops, index), old, x));
                }
            }
            Op::CompoundEnvN { op, hops, index, rh, ri, site } => {
                let done = match env::read_int($captured, rh as u32, ri as u32) {
                    Some(q) => env::update_int($captured, hops as u32, index as u32, |p| int_fast(op, p, q)),
                    None => false,
                };
                if !done {
                    let old = check!(site, $s.compound_old($code, $base, site, $captured, hops, index));
                    let x = match env::read($captured, rh as u32, ri as u32) {
                        Some(x) => x,
                        None => {
                            let StmtKind::Assign { value, .. } = &$code.sites[site as usize].node.stmt().kind else { unreachable!("an assignment's site") };
                            let ExprKind::Name(x, _) = &value.kind else { unreachable!("a name") };
                            match $s.name_lookup($code, $base, site, $captured, x, value.span, false) {
                                Ok(x) => x,
                                Err(flow) => {
                                    drop(old);
                                    fail!(site, flow)
                                }
                            }
                        }
                    };
                    check!(site, $s.compound_store($code, $base, site, $captured, (hops, index), old, x));
                }
            }
            Op::CompoundStore { old, hops, index, site } => {
                let rhs = $s.take_reg($base + old as usize + 1).expect("a value");
                let ov = $s.take_reg($base + old as usize).expect("a value");
                check!(site, $s.compound_store($code, $base, site, $captured, (hops, index), ov, rhs));
            }
            Op::WalkerStmt { site } => check!(site, $s.walker_stmt($code, $base, site, $captured)),
            Op::Dup { dst, src } => {
                let v = $s.reg($base + src as usize).as_ref().expect("a value").clone();
                $s.put($base + dst as usize, v);
            }
            Op::FStrNew => $s.vm.strings.push(String::new()),
            Op::FStrLit { k } => $s.vm.strings.last_mut().expect("an f-string").push_str(&$code.keys[k as usize]),
            Op::FStrPart { src, fixed, site } => {
                let v = $s.take_reg($base + src as usize).expect("a part");
                let mut s = std::mem::take($s.vm.strings.last_mut().expect("an f-string"));
                let fixed = (fixed != NONE).then_some(fixed as u8);
                let r = $s.fstring_part(&mut s, v, fixed, $code.sites[site as usize].span);
                *$s.vm.strings.last_mut().expect("an f-string") = s;
                check!(site, r);
            }
            Op::FStrEnd { dst } => {
                let s = $s.vm.strings.pop().expect("an f-string");
                $s.put($base + dst as usize, Value::Str(s.into()));
            }
            Op::JumpIfNotNull { c, to } => {
                if !matches!($s.reg($base + c as usize), Some(Value::Null)) {
                    jump!(to);
                }
            }
            Op::Clear { r } => drop($s.reg($base + r as usize).take()),
            Op::Declare { r, src } => {
                let v = $s.take_reg($base + src as usize);
                *$s.reg($base + r as usize) = v;
            }
            Op::Set { r, src } => {
                let v = $s.take_reg($base + src as usize).expect("a value");
                $s.put($base + r as usize, v);
            }
            Op::EnvSet { hops, index, src, site } => {
                let written = match $s.peek_reg_int($base, src) {
                    Some(n) => {
                        $s.forget_reg($base + src as usize);
                        env::write_int($captured, hops as u32, index as u32, n)
                    }
                    None => {
                        let v = $s.take_reg($base + src as usize).expect("a value");
                        env::write($captured, hops as u32, index as u32, v)
                    }
                };
                match written {
                    Ok(()) => {}
                    Err(env::WriteError::Const) => {
                        let n = $code.sites[site as usize].node.name();
                        fail!(site, $s.fail_at::<()>("TypeError", format!("cannot assign to constant '{}'", n.text), n.span).unwrap_err())
                    }
                    Err(env::WriteError::Empty(v)) => check!(site, $s.name_set($code, $base, site, $captured, v)),
                }
            }
            Op::Frame { what, a, b } => $s.frame_op($code, $base, what, a, b, $captured),
            Op::NameSet { src, site } => {
                let v = $s.take_reg($base + src as usize).expect("a value");
                check!(site, $s.name_set($code, $base, site, $captured, v));
            }
            Op::Compound { op, r, rhs, site } => {
                // Ints, the usual case, in place.
                if let (Some(p), Some(q)) = ($s.peek_reg_int($base, r), $s.peek_reg_int($base, rhs)) {
                    let fast = match op {
                        BinOp::Add => p.checked_add(q),
                        BinOp::Sub => p.checked_sub(q),
                        BinOp::Mul => p.checked_mul(q),
                        _ => None,
                    };
                    if let Some(n) = fast {
                        if rhs >= $code.nlocals {
                            $s.forget_reg($base + rhs as usize);
                        }
                        $s.put($base + r as usize, Value::Int(n));
                        next!();
                    }
                }
                if op == BinOp::Add && $s.append_reg($base + r as usize, $base + rhs as usize, rhs >= $code.nlocals) {
                    next!();
                }
                let rhs_value = $s.get($code, $base, rhs);
                check!(site, $s.compound_reg($code, $base, site, op, r, rhs_value));
            }
            Op::CompoundI { op, r, imm, site } => {
                if let Some(p) = $s.peek_reg_int($base, r) {
                    let fast = match op {
                        BinOp::Add => p.checked_add(imm as i64),
                        BinOp::Sub => p.checked_sub(imm as i64),
                        BinOp::Mul => p.checked_mul(imm as i64),
                        _ => None,
                    };
                    if let Some(n) = fast {
                        if let Some(Value::Int(x)) = $s.reg($base + r as usize) {
                            *x = n;
                        }
                        next!();
                    }
                }
                check!(site, $s.compound_reg($code, $base, site, op, r, Value::Int(imm as i64)));
            }
            Op::Enter { scope } => env::made($code.scopes[scope as usize].layout.len() + 1),
            Op::Leave { scope } => {
                let s = &$code.scopes[scope as usize];
                let lo = $base + s.first as usize;
                env::leave_registers(&mut $s.vm.regs[lo..lo + s.layout.len()]);
            }
            Op::Prep { f, argc, site } => prep_op!($s, $base, $code, f, argc, site),
            Op::PrepEnv { f, hops, index, argc, site } => {
                if !$s.env_get($captured, hops, index, $base + f as usize) {
                    let v = check!(site, $s.name_get($code, $base, site, $captured));
                    $s.put($base + f as usize, v);
                }
                prep_op!($s, $base, $code, f, argc, site + 1)
            }
            Op::Throw { src, site } => {
                let v = $s.take_reg($base + src as usize).expect("a value");
                let flow = $s.throw_value(v, $code.sites[site as usize].span);
                fail!(site, flow)
            }
            Op::RangeCheck { lo, hi, site } => {
                let (a, b) = ($s.peek_reg_int($base, lo), $s.peek_reg_int($base, hi));
                if a.is_none() || b.is_none() {
                    // `site` is the lower bound's, `site + 1` the upper's.
                    let (bad, span) = if a.is_some() { (hi, $code.sites[site as usize + 1].span) } else { (lo, $code.sites[site as usize].span) };
                    let ty = $s.reg($base + bad as usize).as_ref().expect("a bound").type_name();
                    let flow = $s.fail_at::<()>("TypeError", format!("a range needs int bounds, got {ty}"), span).unwrap_err();
                    // The walker drops its two bounds as the error leaves: the second first.
                    drop($s.reg($base + hi as usize).take());
                    drop($s.reg($base + lo as usize).take());
                    fail!(site, flow)
                }
            }
            Op::LoopLt { i, end, to } => {
                let (Some(Value::Int(p)), Some(Value::Int(q))) = (&$s.vm.regs[$base + i as usize], &$s.vm.regs[$base + end as usize]) else {
                    unreachable!("checked bounds")
                };
                if p >= q {
                    jump!(to);
                }
            }
            Op::DeclareInt { r, from } => {
                let n = $s.peek_reg_int($base, from).expect("a counter");
                $s.put($base + r as usize, Value::Int(n));
            }
            Op::Inc { r } => {
                if let Some(Value::Int(n)) = $s.reg($base + r as usize) {
                    *n += 1;
                }
            }
        }
    };
}

/// `Op::Prep`: how the call in `f` goes, decided before its arguments (`fail!` is the caller's).
macro_rules! prep_op {
    ($s:ident, $base:ident, $code:expr, $f:expr, $argc:expr, $site:expr) => {{
        let (code, f, argc, site): (&Code, u16, u16, u32) = ($code, $f, $argc, $site);
        let fv = $s.reg_ref($base + f as usize).as_ref().expect("a callee");
        if !matches!(fv, Value::Func(_) | Value::Handle(_)) {
            let callee = match &code.sites[site as usize].node.expr().kind {
                ExprKind::Call { callee, .. } => &**callee,
                _ => unreachable!("a call's site"),
            };
            if let Some(flow) = $s.hidden_builtin(callee, fv) {
                fail!(site, flow);
            }
        }
        if let Some(c) = window_code(fv, argc) {
            env::made(c.fn_scope_len as usize + 1);
        } else {
            let p = prep(fv, argc);
            $s.vm.preps.extend(p);
        }
    }};
}

/// A method's place in its table.
const fn place(table: &[methods::MethodDef], name: &[u8]) -> usize {
    let mut i = 0;
    loop {
        let n = table[i].name.as_bytes();
        let mut k = 0;
        while k < n.len() && k < name.len() && n[k] == name[k] {
            k += 1;
        }
        if k == n.len() && k == name.len() {
            return i;
        }
        i += 1;
    }
}
/// `Name::method` once the name found a list's `push`.
pub(super) const PUSH_AT: u32 = methods::LIST_KIND << 16 | place(LIST_METHODS, b"push") as u32;
/// The same for a string's `starts_with` and `ends_with`.
const STARTS_AT: u32 = methods::STR_KIND << 16 | place(STR_METHODS, b"starts_with") as u32;
const ENDS_AT: u32 = methods::STR_KIND << 16 | place(STR_METHODS, b"ends_with") as u32;
const GET: usize = place(DICT_METHODS, b"get");
/// The same for a dict's `get`.
pub(super) const GET_AT: u32 = methods::DICT_KIND << 16 | GET as u32;

/// The builtins `quick_builtin` does itself, by their place in `BUILTINS`.
#[derive(Clone, Copy)]
enum Quick {
    No,
    Len,
    Type,
    Str,
    Int,
    Float,
    Bool,
    Abs,
    Div,
    Min,
    Max,
}

static QUICK: [Quick; BUILTINS.len()] = {
    let mut t = [Quick::No; BUILTINS.len()];
    let mut i = 0;
    while i < t.len() {
        t[i] = match BUILTINS[i].name.as_bytes() {
            b"len" => Quick::Len,
            b"type" => Quick::Type,
            b"str" => Quick::Str,
            b"int" => Quick::Int,
            b"float" => Quick::Float,
            b"bool" => Quick::Bool,
            b"abs" => Quick::Abs,
            b"div" => Quick::Div,
            b"min" => Quick::Min,
            b"max" => Quick::Max,
            _ => Quick::No,
        };
        i += 1;
    }
    t
};

/// The register stack, the prepared calls and the compiled calls in progress.
#[derive(Default)]
pub struct Vm {
    pub(super) regs: Vec<Option<Value>>,
    top: usize,
    preps: Vec<Prep>,
    frames: Vec<Activation>,
    /// What `r.name(…)` calls, found before its arguments (5.5).
    methods: Vec<super::MethodTarget>,
    /// Dict literals and f-strings being made.
    dicts: Vec<crate::runtime::value::DictMap>,
    strings: Vec<String>,
    args: Vec<ArgBuf>,
    iters: Vec<IterState>,
    /// `Interp::stand_ins`' over the last module's frame, outermost first.
    stand_ins: Vec<Env>,
}

impl Vm {
    /// Compiled calls running in the dispatch loop, which use no native stack of their own: the
    /// stack guard counts each as `VM_FRAME` bytes (5.9: the depth it allows depends on the
    /// build's frame sizes).
    #[inline(always)]
    pub(super) fn depth(&self) -> usize {
        self.frames.len()
    }
}

#[cfg(debug_assertions)]
impl Vm {
    /// How many of each are in progress.
    fn pending(&self) -> [usize; 7] {
        [self.preps.len(), self.frames.len(), self.methods.len(), self.dicts.len(), self.strings.len(), self.args.len(), self.iters.len()]
    }
}

/// What the stack guard counts for a compiled call made from compiled code: about what a
/// walker's call uses, so a smaller stack (`ulimit -v`, 1.3) still ends deep recursion with 5.9's
/// error, as it says.
pub(super) const VM_FRAME: usize = 2048;

thread_local! {
    /// The stack guard's line (5.9) as an address: compiling a body recurses over its AST, and
    /// gives up past it (the body then runs on the walker, whose own guard applies).
    static STACK_FLOOR: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn set_stack_floor(address: usize) {
    STACK_FLOOR.with(|f| f.set(address));
}

/// Whether the native stack is past the guard's line here.
pub(super) fn stack_too_deep() -> bool {
    super::stack_here() < STACK_FLOOR.with(std::cell::Cell::get)
}

/// A function's code in a window of its own, compiled at its first call; `None` for one the
/// walker runs or framed code.
pub(super) fn compiled(decl: &FuncDecl) -> Option<&Code> {
    code(decl).filter(|c| !c.framed)
}

/// A function's code, compiled at its first call, framed or not; `None` for one the walker runs.
pub(super) fn code(decl: &FuncDecl) -> Option<&Code> {
    decl.code
        .get_or_init(|| {
            if no_vm() {
                return None;
            }
            match super::compile::compile(decl) {
                Ok(mut code) => {
                    code.machine = super::machine::make(&code);
                    dump(decl.name.as_ref().map_or("func", |n| &n.text), decl.span.line, &code);
                    Some(Box::new(code))
                }
                Err(why) => {
                    tell_why(decl, &why);
                    None
                }
            }
        })
        .as_deref()
}

/// A loop's region code, compiled the first time the walker reaches it (5.12); `None` when the
/// walker runs the loop.
pub(super) fn region<'b>(s: &Stmt, body: &'b crate::syntax::ast::Body) -> Option<&'b Code> {
    body.region
        .get_or_init(|| {
            if no_vm() {
                return None;
            }
            match super::compile::compile_region(s) {
                Ok(mut code) => {
                    code.machine = super::machine::make(&code);
                    dump("loop", s.span.line, &code);
                    Some(Box::new(code))
                }
                Err(why) => {
                    tell_why_at("loop", s.span.line, &why);
                    None
                }
            }
        })
        .as_deref()
}

/// Debug builds: `V2_TEST_VM_WHY` prints why a function stays on the walker (22.2).
fn tell_why(decl: &FuncDecl, why: &super::compile::Why) {
    tell_why_at(decl.name.as_ref().map_or("func", |n| &n.text), decl.span.line, why);
}

fn tell_why_at(what: &str, line: u32, why: &super::compile::Why) {
    #[cfg(debug_assertions)]
    if std::env::var_os("V2_TEST_VM_WHY").is_some() {
        let reason = match why {
            super::compile::Why::Ineligible => "needs a heap frame",
            super::compile::Why::Unsupported(r) => r,
            super::compile::Why::Frame => unreachable!("compiled framed instead"),
        };
        stderrln!("vm: {what} (line {line}): {reason}");
    }
    #[cfg(not(debug_assertions))]
    let _ = (what, line, why);
}

/// Debug builds: `V2_TEST_VM_DUMP` prints each compiled function's and loop's ops, and whether it
/// has machine code (22.2).
fn dump(what: &str, line: u32, code: &Code) {
    #[cfg(debug_assertions)]
    if std::env::var_os("V2_TEST_VM_DUMP").is_some() {
        let machine = if code.machine.is_some() { ", machine code" } else { "" };
        stderrln!("vm: {what} (line {line}): {} registers, {} locals{machine}", code.nregs, code.nlocals);
        for (pc, op) in code.ops.iter().enumerate() {
            stderrln!("  {pc:4} {op:?}");
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = (what, line, code);
}

/// Debug builds: `V2_TEST_NO_VM` compiles nothing, so one binary runs a program both ways
/// (22.2).
fn no_vm() -> bool {
    #[cfg(debug_assertions)]
    {
        static NO_VM: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *NO_VM.get_or_init(|| std::env::var_os("V2_TEST_NO_VM").is_some())
    }
    #[cfg(not(debug_assertions))]
    false
}

/// How a call goes, decided once its callee is known and before its arguments (5.7):
/// `direct_call`'s choice; none for a call in a window that leaves parameters out (`filled`). The callee is
/// only looked at: a copy dropped here could tell the collector a closure was let go of (5.1).
fn prep(f: &Value, argc: u16) -> Option<Prep> {
    if let Value::Func(c) = f {
        match &**c {
            Callable::Closure { decl, env, .. } if decl.rest.is_none() && argc as usize == decl.params.len() => {
                let kind = match compiled(decl) {
                    Some(_) => {
                        env::made(decl.layout.len() + 1);
                        PrepKind::Window
                    }
                    None => PrepKind::Frame(new_frame(&decl.layout, Some(env))),
                };
                return Some(Prep { kind, target: None });
            }
            Callable::Waiting { resolved, .. } => {
                if let Some(t) = resolved.get() {
                    // The walker holds a copy of the target while calling it.
                    let t = t.clone();
                    let kind = prep(&t, argc).map_or(PrepKind::Generic, |p| p.kind);
                    return Some(Prep { kind, target: Some(t) });
                }
            }
            _ if filled(f, argc, None).is_some() => return None,
            _ => {}
        }
    }
    Some(Prep { kind: PrepKind::Generic, target: None })
}

/// `prep` for a call with named arguments.
fn prep_named(f: &Value, args: &[Arg]) -> Option<Prep> {
    if filled(f, args.len() as u16, Some(args)).is_some() {
        return None;
    }
    let target = match f {
        Value::Func(c) => match &**c {
            Callable::Waiting { resolved, .. } => resolved.get().cloned(),
            _ => None,
        },
        _ => None,
    };
    Some(Prep { kind: PrepKind::Generic, target })
}

/// The arguments of the call at `site`.
pub(super) fn args_at(code: &Code, site: u32) -> &[Arg] {
    let ExprKind::Call { args, .. } = &code.sites[site as usize].node.expr().kind else { unreachable!("a call's site") };
    args
}

/// The value of a literal, a negative number's too.
pub(super) fn literal(e: &Expr) -> Option<Value> {
    Some(match &e.kind {
        ExprKind::Null => Value::Null,
        ExprKind::Bool(b) => Value::Bool(*b),
        ExprKind::Int(n) => Value::Int(*n),
        ExprKind::Float(x) => Value::Float(*x),
        ExprKind::Str(s) => Value::Str(s.clone().into()),
        ExprKind::Unary(UnOp::Neg, _, x) => match x.kind {
            ExprKind::Int(n) => Value::Int(n.checked_neg()?),
            ExprKind::Float(x) => Value::Float(-x),
            _ => return None,
        },
        _ => return None,
    })
}

/// A compiled closure's call that names arguments or leaves parameters out, and each argument's parameter.
struct Filled<'a> {
    name: &'a Rc<str>,
    env: &'a Env,
    code: &'a Code,
    to: [u8; super::MAX_DIRECT],
}

/// How a call of `f` that names arguments (`args`: the call's) or leaves parameters out goes in a window of its own, as
/// an exact one does (`window_code`): when the parameters left out have literals for defaults. `Prep` pushes nothing
/// for it; its frame counts at its `Call`, as the walker makes it then. (A default that is code is evaluated in the
/// call's frame, by the walker's path.)
fn filled<'a>(f: &'a Value, argc: u16, args: Option<&[Arg]>) -> Option<Filled<'a>> {
    let Value::Func(c) = f else { return None };
    let Callable::Closure { decl, env, name } = &**c else { return None };
    let n = argc as usize;
    let to = match args {
        Some(args) => super::named_binding(decl, n, args.iter().map(Arg::name))?,
        None if decl.rest.is_none() && n < decl.params.len() && n <= super::MAX_DIRECT => std::array::from_fn(|i| i as u8),
        None => return None,
    };
    let code = compiled(decl)?;
    code.fills(|i| to[..n].iter().any(|&p| usize::from(p) == i)).then_some(Filled { name, env, code, to })
}

impl Code {
    /// Whether each parameter `given` says isn't has a literal for its default.
    pub(super) fn fills(&self, given: impl Fn(usize) -> bool) -> bool {
        self.defaults.iter().enumerate().all(|(i, d)| d.is_some() || given(i))
    }
}

/// Whether the window at `base` starts where the registers of the code running at `at` end: the machine code after a
/// call finds them so (5.13).
fn above(at: Resume, base: usize) -> bool {
    // SAFETY: running code is held by its own caller (5.12).
    base == at.base + unsafe { &*at.code }.nregs as usize
}

/// The code of a callee that compiled code calls in a window of its own, in the dispatch loop: a
/// compiled closure given exactly its positional arguments. Such a call prepares nothing beyond
/// the frame count (`prep`'s `Window` without a target); every other call but a `filled` one pushes
/// a `Prep`.
#[inline(always)]
fn window_code(f: &Value, argc: u16) -> Option<&Code> {
    if let Value::Func(c) = f {
        if let Callable::Closure { decl, .. } = &**c {
            let w = decl.window.get();
            if w > 1 {
                // SAFETY: the address of the `Code` boxed in `decl.code`, which never changes
                // once set and lives as long as `decl`.
                let code = unsafe { &*(w as *const Code) };
                return (code.nparams == argc).then_some(code);
            }
            if w == 0 {
                return first_window(decl, argc);
            }
        }
    }
    None
}

/// `window_code` at a function's first compiled call: whether it runs in a window, remembered.
#[cold]
#[inline(never)]
fn first_window(decl: &FuncDecl, argc: u16) -> Option<&Code> {
    let code = if decl.rest.is_none() { compiled(decl) } else { None };
    decl.window.set(code.map_or(1, |c| c as *const Code as usize));
    code.filter(|c| c.nparams == argc)
}

/// A copy of `v`, the common kinds made in place (the derived `clone` is a call that returns
/// the copy through memory).
#[inline(always)]
fn copy(v: &Value) -> Value {
    match v {
        Value::Int(n) => Value::Int(*n),
        Value::Bool(b) => Value::Bool(*b),
        Value::Func(f) => Value::Func(f.clone()),
        _ => v.clone(),
    }
}

/// `p op q` for `op=`'s in-place ints: `+`, `-`, `*` without overflow.
#[inline(always)]
pub(super) fn int_fast(op: BinOp, p: i64, q: i64) -> Option<i64> {
    match op {
        BinOp::Add => p.checked_add(q),
        BinOp::Sub => p.checked_sub(q),
        BinOp::Mul => p.checked_mul(q),
        _ => None,
    }
}

/// `p op q` for a comparison, on ints.
#[inline(always)]
fn int_cmp(op: BinOp, p: i64, q: i64) -> bool {
    match op {
        BinOp::Lt => p < q,
        BinOp::Le => p <= q,
        BinOp::Gt => p > q,
        BinOp::Ge => p >= q,
        BinOp::Eq => p == q,
        BinOp::Ne => p != q,
        _ => unreachable!("a comparison"),
    }
}

/// The closure parts of a callee value.
#[inline(always)]
fn closure(f: &Value) -> (&Rc<FuncDecl>, &Env, &Rc<str>) {
    match f {
        Value::Func(c) => match &**c {
            Callable::Closure { decl, env, name } => (decl, env, name),
            _ => unreachable!("prepared as a closure"),
        },
        _ => unreachable!("prepared as a closure"),
    }
}

impl Interp {
    /// A register of the current window.
    #[inline(always)]
    pub(super) fn reg(&mut self, i: usize) -> &mut Option<Value> {
        // SAFETY: every register an op names is below its code's `nregs` (checked when it was
        // built), and a window's registers exist from its start (`window`).
        unsafe { self.vm.regs.get_unchecked_mut(i) }
    }

    /// `xs[i]` in range and `d[k]` present (`Op::Index`), the commonest reads: the item cloned
    /// straight into `dst`, the object and key dropped after (9.2). False: nothing done, and
    /// `index_step` does it, with its errors. Machine code calls this before the VM's op.
    #[inline(always)]
    pub(super) fn index_fast(&mut self, base: usize, dst: u16, k: u16) -> bool {
        let hit = {
            let regs = &self.vm.regs;
            match (regs[base + dst as usize].as_ref(), regs[base + k as usize].as_ref()) {
                (Some(Value::List(l)), Some(Value::Int(i))) => {
                    let l = l.borrow();
                    crate::runtime::methods::normalize(*i, l.len()).map(|n| l[n].clone())
                }
                (Some(Value::Dict(d)), Some(Value::Str(key))) => d.borrow().get(key).cloned(),
                (Some(Value::Str(s)), Some(Value::Int(i))) => self.chars.char_at(s, *i).map(Value::Str),
                _ => None,
            }
        };
        let Some(v) = hit else { return false };
        let kv = self.take_reg(base + k as usize);
        let o = self.take_reg(base + dst as usize);
        self.put(base + dst as usize, v);
        drop(kv);
        drop(o);
        true
    }

    /// `v` into register `i`; the old value goes once the new one is in (a scalar's drop is
    /// nothing, so it is skipped here).
    #[inline(always)]
    fn put(&mut self, i: usize, v: Value) {
        let slot = self.reg(i);
        if matches!(slot, None | Some(Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_))) {
            // SAFETY: the old value needs no drop; only its tag was read.
            unsafe { std::ptr::write(slot, Some(v)) };
        } else {
            let old = slot.replace(v);
            drop(old);
        }
    }

    /// Register `i`'s value moved out. An int or a bool is read by its own field, not as a whole
    /// slot, so a register written just before is read back without a stall.
    #[inline(always)]
    fn take_reg(&mut self, i: usize) -> Option<Value> {
        let slot = self.reg(i);
        match *slot {
            Some(Value::Int(n)) => {
                // SAFETY: an int needs no drop.
                unsafe { std::ptr::write(slot, None) };
                Some(Value::Int(n))
            }
            Some(Value::Bool(b)) => {
                // SAFETY: a bool needs no drop.
                unsafe { std::ptr::write(slot, None) };
                Some(Value::Bool(b))
            }
            _ => slot.take(),
        }
    }

    /// The compiled calls in progress: a run's own are those above its `floor`.
    pub(super) fn activations_len(&self) -> usize {
        self.vm.frames.len()
    }

    /// Where the window at `base` starts in the register vector, for machine code (5.13).
    pub(super) fn window_at(&mut self, base: usize) -> *mut Option<Value> {
        debug_assert!(base <= self.vm.regs.len());
        // SAFETY: at most one past the end (an empty window at the top), never read through.
        unsafe { self.vm.regs.as_mut_ptr().add(base) }
    }

    /// A register of the current window, read only (as `reg`, unchecked: windows are in the
    /// vector, and their registers were checked when the code was built).
    #[inline(always)]
    fn reg_ref(&self, i: usize) -> &Option<Value> {
        debug_assert!(i < self.vm.regs.len());
        // SAFETY: as `reg`.
        unsafe { self.vm.regs.get_unchecked(i) }
    }

    /// A compiled call's callee out of its register, its pointer read alone: a whole slot copied
    /// out and read back in parts stalls on store forwarding (as `take_reg`'s ints). The caller
    /// drops it where the walker lets go of its copy: before the result is in place when the
    /// result goes to another register, after it when it replaces the callee.
    #[inline(always)]
    fn take_callee(&mut self, i: usize) -> crate::runtime::value::Func {
        let slot = self.reg(i);
        let Some(Value::Func(f)) = slot else { unreachable!("a compiled call's callee is a function") };
        // SAFETY: the function is moved out by its pointer, then the slot is marked empty without
        // a drop of what was moved.
        let f = unsafe { std::ptr::read(f) };
        unsafe { std::ptr::write(slot, None) };
        f
    }

    /// A register known to hold a scalar emptied.
    #[inline(always)]
    pub(super) fn forget_reg(&mut self, i: usize) {
        // SAFETY: the caller read a scalar there, which needs no drop.
        unsafe { std::ptr::write(self.reg(i), None) };
    }

    /// Register `r`'s value as an operand: a local's copy, a temporary moved out.
    #[inline(always)]
    pub(super) fn get(&mut self, code: &Code, base: usize, r: u16) -> Value {
        if r < code.nlocals {
            copy(self.reg(base + r as usize).as_ref().expect("a declared local"))
        } else {
            self.take_reg(base + r as usize).expect("a set temporary")
        }
    }

    /// A copy of the value at an outer position into register `i`; false if it isn't declared
    /// yet. Each common kind goes straight to the register (one built elsewhere and copied over
    /// is read back wider than it was written: a stall).
    #[inline(always)]
    pub(super) fn env_get(&mut self, captured: &Env, hops: u16, index: u16, i: usize) -> bool {
        let slots = env::slots_at(captured, hops as u32);
        match &slots[index as usize] {
            Some(env::Slot { value: Value::Func(f), .. }) => {
                let f = f.clone();
                drop(slots);
                self.put(i, Value::Func(f));
            }
            Some(env::Slot { value: Value::Int(n), .. }) => {
                let n = n.to_owned();
                drop(slots);
                self.put(i, Value::Int(n));
            }
            Some(slot) => {
                let v = slot.value.clone();
                drop(slots);
                self.put(i, v);
            }
            None => return false,
        }
        true
    }

    /// Register `r` as an int, without a copy: a local or temporary holding one.
    #[inline(always)]
    pub(super) fn peek_reg_int(&mut self, base: usize, r: u16) -> Option<i64> {
        match self.reg(base + r as usize) {
            Some(Value::Int(n)) => Some(*n),
            _ => None,
        }
    }

    /// Room for a window of `n` registers at the top: its start.
    #[inline]
    pub(super) fn window(&mut self, n: u16) -> usize {
        let base = self.vm.top;
        let end = base + n as usize;
        if self.vm.regs.len() < end {
            self.vm.regs.resize_with(end.max(self.vm.regs.len() * 2), || None);
        }
        self.vm.top = end;
        base
    }

    /// The window at `base`, the top one, given back.
    pub(super) fn leave_window(&mut self, base: usize) {
        self.vm.top = base;
    }

    /// A walker call that `direct_call` makes with exactly the parameters' positional arguments,
    /// of a compiled function (5.12): as the walker's own, with a window for the frame.
    pub(super) fn direct_compiled(&mut self, code: &Code, captured: &Env, name: &Rc<str>, args: &[Arg], env: &Env, at: Span) -> Exec<Value> {
        env::made(code.fn_scope_len as usize + 1);
        let base = self.window(code.nregs);
        for (i, a) in args.iter().enumerate() {
            let Arg::Pos(x) = a else { unreachable!("checked by the caller") };
            match self.leaf(x, env) {
                Ok(v) => *self.reg(base + i) = Some(v),
                Err(flow) => {
                    // As the walker's frame goes: its slots in order, no frame left.
                    env::empty_registers(&mut self.vm.regs[base..base + i]);
                    self.vm.top = base;
                    return Err(flow);
                }
            }
        }
        self.run_window(code, base, captured, name, at)
    }

    /// `call_value`'s call of a compiled closure given exactly its positional arguments (a
    /// callback of `map`, `filter` or `sort`, a function a dict holds), and `call_named_values`'
    /// with the defaults in place: its window, as compiled code calls it, instead of a frame to
    /// bind, walk and leave (5.12). Entered first and then counted, as those paths enter and
    /// then make their frame (5.7 step 4): a call refused at the depth limit counts nothing.
    pub(super) fn call_compiled_values(&mut self, code: &Code, captured: &Env, name: &Rc<str>, pos: impl IntoIterator<Item = Value>, at: Span) -> Exec<Value> {
        self.enter(name, at)?;
        env::made(code.fn_scope_len as usize + 1);
        let base = self.window(code.nregs);
        for (i, v) in pos.into_iter().enumerate() {
            *self.reg(base + i) = Some(v);
        }
        self.run_entered(code, base, captured)
    }

    /// `call_compiled_values` with the arguments in place in the window at `base`, and defaults, all literals
    /// (`Code::fills`), for the parameters left out.
    pub(super) fn call_filled(&mut self, code: &Code, captured: &Env, name: &Rc<str>, base: usize, at: Span) -> Exec<Value> {
        self.fill(code, base);
        if let Err(flow) = self.enter(name, at) {
            env::empty_registers(&mut self.vm.regs[base..base + code.nregs as usize]);
            self.vm.top = base;
            return Err(flow);
        }
        env::made(code.fn_scope_len as usize + 1);
        self.run_entered(code, base, captured)
    }

    /// The defaults of the parameters without an argument in the window at `base`.
    fn fill(&mut self, code: &Code, base: usize) {
        for (v, d) in self.vm.regs[base..].iter_mut().zip(&code.defaults) {
            if v.is_none() {
                v.clone_from(d);
            }
        }
    }

    /// A call in a window (`filled`), its arguments in the registers from `first` on.
    fn call_bound(&mut self, c: &Filled, first: usize, argc: u16, at: Span) -> Exec<Value> {
        let base = self.window(c.code.nregs);
        for (i, &p) in c.to[..argc as usize].iter().enumerate() {
            self.vm.regs.swap(first + i, base + p as usize);
        }
        self.call_filled(c.code, c.env, c.name, base, at)
    }

    /// A compiled body called by one of the walker's paths that make a frame (named arguments,
    /// defaults, `call_value`'s callbacks): its values move to a window and back before the
    /// walker leaves the frame, which releases them and counts as the walker's would.
    pub(super) fn run_in_frame(&mut self, code: &Code, frame: &Env) -> Exec<Value> {
        let base = self.window(code.nregs);
        let n = code.fn_scope_len as usize;
        env::take_values_for_registers(frame, &mut self.vm.regs[base..base + n]);
        // The body's outer frames: borrowed, not copied (a frame's count is the collector's).
        let captured = frame.parent.as_ref().expect("a call frame has a parent");
        let r = self.run_code(code, base, captured);
        env::put_values(frame, &mut self.vm.regs[base..base + n], &code.scopes[0].consts);
        self.vm.top = base;
        r
    }

    /// Framed code run in the call frame the walker made and bound (5.12): the frame is the
    /// code's `captured` and holds the function scope's values that functions made there use; the
    /// others are in the window meanwhile, back before the walker leaves the frame, which
    /// releases them all in slot order.
    pub(super) fn run_framed(&mut self, code: &Code, frame: &Env) -> Exec<Value> {
        let base = self.window(code.nregs);
        env::take_values_not_in(frame, &mut self.vm.regs, base, &code.in_frame);
        let r = self.run_code(code, base, frame);
        env::put_values_not_in(frame, &mut self.vm.regs, base, &code.scopes[0].consts, &code.in_frame);
        self.vm.top = base;
        r
    }

    /// `Op::Frame`.
    #[inline(never)]
    fn frame_op(&mut self, code: &Code, base: usize, what: u8, a: u16, b: u32, captured: &Env) {
        if what >= 2 {
            let decl = match code.sites[b as usize].node {
                Node::Stmt(_) => match &code.sites[b as usize].node.stmt().kind {
                    StmtKind::Func(decl) => decl,
                    _ => unreachable!("a func's site"),
                },
                node => match &node.expr().kind {
                    ExprKind::Func(decl) => decl,
                    _ => unreachable!("a func's site"),
                },
            };
            let f = match what - 2 {
                0 => self.closure(decl, captured),
                n => {
                    let over = self.stand_ins(n as usize, captured);
                    self.closure(decl, &over)
                }
            };
            self.put(base + a as usize, f);
            return;
        }
        let v = self.take_reg(base + b as usize).expect("a value");
        declare_at(captured, a as u32, v, what == 1);
    }

    /// `n` frames for `n` scopes that keep nothing, over `captured` (`env::stand_in`): the innermost.
    /// Those over a module's frame, which lasts the run, are kept for the next function made there.
    fn stand_ins(&mut self, n: usize, captured: &Env) -> Env {
        if captured.parent.as_ref().is_none_or(|p| p.parent.is_some()) {
            return (1..n).fold(env::stand_in(captured), |over, _| env::stand_in(&over));
        }
        let kept = &mut self.vm.stand_ins;
        if kept.first().is_some_and(|f| !f.parent.as_ref().is_some_and(|p| Rc::ptr_eq(p, captured))) {
            kept.clear();
        }
        while kept.len() < n {
            let next = env::stand_in(kept.last().unwrap_or(captured));
            kept.push(next);
        }
        kept[n - 1].clone()
    }

    /// A loop region run where the walker reached it, in `env` (5.12): its scopes in a window,
    /// `env`'s frames its outer ones.
    pub(super) fn run_region(&mut self, code: &Code, env: &Env) -> Exec<()> {
        let base = self.window(code.nregs);
        let r = self.run_code(code, base, env);
        self.vm.top = base;
        r.map(|_| ())
    }

    /// The call itself, its arguments in the window: enter, run, leave (5.7 step 4).
    #[inline]
    fn run_window(&mut self, code: &Code, base: usize, captured: &Env, name: &Rc<str>, at: Span) -> Exec<Value> {
        if let Err(flow) = self.enter(name, at) {
            env::empty_registers(&mut self.vm.regs[base..base + code.nregs as usize]);
            self.vm.top = base;
            return Err(flow);
        }
        self.run_entered(code, base, captured)
    }

    /// `run_window` once entered: run, then leave.
    #[inline]
    fn run_entered(&mut self, code: &Code, base: usize, captured: &Env) -> Exec<Value> {
        let r = self.run_code(code, base, captured);
        self.end_call();
        env::leave_registers(&mut self.vm.regs[base..base + code.fn_scope_len as usize]);
        self.vm.top = base;
        r
    }

    /// A failing op's error: what it unwinds through released, in the walker's order.
    #[cold]
    #[inline(never)]
    fn unwind(&mut self, code: &Code, base: usize, site: u32, mut flow: Flow) -> Unwound {
        let plan = code.sites[site as usize].plan;
        for undo in code.plans[plan as usize].iter() {
            match *undo {
                Undo::Clear(r) => drop(self.reg(base + r as usize).take()),
                Undo::Args { first, n } => {
                    for k in 0..n {
                        drop(self.reg(base + (first + k) as usize).take());
                    }
                }
                Undo::Prep { f, argc } => {
                    let fv = self.vm.regs[base + f as usize].as_ref().expect("a callee");
                    if window_code(fv, argc).is_none() && filled(fv, argc, None).is_none() {
                        drop(self.vm.preps.pop());
                    }
                }
                Undo::Leave(s) => {
                    let scope = &code.scopes[s as usize];
                    let lo = base + scope.first as usize;
                    env::leave_registers(&mut self.vm.regs[lo..lo + scope.layout.len()]);
                }
                Undo::ArgsNamed { first, npos, n } => {
                    for k in npos.min(n)..n {
                        drop(self.reg(base + (first + k) as usize).take());
                    }
                    for k in 0..npos.min(n) {
                        drop(self.reg(base + (first + k) as usize).take());
                    }
                }
                Undo::Method { o, plain } => {
                    if !matches!(self.reg(base + o as usize), Some(v) if methods::no_target(v, plain)) {
                        drop(self.vm.methods.pop());
                    }
                }
                Undo::Field { f } => match self.reg(base + f as usize).take() {
                    Some(f) => drop(f),
                    None => drop(self.vm.methods.pop()),
                },
                Undo::PrepNamed { f, site } => {
                    let args = args_at(code, site);
                    if filled(self.vm.regs[base + f as usize].as_ref().expect("a callee"), args.len() as u16, Some(args)).is_none() {
                        drop(self.vm.preps.pop());
                    }
                }
                Undo::Dict => drop(self.vm.dicts.pop()),
                Undo::FStr => drop(self.vm.strings.pop()),
                Undo::Gathered => drop(self.vm.args.pop()),
                Undo::Iter => drop(self.vm.iters.pop()),
                Undo::Catch(h) => match flow {
                    Flow::Error(e) => {
                        let (pc, r) = code.handlers[h as usize];
                        self.put(base + r as usize, Value::Error(e));
                        return Unwound::Caught(pc);
                    }
                    // `exit`: no catch and no finally (5.8).
                    other => flow = other,
                },
            }
        }
        Unwound::Out(flow)
    }

    /// The window's framed scopes open at `site`, as real frames around `captured`, for code that
    /// needs an `Env` (5.6's name lookups and their errors); their values moved in, and back by
    /// `give_back`. Framed code's function scope is its frame, `captured`, given what it lacks.
    #[cold]
    fn borrow_scopes(&mut self, code: &Code, base: usize, site: u32, captured: &Env) -> Vec<Env> {
        let mut frames: Vec<Env> = Vec::new();
        for &s in code.sites[site as usize].open.iter().rev() {
            let scope = &code.scopes[s as usize];
            if code.framed && s == 0 {
                env::put_values_not_in(captured, &mut self.vm.regs, base, &scope.consts, &code.in_frame);
                continue;
            }
            let slots: Vec<Option<Slot>> = (0..scope.layout.len())
                .map(|i| self.reg(base + scope.first as usize + i).take().map(|value| Slot { value, is_const: scope.consts[i] }))
                .collect();
            let parent = frames.last().unwrap_or(captured).clone();
            frames.push(env::borrowed(&scope.layout, slots, &parent));
        }
        frames
    }

    #[cold]
    fn give_back(&mut self, code: &Code, base: usize, site: u32, captured: &Env, frames: Vec<Env>) {
        let open = code.sites[site as usize].open.iter().rev();
        let own = code.framed && open.clone().next() == Some(&0);
        if own {
            env::take_values_not_in(captured, &mut self.vm.regs, base, &code.in_frame);
        }
        for (&s, f) in open.skip(usize::from(own)).zip(&frames) {
            let scope = &code.scopes[s as usize];
            for (i, slot) in env::unborrow(f).into_iter().enumerate() {
                *self.reg(base + scope.first as usize + i) = slot.map(|s| s.value);
            }
        }
    }

    /// The statement at `site` run by the walker, in frames lent the window's scopes for the
    /// moment (their values moved in and back, so no count changes).
    #[cold]
    #[inline(never)]
    fn walker_stmt(&mut self, code: &Code, base: usize, site: u32, captured: &Env) -> Exec<()> {
        let stmt = code.sites[site as usize].node.stmt();
        let frames = self.borrow_scopes(code, base, site, captured);
        let env = frames.last().unwrap_or(captured).clone();
        let r = self.exec(stmt, &env);
        drop(env);
        self.give_back(code, base, site, captured, frames);
        r
    }

    /// `name` read by name (5.6): the scopes open here, innermost first, then outward.
    #[cold]
    fn name_get(&mut self, code: &Code, base: usize, site: u32, captured: &Env) -> Exec<Value> {
        let s = &code.sites[site as usize];
        let (name, span) = match s.node {
            Node::Expr(_) => match &s.node.expr().kind {
                ExprKind::Name(n, _) => (n.clone(), s.node.expr().span),
                _ => unreachable!("a name's site"),
            },
            _ => unreachable!("a name's site"),
        };
        self.name_lookup(code, base, site, captured, &name, span, false)
    }

    /// `name` looked up by name from the scopes open at `site` outward, or `not_declared`.
    #[cold]
    #[allow(clippy::too_many_arguments)]
    fn name_lookup(&mut self, code: &Code, base: usize, site: u32, captured: &Env, name: &str, span: Span, assigning: bool) -> Exec<Value> {
        let s = &code.sites[site as usize];
        for &sc in s.open.iter() {
            let scope = &code.scopes[sc as usize];
            if let Some(i) = scope.layout.iter().position(|n| **n == *name) {
                if let Some(v) = self.reg(base + scope.first as usize + i) {
                    return Ok(v.clone());
                }
            }
        }
        if let Some(v) = lookup(captured, name) {
            return Ok(v);
        }
        let frames = self.borrow_scopes(code, base, site, captured);
        let env = frames.last().unwrap_or(captured).clone();
        let r = self.not_declared(name, span, &env, assigning);
        drop(env);
        self.give_back(code, base, site, captured, frames);
        r
    }

    /// `name = v` by name (5.6): the scopes open here, then outward.
    #[cold]
    fn name_set(&mut self, code: &Code, base: usize, site: u32, captured: &Env, v: Value) -> Exec<()> {
        let n = code.sites[site as usize].node.name();
        self.assign_named(code, base, site, captured, n, v)
    }

    /// `n = v` by name: the scopes open at `site`, then outward (`assign_by_name`).
    fn assign_named(&mut self, code: &Code, base: usize, site: u32, captured: &Env, n: &Name, v: Value) -> Exec<()> {
        let s = &code.sites[site as usize];
        for &sc in s.open.iter() {
            let scope = &code.scopes[sc as usize];
            if let Some(i) = scope.layout.iter().position(|x| **x == *n.text) {
                if self.reg(base + scope.first as usize + i).is_some() {
                    if scope.consts[i] {
                        return self.fail_at("TypeError", format!("cannot assign to constant '{}'", n.text), n.span);
                    }
                    *self.reg(base + scope.first as usize + i) = Some(v);
                    return Ok(());
                }
            }
        }
        match env::assign(captured, &n.text, v) {
            Ok(()) => Ok(()),
            Err(AssignError::NotDeclared) => {
                let frames = self.borrow_scopes(code, base, site, captured);
                let env = frames.last().unwrap_or(captured).clone();
                let r = self.not_declared(&n.text, n.span, &env, true);
                drop(env);
                self.give_back(code, base, site, captured, frames);
                r
            }
            Err(AssignError::Const) => self.fail_at("TypeError", format!("cannot assign to constant '{}'", n.text), n.span),
            Err(AssignError::Builtin) => self.fail_at("TypeError", format!("cannot assign to builtin '{}' — shadow it with let", n.text), n.span),
        }
    }

    /// `Op::CallNamed` of the callee in `f`: in a window (`filled`), else as `direct_call_named` calls a closure the
    /// arguments bind to, else `call_value`. What it held goes as `direct_call` and `call_name` let go of it: a settled
    /// import's target, then the callee.
    fn call_named(&mut self, code: &Code, f: usize, argc: u16, npos: u16, site: u32) -> Exec<Value> {
        let (args, at) = (args_at(code, site), code.sites[site as usize].span);
        let first = f + 1;
        let fv = self.reg(f).take().expect("a callee");
        if let Some(c) = filled(&fv, argc, Some(args)) {
            return self.call_bound(&c, first, argc, at);
        }
        let prep = self.vm.preps.pop().expect("a prepared call");
        if let Value::Func(c) = prep.target.as_ref().unwrap_or(&fv) {
            if let Callable::Closure { decl, env: captured, name } = &**c {
                if let Some(to) = super::named_binding(decl, argc as usize, args.iter().map(Arg::name)) {
                    let mut values: [Option<Value>; super::MAX_DIRECT] = Default::default();
                    for i in 0..argc as usize {
                        values[to[i] as usize] = self.take_reg(first + i);
                    }
                    return self.call_named_values(decl, captured, name, values, at);
                }
            }
        }
        let pos: Vec<Value> = (0..npos as usize).map(|i| self.take_reg(first + i).expect("an argument")).collect();
        let mut named: crate::runtime::call::Named = Vec::with_capacity((argc - npos) as usize);
        for (i, a) in args[npos as usize..].iter().enumerate() {
            let Arg::Named(n, _) = a else { unreachable!("named after positional") };
            named.push((n.text.clone(), self.take_reg(first + npos as usize + i).expect("an argument")));
        }
        self.call_value(&fv, pos, named, at).inspect_err(|flow| self.decimal_comma_args(flow, &fv, args))
    }

    /// The `Prep` of the call of `f`: the one pushed, or a plain one for a call `prep` pushes nothing for.
    fn popped(&mut self, f: usize, argc: u16) -> Prep {
        if filled(self.reg_ref(f).as_ref().expect("a callee"), argc, None).is_some() {
            return Prep { kind: PrepKind::Generic, target: None };
        }
        self.vm.preps.pop().expect("a prepared call")
    }

    /// `Op::Call`: the prepared call made, the callee and its arguments consumed. Inlined into
    /// `vm_loop`, as when it was the loop's alone (machine code's helper calls it too, 5.13).
    #[inline(always)]
    fn call_prepared(&mut self, code: &Code, base: usize, f: u16, argc: u16, site: u32, prep: Prep) -> Exec<Value> {
        let fv = self.reg(base + f as usize).take().expect("a callee");
        let at = code.sites[site as usize].span;
        let first = base + f as usize + 1;
        let r = match prep.kind {
            PrepKind::Window => {
                let callee = prep.target.as_ref().unwrap_or(&fv);
                let (decl, captured, name) = closure(callee);
                let callee_code = compiled(decl).expect("compiled when prepared");
                let window = self.window(callee_code.nregs);
                for i in 0..argc as usize {
                    let v = self.take_reg(first + i);
                    *self.reg(window + i) = v;
                }
                self.run_window(callee_code, window, captured, name, at)
            }
            PrepKind::Frame(frame) => {
                let callee = prep.target.as_ref().unwrap_or(&fv);
                let (decl, _, name) = closure(callee);
                for i in 0..argc as usize {
                    let v = self.vm.regs[first + i].take().expect("an argument");
                    declare_at(&frame, i as u32, v, false);
                }
                match self.enter(name, at) {
                    Ok(()) => {
                        let r = self.run_body(decl, &frame);
                        self.end_call();
                        env::leave(frame);
                        r
                    }
                    Err(flow) => Err(flow),
                }
            }
            PrepKind::Generic if let Some(c) = filled(prep.target.as_ref().unwrap_or(&fv), argc, None) => self.call_bound(&c, first, argc, at),
            PrepKind::Generic => {
                let pos: Vec<Value> = (0..argc as usize).map(|i| self.vm.regs[first + i].take().expect("an argument")).collect();
                let args = args_at(code, site);
                match (&fv, &prep.target) {
                    // A builtin its arguments fill by position, the rest defaulted: called as
                    // `call_value` would, without the layers before it.
                    (Value::Func(c), None) if matches!(&**c, Callable::Builtin(_)) => {
                        let Callable::Builtin(def) = &**c else { unreachable!("matched") };
                        let r = match crate::runtime::call::bind_plain(def.params, pos, Vec::new()) {
                            Ok(a) => {
                                let r = (def.f)(self, a, at);
                                self.at(r, at)
                            }
                            Err((pos, _)) => self.call_value(&fv, pos, Vec::new(), at),
                        };
                        r.inspect_err(|flow| self.decimal_comma_args(flow, &fv, args))
                    }
                    _ => self.call_gathered(&fv, prep.target.as_ref(), pos, Vec::new(), args, at),
                }
            }
        };
        drop(prep.target);
        drop(fv);
        r
    }

    /// `PrepMethod` of a name no type has a method of, on a dict with a function there: a copy of it
    /// into the register after the dict's.
    fn field_callee(&mut self, o: usize, name: &Name) -> bool {
        let Some(Value::Dict(d)) = self.reg_ref(o) else { return false };
        let f = {
            let d = d.borrow();
            match d.find_near(&name.text, &name.method).map(|i| d.at(i)) {
                Some(Value::Func(f)) => f.clone(),
                _ => return false,
            }
        };
        self.put(o + 1, Value::Func(f));
        true
    }

    /// `CallField`'s function in register `f`, when `Call` can run it in a window: counted (5.1), as
    /// the walker counts a method call's frame once its arguments are done. At the limit of calls
    /// it would fail before that count, so there the walker's way is taken.
    pub(super) fn field_window(&mut self, f: usize, argc: u16) -> Option<usize> {
        let c = window_code(self.reg_ref(f).as_ref()?, argc)?;
        if self.active_calls() >= super::MAX_CALLS {
            return None;
        }
        let n = c.fn_scope_len as usize + 1;
        env::made(n);
        Some(n)
    }

    /// The method `PrepMethod` found for the object in register `o`: on `Vm.methods`, or, for one
    /// that keeps none (`methods::no_target`), looked for again: the same.
    fn take_target(&mut self, o: usize, name: &Name, plain: bool) -> super::MethodTarget {
        match self.reg_ref(o) {
            Some(v) if methods::no_target(v, plain) => self.method_target(v, name).unwrap_or_else(|_| unreachable!("a method found before")),
            _ => self.vm.methods.pop().expect("a method"),
        }
    }

    /// `PrepMethod` where this name's last call found its method for the same kind of object (a dict
    /// has no entry of that name, which would go first).
    #[inline(always)]
    fn prep_method_fast(&mut self, o: usize, name: &Name, plain: bool) -> bool {
        let Some(ov) = self.vm.regs[o].as_ref() else { return false };
        let cached = name.method.get();
        if cached >> 16 == 0 || cached >> 16 != methods::table_kind(ov) {
            return false;
        }
        if methods::no_target(ov, plain) {
            return true;
        }
        if matches!(ov, Value::Dict(d) if { let d = d.borrow(); d.may_name() && d.contains_key(&name.text) }) {
            return false;
        }
        let Some(def) = methods::table(ov).and_then(|t| t.get((cached & 0xFFFF) as usize)) else { return false };
        self.vm.methods.push(super::MethodTarget::Method(def));
        true
    }

    /// `CallMethod` of the commonest methods with positional arguments, `xs.push(x)`, `d.get(k)`
    /// and `d.get(k, x)` with a str key, `n` arguments from register `first`: read where they are, no
    /// Vec, no binder (9.2), dropped in the order the binder's list would drop them, the object
    /// after. False: nothing done.
    #[inline(always)]
    fn call_method_fast(&mut self, first: usize, n: u16, name: &Name, plain: bool) -> bool {
        let regs = &self.vm.regs;
        let kept = !matches!(&regs[first - 1], Some(v) if methods::no_target(v, plain));
        match (regs[first - 1].as_ref(), regs.get(first)) {
            (Some(Value::Str(s)), Some(Some(Value::Str(p)))) if n == 1 && matches!(name.method.get(), STARTS_AT | ENDS_AT) => {
                let is = if name.method.get() == STARTS_AT { s.starts_with(&**p) } else { s.ends_with(&**p) };
                drop(self.take_reg(first));
                drop(self.take_reg(first - 1));
                self.put(first - 1, Value::Bool(is));
                true
            }
            (Some(Value::List(l)), Some(Some(_))) if n == 1 && name.method.get() == PUSH_AT => {
                let l = l.clone();
                // The item, and the list the binder would have made of the arguments (5.1).
                env::made(2);
                let v = self.take_reg(first).expect("an argument");
                l.borrow_mut().push(v);
                drop(l);
                drop(self.take_reg(first - 1));
                self.put(first - 1, Value::Null);
                true
            }
            (Some(Value::Dict(d)), Some(Some(Value::Str(k)))) if (n == 1 || n == 2)
                && if kept { matches!(self.vm.methods.last(), Some(super::MethodTarget::Method(def)) if std::ptr::eq(*def, &DICT_METHODS[GET])) } else { name.method.get() == GET_AT } =>
            {
                // The dict out of its register by its pointer, the result straight in: a whole
                // value read just after its parts were written waits for them.
                // SAFETY: the pointer is read once and its register emptied without a drop.
                let d = unsafe { std::ptr::read(d) };
                let found = {
                    let map = d.borrow();
                    let at = map.find(k);
                    let regs = &mut self.vm.regs;
                    unsafe { std::ptr::write(&mut regs[first - 1], None) };
                    if let Some(i) = at {
                        regs[first - 1] = Some(map.at(i).clone());
                    }
                    at.is_some()
                };
                drop(self.vm.regs[first].take());
                if n == 2 {
                    if found {
                        drop(self.vm.regs[first + 1].take());
                    } else {
                        self.vm.regs.swap(first - 1, first + 1);
                    }
                } else if !found {
                    self.vm.regs[first - 1] = Some(Value::Null);
                }
                if kept {
                    self.vm.methods.pop();
                }
                true
            }
            _ => false,
        }
    }

    /// `d[k] = v` with a str key, the three in registers from `o` on: as `set_index_step`, read where
    /// they are. False: nothing done.
    #[inline(always)]
    fn set_key_fast(&mut self, o: usize) -> bool {
        let [Some(Value::Dict(d)), Some(Value::Str(k)), v] = &mut self.vm.regs[o..o + 3] else { return false };
        let Ok(mut map) = d.try_borrow_mut() else { return false };
        let old = map.set(k, v.take().expect("a value"));
        drop(map);
        if old.is_none() {
            env::made(1);
        }
        drop(old);
        drop(self.take_reg(o + 1));
        drop(self.take_reg(o));
        true
    }

    /// `CallMethod` of a method this name's last call found, with `n` arguments by position from
    /// register `first`: they go to it in an array, the parameters left their defaults. None: nothing
    /// done (another kind of call, or one the binder refuses).
    #[inline(never)]
    fn call_table_method(&mut self, first: usize, n: u16, name: &Name, plain: bool) -> Option<Exec<Value>> {
        let o = self.vm.regs[first - 1].as_ref()?;
        let cached = name.method.get();
        if cached >> 16 != methods::table_kind(o) || !methods::no_target(o, plain) {
            return None;
        }
        let def = methods::table(o)?.get((cached & 0xFFFF) as usize)?;
        let mut a = [Value::Null, Value::Null];
        let (n, all) = (n as usize, def.params.len());
        if n > all || all > a.len() || def.params.iter().any(|p| p.rest) {
            return None;
        }
        for (v, p) in a[n..].iter_mut().zip(&def.params[n..]) {
            *v = p.default?();
        }
        for (i, v) in a[..n].iter_mut().enumerate() {
            *v = self.vm.regs[first + i].take().expect("an argument");
        }
        let o = self.vm.regs[first - 1].take().expect("an object");
        let r = (def.f)(self, &o, &mut a[..all], name.span);
        // The arguments go first, then the object, as the general call drops them.
        drop(a);
        drop(o);
        Some(self.at(r, name.span))
    }

    /// `x += piece` on two strings in registers, in place where it can be (5.3): the piece's register
    /// emptied when it is a temporary. False: nothing done.
    #[inline(always)]
    fn append_reg(&mut self, x: usize, piece: usize, temp: bool) -> bool {
        let Ok([Some(Value::Str(s)), Some(Value::Str(p))]) = self.vm.regs.get_disjoint_mut([x, piece]) else { return false };
        s.append(p);
        if temp {
            drop(self.take_reg(piece));
        }
        true
    }

    /// `CallBuiltin`: the call, its result into `dst`, its arguments (after `dst`) consumed.
    #[inline(never)]
    fn call_builtin(&mut self, code: &Code, dst: usize, index: u16, argc: u16, site: u32) -> Exec<()> {
        let first = dst + 1;
        if let Some(v) = self.quick_builtin(index, first, argc) {
            for i in 0..argc as usize {
                drop(self.take_reg(first + i));
            }
            self.put(dst, v);
            return Ok(());
        }
        let at = code.sites[site as usize].span;
        let def = &BUILTINS[index as usize];
        let pos: Vec<Value> = (0..argc as usize).map(|i| self.take_reg(first + i).expect("an argument")).collect();
        let r = match crate::runtime::call::bind_plain(def.params, pos, Vec::new()) {
            Ok(a) => {
                let r = (def.f)(self, a, at);
                self.at(r, at)
            }
            Err((pos, _)) => {
                let fv = env::read(&self.builtins, 0, index as u32).expect("a builtin");
                let args = args_at(code, site);
                self.call_value(&fv, pos, Vec::new(), at).inspect_err(|flow| self.decimal_comma_args(flow, &fv, args))
            }
        };
        self.put(dst, r?);
        Ok(())
    }

    /// The commonest builtin calls, their arguments read where they are: no Vec, no binder (9.2).
    /// `None`, nothing changed, for anything else, errors included.
    #[inline]
    fn quick_builtin(&mut self, index: u16, first: usize, argc: u16) -> Option<Value> {
        let args = self.vm.regs.get(first..first + argc as usize)?;
        let int = |n: i64| Some(Value::Int(n));
        Some(match (QUICK[index as usize], args) {
            (Quick::Len, [Some(x)]) => Value::Int(match x {
                Value::Str(s) => self.chars.len(s) as i64,
                Value::Bytes(b) => b.len() as i64,
                Value::List(l) => l.borrow().len() as i64,
                Value::Dict(d) => d.borrow().len() as i64,
                _ => return None,
            }),
            (Quick::Type, [Some(x)]) => x.kind(),
            (Quick::Str, [Some(Value::Str(s))]) => Value::Str(s.clone()),
            (Quick::Str, [Some(Value::Int(n))]) => Value::Str(n.to_string().into()),
            (Quick::Bool, [Some(x)]) => Value::Bool(x.truthy()),
            (Quick::Int, [Some(Value::Int(n))]) => Value::Int(*n),
            // Every whole float in this range is an int (5.10's truncation).
            (Quick::Int, [Some(Value::Float(x))]) if x.abs() < 9e18 => Value::Int(*x as i64),
            (Quick::Float, [Some(Value::Float(x))]) => Value::Float(*x),
            (Quick::Float, [Some(Value::Int(n))]) => Value::Float(*n as f64),
            (Quick::Abs, [Some(Value::Int(n))]) => return n.checked_abs().and_then(int),
            (Quick::Abs, [Some(Value::Float(x))]) => Value::Float(x.abs()),
            (Quick::Div, [Some(Value::Int(a)), Some(Value::Int(b))]) if *b != 0 => {
                let q = a.checked_div(*b)?;
                Value::Int(if a % b != 0 && (*a < 0) != (*b < 0) { q - 1 } else { q })
            }
            (Quick::Min | Quick::Max, [Some(Value::Int(a)), Some(Value::Int(b))]) => {
                // What the call's list counts toward the next collection (5.1).
                env::made(3);
                Value::Int(if matches!(QUICK[index as usize], Quick::Min) { *a.min(b) } else { *a.max(b) })
            }
            _ => return None,
        })
    }

    /// `Prep`'s case machine code does (5.13): a function or a handle in `f`, its window counted or its call prepared,
    /// as `prep_op!` does. `None`, nothing changed, for anything else (the VM's `Prep` sees to it: a name that hides a
    /// builtin, say); else, for the site's cache, what was counted for a call in a window (0 when its `Call` does:
    /// `filled`), `None` when a `Prep` was pushed.
    pub(super) fn machine_prep(&mut self, base: usize, f: u16, argc: u16) -> Option<Option<u64>> {
        let fv = self.reg_ref(base + f as usize).as_ref().expect("a callee");
        if !matches!(fv, Value::Func(_) | Value::Handle(_)) {
            return None;
        }
        if let Some(c) = window_code(fv, argc) {
            let n = c.fn_scope_len as usize + 1;
            env::made(n);
            return Some(Some(n as u64));
        }
        let p = prep(fv, argc);
        Some(self.push_prep(p))
    }

    fn push_prep(&mut self, p: Option<Prep>) -> Option<u64> {
        let none = p.is_none();
        self.vm.preps.extend(p);
        none.then_some(0)
    }

    /// The same for `PrepNamed`.
    pub(super) fn machine_prep_named(&mut self, code: &Code, base: usize, f: u16, site: u32) -> Option<Option<u64>> {
        let fv = self.reg_ref(base + f as usize).as_ref().expect("a callee");
        if !matches!(fv, Value::Func(_) | Value::Handle(_)) {
            return None;
        }
        let p = prep_named(fv, args_at(code, site));
        Some(self.push_prep(p))
    }

    /// `PrepEnv`'s case: an outer name that holds a function or a handle, read into `f` as
    /// `EnvGet` reads it, then `Prep`. `None`, nothing changed, for anything else.
    pub(super) fn machine_prep_env(&mut self, captured: &Env, base: usize, f: u16, hops: u16, index: u16, argc: u16) -> Option<Option<u64>> {
        let callable = matches!(env::slots_at(captured, hops as u32)[index as usize], Some(Slot { value: Value::Func(_) | Value::Handle(_), .. }));
        if !callable || !self.env_get(captured, hops, index, base + f as usize) {
            return None;
        }
        self.machine_prep(base, f, argc)
    }

    /// Room for every activation 5.9 allows, before machine code pushes one: it doesn't look for room.
    #[inline(always)]
    pub(super) fn room_for_activations(&mut self) {
        if self.vm.frames.capacity() < super::MAX_CALLS {
            self.vm.frames.reserve_exact(super::MAX_CALLS - self.vm.frames.len());
        }
    }

    /// The `Rc` pointer of the declaration of the function in register `i` (what a call site's cache
    /// keys on), or 0.
    pub(super) fn decl_word(&self, i: usize) -> u64 {
        match self.reg_ref(i) {
            Some(Value::Func(f)) => match &**f {
                // SAFETY: an `Rc` is its allocation's address.
                Callable::Closure { decl, .. } => unsafe { std::mem::transmute_copy(decl) },
                _ => 0,
            },
            _ => 0,
        }
    }

    /// `Call` from machine code: for a compiled callee given exactly its positional arguments,
    /// the depth within 5.9's limits (checked first, so nothing changes when it isn't), its
    /// activation pushed as `vm_loop`'s `Call` pushes it, the caller resuming at `at.pc`; where the
    /// callee starts, and whether it has machine code. `Prepared` for a call `Prep` prepared,
    /// `No` (nothing changed) when the depth is too deep: the VM's `Call` raises it.
    pub(super) fn machine_call(&mut self, at: Resume, f: u16, dst: u16, argc: u16, site: u32, stack_used: usize) -> Called {
        let fv = self.reg_ref(at.base + f as usize).as_ref().expect("a callee");
        let Some(callee) = window_code(fv, argc) else { return Called::Prepared };
        if self.active_calls() >= super::MAX_CALLS || stack_used + (self.vm.depth() + 1) * VM_FRAME > self.stack_limit {
            return Called::No;
        }
        let machine = callee.machine.as_ref().is_some_and(|m| m.on());
        // The callee value stays in `f` until the call ends: it owns the code and frame chain.
        let (callee_code, nregs): (*const Code, u16) = (callee, callee.nregs);
        let callee_env: *const Env = closure(fv).1;
        let window = self.window(nregs);
        debug_assert!(above(at, window), "machine code goes back to its caller's registers from here");
        for i in 0..argc as usize {
            let v = self.take_reg(at.base + f as usize + 1 + i);
            *self.reg(window + i) = v;
        }
        // SAFETY: the caller's code is held by its own caller (5.12).
        let entered = self.enter_compiled(unsafe { &*at.code }, site, stack_used);
        debug_assert!(entered.is_ok(), "the depth was checked");
        let calls_at = self.calls.len() as u32;
        self.vm.frames.push(Activation { code: at.code, base: at.base, pc: at.pc as u32, calls_at, captured: at.captured, f, dst, site });
        let next = Resume { code: callee_code, base: window, captured: callee_env, pc: 0 };
        if machine { Called::Machine(next) } else { Called::Vm(next) }
    }

    /// Whether a call from machine code of the callee in `f` reaches a compiled function without
    /// machine code: the VM makes such a call more cheaply, so machine code counts it as handing an
    /// op to the VM (`Machine::stepped`). A builtin's or a walker's function's costs both the same.
    pub(super) fn machine_call_slow(&self, base: usize, f: u16, argc: u16) -> bool {
        let fv = self.reg_ref(base + f as usize).as_ref().expect("a callee");
        window_code(fv, argc).is_some_and(|c| c.machine.as_ref().is_none_or(|m| !m.on()))
    }

    /// `Call`'s other case, as `vm_loop` does it: the call `Prep` prepared, its result into `dst`.
    pub(super) fn machine_call_prepared(&mut self, code: &Code, base: usize, f: u16, dst: u16, argc: u16, site: u32) -> Exec<()> {
        let prep = self.popped(base + f as usize, argc);
        let v = self.call_prepared(code, base, f, argc, site, prep)?;
        self.put(base + dst as usize, v);
        Ok(())
    }

    /// An error at `site` of the code machine code runs at `at`, as `vm_loop`'s `fail!` takes it:
    /// where a `try` took it, or the run's result (it left the run, whose activations are those
    /// above `floor`).
    pub(super) fn machine_fail(&mut self, at: Resume, site: u32, flow: Flow, floor: usize) -> Result<Resume, Exec<Value>> {
        match self.propagate(at.code, at.base, site, flow, floor, at.captured) {
            Thrown::Caught { code, base, pc, captured } => Ok(Resume { code, base, captured, pc }),
            Thrown::Out(flow) => Err(Err(flow)),
        }
    }

    /// `Ret`'s (`RetNull`'s: `src` is `NONE`) case above the run's floor: the result made and
    /// the activation ended as `vm_loop`'s `Ret` does them. Where the caller goes on.
    #[inline(always)]
    pub(super) fn machine_return(&mut self, code: &Code, base: usize, src: u16, captured: *const Env) -> Resume {
        let v = if src == NONE {
            Value::Null
        } else if let Some(n) = self.peek_reg_int(base, src) {
            if src >= code.nlocals {
                self.forget_reg(base + src as usize);
            }
            Value::Int(n)
        } else {
            self.get(code, base, src)
        };
        let a = self.end_call_of(code, base, captured);
        self.give_result(&a, v);
        Resume { code: a.code, base: a.base, captured: a.captured, pc: a.pc as usize }
    }

    /// `machine_return` for the VM's loop (`RetFramed`), which it must stay out of.
    #[inline(never)]
    fn return_framed(&mut self, code: &Code, base: usize, src: u16, captured: *const Env) -> Resume {
        self.machine_return(code, base, src, captured)
    }

    /// A call's result into its caller's register, the callee let go of as `Ret` lets go of it.
    fn give_result(&mut self, a: &Activation, v: Value) {
        let callee = self.take_callee(a.base + a.f as usize);
        if a.f != a.dst {
            drop(callee);
            self.put(a.base + a.dst as usize, v);
        } else {
            self.put(a.base + a.dst as usize, v);
            drop(callee);
        }
    }

    /// The VM finishing a compiled call machine code made, from op `at.pc` of its code (5.13):
    /// its own loop, whose floor is this call's activation, so its `Ret` gives the result here;
    /// the activation then ends as `Ret` ends it above a floor, or an error goes on through the
    /// callers down to the run's `floor` as `propagate` takes it. Where to go on, or the run's
    /// result (an error that left it).
    pub(super) fn machine_finish(&mut self, at: Resume, floor: usize) -> Result<Resume, Exec<Value>> {
        // SAFETY: the code and frame chain are held by the call's callee value (5.12).
        let (code, captured) = unsafe { (&*at.code, &*at.captured) };
        let r = self.vm_loop(code, at.base, captured, at.pc);
        let a = self.end_call_of(code, at.base, at.captured);
        match r {
            Ok(v) => {
                self.give_result(&a, v);
                Ok(Resume { code: a.code, base: a.base, captured: a.captured, pc: a.pc as usize })
            }
            Err(flow) => {
                drop(self.reg(a.base + a.f as usize).take());
                match self.propagate(a.code, a.base, a.site, flow, floor, a.captured) {
                    Thrown::Caught { code, base, pc, captured } => Ok(Resume { code, base, captured, pc }),
                    Thrown::Out(flow) => Err(Err(flow)),
                }
            }
        }
    }

    /// One more compiled call made from compiled code: `enter`'s checks, its stack counted
    /// (`VM_FRAME`). It pushes no record: its activation is the record (5.8).
    #[inline]
    fn enter_compiled(&mut self, code: &Code, site: u32, stack_used: usize) -> Exec<()> {
        if self.active_calls() >= super::MAX_CALLS {
            let at = code.sites[site as usize].span;
            return self.fail_at("RecursionError", format!("maximum call depth ({}) exceeded", super::MAX_CALLS), at);
        }
        // `guard`, with the native stack this loop runs on measured once: calls made in the loop
        // use none of it.
        if stack_used + (self.vm.depth() + 1) * VM_FRAME > self.stack_limit {
            return self.stack_exhausted(code.sites[site as usize].span);
        }
        Ok(())
    }

    /// The compiled calls made from compiled code that are in progress, innermost last: how many
    /// records were below each, its callee's name and its call's site (5.9's trace).
    pub(super) fn activations(&self) -> impl DoubleEndedIterator<Item = (usize, &Rc<str>, Span)> {
        self.vm.frames.iter().map(|a| {
            let (_, _, name) = closure(self.vm.regs[a.base + a.f as usize].as_ref().expect("a callee"));
            // SAFETY: the caller's code outlives its activation, as in `run_code`.
            let at = unsafe { &*a.code }.sites[a.site as usize].span;
            (a.calls_at as usize, name, at)
        })
    }

    /// A compiled call made from compiled code ending (its result or its error on the way): as
    /// `run_window` ends one. The caller's activation comes back; its callee register goes next
    /// (the result replaces it, or the error clears it), as the walker drops its copy.
    #[inline(always)]
    fn end_activation(&mut self, code: &Code, base: usize) -> Activation {
        let a = self.vm.frames.pop().expect("an activation");
        env::leave_registers(&mut self.vm.regs[base..base + code.fn_scope_len as usize]);
        self.vm.top = base;
        a
    }

    /// `end_activation` of framed code's call too, which ran in the frame whose handle is `captured`
    /// (`enter_framed`): the frame left as the walker leaves it.
    #[inline(always)]
    fn end_call_of(&mut self, code: &Code, base: usize, captured: *const Env) -> Activation {
        if code.framed { self.end_framed(code, base, captured) } else { self.end_activation(code, base) }
    }

    #[inline(never)]
    fn end_framed(&mut self, code: &Code, base: usize, captured: *const Env) -> Activation {
        let a = self.vm.frames.pop().expect("an activation");
        // SAFETY: `lend` put the handle there for this call, which ends here.
        let frame = unsafe { std::ptr::read(captured) };
        env::put_values_not_in(&frame, &mut self.vm.regs, base, &code.scopes[0].consts, &code.in_frame);
        self.vm.top = base;
        env::leave(frame);
        a
    }

    /// A `Call` that isn't of a compiled callee with exactly its arguments: where it goes on once its activation is
    /// pushed, and each argument's parameter when it leaves some out (`enter_filled`); `None`, nothing changed, for a
    /// call `call_prepared` makes.
    #[inline(never)]
    pub(super) fn enter_prepared(&mut self, at: Resume, f: u16, dst: u16, argc: u16, site: u32, stack_used: usize) -> Option<(Resume, Option<[u8; super::MAX_DIRECT]>)> {
        let Some(Value::Func(c)) = self.reg_ref(at.base + f as usize) else { return None };
        match &**c {
            Callable::Closure { decl, .. } if decl.params.len() == argc as usize => self.enter_framed(at, f, dst, argc, site, stack_used).map(|next| (next, None)),
            Callable::Closure { .. } => self.enter_filled(at, f, dst, argc, None, site, stack_used).map(|(next, to)| (next, Some(to))),
            _ => None,
        }
    }

    /// `Call` of framed code that `Prep` made the frame for: its arguments in the frame, or in a window
    /// above the caller's, its activation pushed. Where it goes on; `None`, nothing changed, for
    /// any other call, and one too deep, which `call_prepared` refuses.
    fn enter_framed(&mut self, at: Resume, f: u16, dst: u16, argc: u16, site: u32, stack_used: usize) -> Option<Resume> {
        if !matches!(self.vm.preps.last(), Some(Prep { kind: PrepKind::Frame(_), target: None })) {
            return None;
        }
        // SAFETY: the callee stays in `f` until the call ends, and holds its declaration.
        let decl: &FuncDecl = unsafe { &*Rc::as_ptr(closure(self.reg_ref(at.base + f as usize).as_ref().expect("a callee")).0) };
        let callee = code(decl).filter(|c| c.framed)?;
        if self.active_calls() >= super::MAX_CALLS || stack_used + (self.vm.depth() + 1) * VM_FRAME > self.stack_limit {
            return None;
        }
        let Some(Prep { kind: PrepKind::Frame(frame), .. }) = self.vm.preps.pop() else { unreachable!("looked at above") };
        let base = self.window(callee.nregs);
        match &decl.body {
            FuncBody::Block(b) if !b.funcs.is_empty() => {
                self.hoist(b.funcs.iter().map(|&i| &b.stmts[i]), &frame);
                env::take_values_not_in(&frame, &mut self.vm.regs, base, &callee.in_frame);
            }
            _ => env::window_at(&frame, &self.vm.regs, base),
        }
        for i in 0..argc as usize {
            let v = self.take_reg(at.base + f as usize + 1 + i);
            if callee.in_frame[i] {
                declare_at(&frame, i as u32, v.expect("an argument"), false);
            } else {
                *self.reg(base + i) = v;
            }
        }
        let calls_at = self.calls.len() as u32;
        self.vm.frames.push(Activation { code: at.code, base: at.base, pc: at.pc as u32, calls_at, captured: at.captured, f, dst, site });
        Some(Resume { code: callee, base, captured: env::lend(frame), pc: 0 })
    }

    /// A call made from compiled code that names arguments (`args`) or leaves parameters out (`filled`): its window
    /// filled, its activation pushed. Where it goes on, and each argument's parameter; `None`, nothing changed, for any
    /// other call, one too deep, and one from machine code to a callee without any, which are `call_named`'s or
    /// `call_prepared`'s.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn enter_filled(&mut self, at: Resume, f: u16, dst: u16, argc: u16, args: Option<&[Arg]>, site: u32, stack_used: usize) -> Option<(Resume, [u8; super::MAX_DIRECT])> {
        let Filled { env, code, to, .. } = filled(self.reg_ref(at.base + f as usize).as_ref().expect("a callee"), argc, args)?;
        // SAFETY: the callee stays in `f` until the call ends, and holds both.
        let (captured, callee): (*const Env, &Code) = (env, unsafe { &*(code as *const Code) });
        let on = |c: &Code| c.machine.as_ref().is_some_and(|m| m.on());
        // SAFETY: the caller's code is held by its own caller (5.12).
        if on(unsafe { &*at.code }) && !on(callee) {
            return None;
        }
        if self.active_calls() >= super::MAX_CALLS || stack_used + (self.vm.depth() + 1) * VM_FRAME > self.stack_limit {
            return None;
        }
        let window = self.window(callee.nregs);
        debug_assert!(above(at, window), "as in `machine_call`");
        for (i, &p) in to[..argc as usize].iter().enumerate() {
            self.vm.regs.swap(at.base + f as usize + 1 + i, window + p as usize);
        }
        self.fill(callee, window);
        env::made(callee.fn_scope_len as usize + 1);
        let calls_at = self.calls.len() as u32;
        self.vm.frames.push(Activation { code: at.code, base: at.base, pc: at.pc as u32, calls_at, captured: at.captured, f, dst, site });
        Some((Resume { code: callee, base: window, captured, pc: 0 }, to))
    }

    /// An error at `site`: what this activation unwinds through, then each compiled call this
    /// loop made ends and its caller unwinds from its call's site, down to the loop's entry.
    #[cold]
    #[inline(never)]
    pub(super) fn propagate(&mut self, code: *const Code, base: usize, site: u32, flow: Flow, floor: usize, captured: *const Env) -> Thrown {
        // SAFETY: as in `run_code`.
        let mut flow = match self.unwind(unsafe { &*code }, base, site, flow) {
            Unwound::Caught(pc) => return Thrown::Caught { code, base, pc: pc as usize, captured },
            Unwound::Out(flow) => flow,
        };
        let (mut code, mut base, mut captured) = (code, base, captured);
        while self.vm.frames.len() > floor {
            // SAFETY: as in `run_code`; the callee's code is not used after its value goes.
            let a = self.end_call_of(unsafe { &*code }, base, captured);
            drop(self.reg(a.base + a.f as usize).take());
            code = a.code;
            base = a.base;
            captured = a.captured;
            flow = match self.unwind(unsafe { &*code }, base, a.site, flow) {
                Unwound::Caught(pc) => return Thrown::Caught { code, base, pc: pc as usize, captured: a.captured },
                Unwound::Out(flow) => flow,
            };
        }
        Thrown::Out(flow)
    }

    /// Run `code` in the window at `base`, its parameters in place; the caller leaves the
    /// function scope (5.12): as machine code when it has some (5.13), else on the VM.
    #[inline]
    pub(super) fn run_code(&mut self, code: &Code, base: usize, captured: &Env) -> Exec<Value> {
        #[cfg(debug_assertions)]
        let before = self.vm.pending();
        let r = match code.machine.as_ref().filter(|m| m.entered()) {
            Some(m) => self.run_machine(m, code, base, captured),
            None => self.vm_loop(code, base, captured, 0),
        };
        #[cfg(debug_assertions)]
        assert_eq!(self.vm.pending(), before, "a run ends what it began");
        r
    }

    /// `Bin`, `BinI`, `JumpCmp`, `JumpCmpI` on two strings (a comparison) or on two numbers, one of
    /// them a float (two ints are the stencils' own), where `ops::binop` can't fail: the VM's result, its temporaries moved
    /// out as the VM's `get` moves them (5.13). 1 done, 2 done with the jump taken, 0 nothing done
    /// (the VM's code for the op then runs, its errors included).
    pub(super) fn machine_num(&mut self, code: &Code, base: usize, op: Op) -> u64 {
        let (bop, a, b, imm, dst) = match op {
            Op::Bin { op, dst, a, b, .. } => (op, a, b, None, Some(dst)),
            Op::BinI { op, dst, a, imm, .. } => (op, a, NONE, Some(imm), Some(dst)),
            Op::JumpCmp { op, a, b, .. } => (op, a, b, None, None),
            Op::JumpCmpI { op, a, imm, .. } => (op, a, NONE, Some(imm), None),
            _ => return 0,
        };
        // Two strings compared (`ops::eq`, `ops::order`): by their bytes, which is by code point.
        if imm.is_none() {
            if let (Some(Value::Str(x)), Some(Value::Str(y))) = (self.reg_ref(base + a as usize), self.reg_ref(base + b as usize)) {
                let yes = match bop {
                    BinOp::Eq => x == y,
                    BinOp::Ne => x != y,
                    BinOp::Lt => x < y,
                    BinOp::Le => x <= y,
                    BinOp::Gt => x > y,
                    BinOp::Ge => x >= y,
                    _ => return 0,
                };
                for r in [a, b] {
                    if r >= code.nlocals {
                        drop(self.take_reg(base + r as usize));
                    }
                }
                return match dst {
                    Some(d) => {
                        self.put(base + d as usize, Value::Bool(yes));
                        1
                    }
                    None if yes => 1,
                    None => 2,
                };
            }
        }
        // A number read in place: a float, or an int (as `ops`' `num` reads it).
        #[derive(Clone, Copy)]
        enum N {
            I(i64),
            F(f64),
        }
        let read = |v: &Option<Value>| match v {
            Some(Value::Int(n)) => Some(N::I(*n)),
            Some(Value::Float(x)) => Some(N::F(*x)),
            _ => None,
        };
        let Some(x) = read(self.reg_ref(base + a as usize)) else { return 0 };
        let y = match imm {
            Some(n) => N::I(n as i64),
            None => match read(self.reg_ref(base + b as usize)) {
                Some(y) => y,
                None => return 0,
            },
        };
        let f = |n: N| match n {
            N::I(i) => i as f64,
            N::F(x) => x,
        };
        let (p, q) = (f(x), f(y));
        // `ops::binop` on numbers, one a float, where it can't fail: arithmetic as floats,
        // comparisons as `ops::order` and `ops::eq` make them (an int and a float exactly).
        let order = || match (x, y) {
            (N::F(x), N::F(y)) => x.partial_cmp(&y),
            (N::I(i), N::F(f)) => ops::cmp_int_float(i, f),
            (N::F(f), N::I(i)) => ops::cmp_int_float(i, f).map(std::cmp::Ordering::reverse),
            (N::I(_), N::I(_)) => unreachable!("only `/` takes two ints"),
        };
        let equal = || match (x, y) {
            (N::F(x), N::F(y)) => x == y,
            (N::I(i), N::F(f)) | (N::F(f), N::I(i)) => ops::int_float_eq(i, f),
            (N::I(_), N::I(_)) => unreachable!("only `/` takes two ints"),
        };
        // Two ints are the stencils' (their overflow the VM's), but `/` of two ints is a float.
        if let (N::I(_), N::I(_)) = (x, y) {
            if bop != BinOp::Div {
                return 0;
            }
        }
        use std::cmp::Ordering::{Equal, Greater, Less};
        let r: Result<f64, bool> = match bop {
            BinOp::Add => Ok(p + q),
            BinOp::Sub => Ok(p - q),
            BinOp::Mul => Ok(p * q),
            BinOp::Div if q != 0.0 => Ok(p / q),
            BinOp::Rem if q != 0.0 => Ok(ops::floor_rem_float(p, q)),
            BinOp::Pow if !(p == 0.0 && q < 0.0) => Ok(p.powf(q)),
            BinOp::Eq => Err(equal()),
            BinOp::Ne => Err(!equal()),
            BinOp::Lt => Err(order() == Some(Less)),
            BinOp::Gt => Err(order() == Some(Greater)),
            BinOp::Le => Err(matches!(order(), Some(Less | Equal))),
            BinOp::Ge => Err(matches!(order(), Some(Greater | Equal))),
            _ => return 0,
        };
        if a >= code.nlocals {
            self.forget_reg(base + a as usize);
        }
        if imm.is_none() && b >= code.nlocals {
            self.forget_reg(base + b as usize);
        }
        match (dst, r) {
            (Some(d), Ok(z)) => {
                // In place over a float (a loop's `s = s + x`), as `put` otherwise.
                match self.reg(base + d as usize) {
                    Some(Value::Float(old)) => *old = z,
                    _ => self.put(base + d as usize, Value::Float(z)),
                }
                1
            }
            (Some(d), Err(yes)) => {
                self.put(base + d as usize, Value::Bool(yes));
                1
            }
            (None, Err(true)) => 1,
            (None, Err(false)) => 2,
            (None, Ok(_)) => unreachable!("a comparison"),
        }
    }

    /// One op as the VM runs it (`op_arms!`), for machine code (5.13): an op it has no stencil
    /// for, or one whose stencil doesn't take its operands (a float's `+`, a string's `==`). Inlined
    /// into each op's own helper (machine.rs `helper`), where only that op's arm is left of it; a
    /// debug build, which wouldn't trim the copies (15 MB of them), keeps one.
    #[cfg_attr(not(debug_assertions), inline(always))]
    pub(super) fn machine_op(&mut self, code: &Code, base: usize, captured: &Env, op: Op, flow_out: &mut Option<Flow>) -> OpEnd {
        macro_rules! fail {
            ($site:expr, $flow:expr) => {{
                *flow_out = Some($flow);
                return OpEnd::Fail($site);
            }};
        }
        macro_rules! check {
            ($site:expr, $r:expr) => {
                match $r {
                    Ok(v) => v,
                    Err(flow) => fail!($site, flow),
                }
            };
        }
        macro_rules! next {
            () => {
                return OpEnd::Next
            };
        }
        macro_rules! jump {
            ($to:expr) => {
                return OpEnd::Jump($to)
            };
        }
        macro_rules! out {
            ($flow:expr) => {{
                *flow_out = Some($flow);
                return OpEnd::Out;
            }};
        }
        op_arms!(self, op, code, base, captured, {
            Op::Jump { .. } | Op::Call { .. } | Op::Ret { .. } | Op::RetNull | Op::RetFramed { .. } => unreachable!("the loop's own op"),
        });
        OpEnd::Next
    }

    /// The VM's dispatch loop from `run`'s op on, to the code's result (machine code hands it the
    /// rest of a run this way, 5.13): a function of its own, so what is around it can change
    /// without changing how the loop is compiled. Nothing in it may change for machine code: in a
    /// function this big, one more value held through the loop moves its registers around and
    /// costs every op.
    #[inline(never)]
    pub(super) fn vm_loop(&mut self, code: &Code, base: usize, captured: &Env, pc: usize) -> Exec<Value> {
        // Compiled calls made from here run in this loop: `frames` above `floor` are theirs.
        let floor = self.vm.frames.len();
        let stack_used = self.stack_base.saturating_sub(super::stack_here());
        let mut code_at: *const Code = code;
        let mut base = base;
        let mut captured_at: *const Env = captured;
        let mut pc = pc;
        macro_rules! fail {
            ($site:expr, $flow:expr) => {{
                let flow = $flow;
                match self.propagate(code_at, base, $site, flow, floor, captured_at) {
                    Thrown::Out(flow) => return Err(flow),
                    // A `try` here, or in a caller in this loop, took it: on from its handler.
                    Thrown::Caught { code: c, base: b, pc: p, captured: e } => {
                        code_at = c;
                        base = b;
                        pc = p;
                        captured_at = e;
                        continue;
                    }
                }
            }};
        }
        macro_rules! check {
            ($site:expr, $r:expr) => {
                match $r {
                    Ok(v) => v,
                    Err(flow) => fail!($site, flow),
                }
            };
        }
        // `op_arms!`'s ways on: the next op, a jump, out of the loop.
        macro_rules! next {
            () => {
                continue
            };
        }
        macro_rules! jump {
            ($to:expr) => {{
                pc = $to as usize;
                continue;
            }};
        }
        macro_rules! out {
            ($flow:expr) => {
                return Err($flow)
            };
        }
        loop {
            // SAFETY: the code and the frame chain belong to a callee value that this call's
            // caller holds (an `Activation`, or the walker's caller) until the call ends.
            let code: &Code = unsafe { &*code_at };
            let captured: &Env = unsafe { &*captured_at };
            // SAFETY: jump targets are within `ops`, and the last op returns (checked when built).
            let op = unsafe { *code.ops.get_unchecked(pc) };
            pc += 1;
            op_arms!(self, op, code, base, captured, {
                Op::Jump { to } => pc = to as usize,
                Op::Call { dst, f, argc, site } => {
                    let fv = self.reg_ref(base + f as usize).as_ref().expect("a callee");
                    if let Some(callee) = window_code(fv, argc) {
                        // A compiled callee: its window above this one, and on in this loop. The
                        // callee value stays in `f` until the call ends: it owns the code and
                        // the frame chain the call runs with.
                        let callee_code: *const Code = callee;
                        let (_, callee_env, _) = closure(fv);
                        let callee_env: *const Env = callee_env;
                        // SAFETY: as for `code` above.
                        let nregs = unsafe { &*callee_code }.nregs;
                        let window = self.window(nregs);
                        for i in 0..argc as usize {
                            let v = self.take_reg(base + f as usize + 1 + i);
                            *self.reg(window + i) = v;
                        }
                        if let Err(flow) = self.enter_compiled(code, site, stack_used) {
                            env::empty_registers(&mut self.vm.regs[window..window + nregs as usize]);
                            self.vm.top = window;
                            drop(self.reg(base + f as usize).take());
                            fail!(site, flow)
                        }
                        let calls_at = self.calls.len() as u32;
                        self.vm.frames.push(Activation { code: code_at, base, pc: pc as u32, calls_at, captured: captured_at, f, dst, site });
                        code_at = callee_code;
                        captured_at = callee_env;
                        base = window;
                        pc = 0;
                        continue;
                    }
                    let here = Resume { code: code_at, base, captured: captured_at, pc };
                    if let Some((next, _)) = self.enter_prepared(here, f, dst, argc, site, stack_used) {
                        code_at = next.code;
                        captured_at = next.captured;
                        base = next.base;
                        pc = 0;
                        continue;
                    }
                    let prep = self.popped(base + f as usize, argc);
                    let v = check!(site, self.call_prepared(code, base, f, argc, site, prep));
                    self.put(base + dst as usize, v);
                }
                Op::Ret { src } => {
                    if self.vm.frames.len() == floor {
                        // Out of the loop: an int made in the result itself (one built on the
                        // stack and copied out is read back wider than it was written: a stall).
                        if let Some(n) = self.peek_reg_int(base, src) {
                            if src >= code.nlocals {
                                self.forget_reg(base + src as usize);
                            }
                            return Ok(Value::Int(n));
                        }
                        return Ok(self.get(code, base, src));
                    }
                    if let Some(n) = self.peek_reg_int(base, src) {
                        // An int made in its new register, as above.
                        if src >= code.nlocals {
                            self.forget_reg(base + src as usize);
                        }
                        let a = self.end_activation(code, base);
                        code_at = a.code;
                        captured_at = a.captured;
                        base = a.base;
                        pc = a.pc as usize;
                        let callee = self.take_callee(base + a.f as usize);
                        if a.f != a.dst {
                            drop(callee);
                            self.put(base + a.dst as usize, Value::Int(n));
                        } else {
                            self.put(base + a.dst as usize, Value::Int(n));
                            drop(callee);
                        }
                        continue;
                    }
                    let v = self.get(code, base, src);
                    let a = self.end_activation(code, base);
                    code_at = a.code;
                    captured_at = a.captured;
                    base = a.base;
                    pc = a.pc as usize;
                    let callee = self.take_callee(base + a.f as usize);
                    if a.f != a.dst {
                        drop(callee);
                        self.put(base + a.dst as usize, v);
                    } else {
                        self.put(base + a.dst as usize, v);
                        drop(callee);
                    }
                }
                Op::RetFramed { src } => {
                    if self.vm.frames.len() == floor {
                        return Ok(if src == NONE { Value::Null } else { self.get(code, base, src) });
                    }
                    let next = self.return_framed(code, base, src, captured_at);
                    code_at = next.code;
                    captured_at = next.captured;
                    base = next.base;
                    pc = next.pc;
                }
                Op::RetNull => {
                    if self.vm.frames.len() == floor {
                        return Ok(Value::Null);
                    }
                    let a = self.end_activation(code, base);
                    code_at = a.code;
                    captured_at = a.captured;
                    base = a.base;
                    pc = a.pc as usize;
                    let callee = self.take_callee(base + a.f as usize);
                    if a.f != a.dst {
                        drop(callee);
                        self.put(base + a.dst as usize, Value::Null);
                    } else {
                        self.put(base + a.dst as usize, Value::Null);
                        drop(callee);
                    }
                }
            });
        }
    }

    /// `for`'s iterable taken apart as `exec_for_in` takes it (5.8): a snapshot of a list's or a
    /// dict's items, a text's characters, a worker's iterator; else its errors.
    fn iter_start(&mut self, v: Value, e: &Expr, first: &Name, second: Option<&Name>) -> Exec<IterState> {
        if matches!(v, Value::Handle(_) | Value::List(_)) && second.is_some() && super::pairs_call(e).is_some() {
            return Err(self.pairs_error(e, first, second));
        }
        let mut items = Items::of(Vec::new(), false);
        let it = match &v {
            Value::List(l) => {
                items = Items::of(l.borrow().clone(), false);
                Iter::Items
            }
            Value::Dict(d) => {
                let d = d.borrow();
                let mut all = Vec::with_capacity(2 * d.len());
                for (k, v) in d.iter() {
                    all.push(Value::Str(k.clone().into()));
                    all.push(v.clone());
                }
                items = Items::of(all, true);
                Iter::Items
            }
            Value::Str(_) => Iter::Str { at: 0, i: 0 },
            Value::Bytes(_) => Iter::Bytes { i: 0 },
            Value::Handle(h) => {
                let (it, mapping) = self.handle_iter(h, second.is_some(), e.span)?;
                Iter::Handle { batch: Vec::new().into_iter(), it, mapping, done: false, index: 0 }
            }
            other => return Err(self.cannot_iterate(other, e)),
        };
        Ok(IterState { items, it, value: v })
    }

    /// `IterNext` over a range, a list, a dict or a text, each variable written straight into its register
    /// (built apart and copied, the copy waits for the parts to be written). `None`: another
    /// iterable, nothing done; `Some(false)`: the end.
    #[inline(always)]
    fn iter_next_fast(&mut self, a: usize, keep: usize, two: bool) -> Option<bool> {
        let st = self.vm.iters.last_mut().expect("a loop");
        let item = a + usize::from(two);
        match &mut st.it {
            Iter::Range { x, step, i, count } => {
                if *i >= *count {
                    return Some(false);
                }
                // The count is a u64, as the walker's: range(MIN, MAX) has 2^64 - 1 items (5.8).
                let (n, v) = (*i as i64, *x as i64);
                *i += 1;
                *x += *step;
                if two {
                    self.put(a, Value::Int(n));
                }
                self.put(item, Value::Int(v));
            }
            Iter::Items if st.items.pairs == 0 => {
                let Some(v) = st.items.next() else { return Some(false) };
                let n = st.items.i;
                st.items.i += 1;
                if !matches!(v, Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_)) {
                    // The loop's own copy, let go of after the iteration's scope.
                    self.put(keep + usize::from(two), v.clone());
                }
                if two {
                    self.put(a, Value::Int(n));
                }
                self.put(item, v);
            }
            Iter::Str { at, i } => {
                let Value::Str(s) = &st.value else { unreachable!("a text's iteration") };
                let Some(ch) = s[*at..].chars().next() else { return Some(false) };
                let n = *i;
                *at += ch.len_utf8();
                *i += 1;
                if two {
                    self.put(a, Value::Int(n));
                }
                self.put(item, Value::Str(crate::runtime::value::Str::char(ch)));
            }
            Iter::Items => {
                let Some(k) = st.items.next() else { return Some(false) };
                let v = st.items.next().expect("a key's value");
                // The loop's own copies, and the value it holds besides its one variable.
                if two {
                    self.put(keep, k.clone());
                    self.put(keep + 1, v.clone());
                    self.put(a, k);
                    self.put(a + 1, v);
                } else {
                    self.put(keep + 2, v);
                    self.put(keep, k.clone());
                    self.put(a, k);
                }
            }
            _ => return None,
        }
        Some(true)
    }

    /// The loop's next variables, as `exec_for_in` and `for_handle` make them: the first (and
    /// the second, with `two`), whether the walker keeps copies of them (`item_iteration`), and
    /// what its loop holds besides until the iteration ends.
    #[allow(clippy::type_complexity)]
    fn iter_next(&mut self, two: bool, at: Span) -> Exec<Option<(Value, Option<Value>, bool, Option<Value>)>> {
        let pair = |a: Value, b: Value| if two { (a, Some(b)) } else { (b, None) };
        loop {
            let st = self.vm.iters.last_mut().expect("a loop");
            let item = match &mut st.it {
                Iter::Items | Iter::Range { .. } | Iter::Str { .. } => unreachable!("iter_next_fast's"),
                Iter::Bytes { i } => {
                    let Value::Bytes(bytes) = &st.value else { unreachable!("bytes' iteration") };
                    let Some(&byte) = bytes.get(*i) else { return Ok(None) };
                    let (a, b) = pair(Value::Int(*i as i64), Value::Int(byte as i64));
                    *i += 1;
                    return Ok(Some((a, b, false, None)));
                }
                Iter::Handle { batch, it, done, .. } => match batch.next() {
                    Some(item) => item,
                    None if *done => return Ok(None),
                    None => {
                        let it = it.clone();
                        let (items, last) = self.handle_next(&it, at)?;
                        if let Some(IterState { it: Iter::Handle { batch, done, .. }, .. }) = self.vm.iters.last_mut() {
                            *batch = items.into_iter();
                            *done = last;
                        }
                        continue;
                    }
                },
            };
            // A worker's item: a mapping gives [key, value] pairs (11.4).
            let st = self.vm.iters.last_mut().expect("a loop");
            let (Iter::Handle { mapping, index, .. }, Value::Handle(h)) = (&mut st.it, &st.value) else { unreachable!("a handle's iteration") };
            let mapped = *mapping;
            let vars = if mapped {
                let (k, v) = match &item {
                    Value::List(p) if p.borrow().len() == 2 => {
                        let p = p.borrow();
                        (p[0].clone(), p[1].clone())
                    }
                    _ => {
                        let msg = format!("language '{}' sent a mapping item that is not a pair", h.tag);
                        drop(item);
                        return self.fail_at("ProtocolError", msg, at);
                    }
                };
                // The pair stays held, as `for_handle`'s `item`, until the iteration ends.
                (k, two.then_some(v), Some(item))
            } else if two {
                (Value::Int(*index), Some(item), None)
            } else {
                (item, None, None)
            };
            *index += 1;
            return Ok(Some((vars.0, vars.1, true, vars.2)));
        }
    }

    /// An outer name's old value as `compound_slot` reads it before `op=`'s right side: an int
    /// in place, else a copy, else by name (its `NameError` as an assignment's).
    #[inline]
    fn compound_old(&mut self, code: &Code, base: usize, site: u32, captured: &Env, hops: u16, index: u16) -> Exec<Value> {
        if let Some(p) = env::read_int(captured, hops as u32, index as u32) {
            return Ok(Value::Int(p));
        }
        if let Some(v) = env::read(captured, hops as u32, index as u32) {
            return Ok(v);
        }
        let StmtKind::Assign { target: crate::syntax::ast::Target::Name(n, _), .. } = &code.sites[site as usize].node.stmt().kind else { unreachable!("an assignment's site") };
        self.name_lookup(code, base, site, captured, &n.text, n.span, true)
    }

    /// `op=`'s store on an outer name, both sides known: ints written in place unless they
    /// overflow (`compound_slot`), else `compound_env`.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn compound_store(&mut self, code: &Code, base: usize, site: u32, captured: &Env, (hops, index): (u16, u16), old: Value, rhs: Value) -> Exec<()> {
        let StmtKind::Assign { target: crate::syntax::ast::Target::Name(n, _), op: Some((op, op_span)), .. } = &code.sites[site as usize].node.stmt().kind else { unreachable!("an assignment's site") };
        if let (Value::Int(p), Value::Int(q)) = (&old, &rhs) {
            if let Some(r) = int_fast(*op, *p, *q) {
                return match env::write_int(captured, hops as u32, index as u32, r) {
                    Ok(()) => Ok(()),
                    Err(env::WriteError::Const) => self.fail_at("TypeError", format!("cannot assign to constant '{}'", n.text), n.span),
                    Err(env::WriteError::Empty(v)) => self.assign_named(code, base, site, captured, n, v),
                };
            }
        }
        self.compound_env(code, base, site, captured, (hops, index), n, (*op, *op_span), old, rhs)
    }

    /// `n op= rhs` on an outer name past the int fast path, as `compound` and `store` do it: a
    /// string grows in place where it can, else `old op rhs` is written (a constant's error; an
    /// empty slot by name); `old` and `rhs` go after the store.
    #[allow(clippy::too_many_arguments)]
    fn compound_env(&mut self, code: &Code, base: usize, site: u32, captured: &Env, (hops, index): (u16, u16), n: &Name, (op, op_span): (BinOp, Span), old: Value, rhs: Value) -> Exec<()> {
        let old = match super::in_place(op, old, &rhs, |s, piece| env::append_at(captured, hops as u32, index as u32, s, piece)) {
            Ok(()) => {
                drop(rhs);
                return Ok(());
            }
            Err(old) => old,
        };
        let new = match self.at(ops::binop(op, &old, &rhs), op_span) {
            Ok(v) => v,
            Err(flow) => {
                drop(old);
                drop(rhs);
                return Err(flow);
            }
        };
        let r = match env::write(captured, hops as u32, index as u32, new) {
            Ok(()) => Ok(()),
            Err(env::WriteError::Const) => self.fail_at("TypeError", format!("cannot assign to constant '{}'", n.text), n.span),
            Err(env::WriteError::Empty(v)) => self.assign_named(code, base, site, captured, n, v),
        };
        drop(old);
        drop(rhs);
        r
    }

    /// `x op y` past the int fast path: the walker's `binary_values`, with its null hint.
    #[cold]
    #[inline(never)]
    fn bin_slow(&mut self, code: &Code, site: u32, op: BinOp, x: Value, y: Value) -> Exec<Value> {
        let s = &code.sites[site as usize];
        match &s.node.expr().kind {
            ExprKind::Binary(_, span, a, b) => self.binary_values(op, *span, a, b, x, y),
            _ => unreachable!("a binary's site"),
        }
    }

    /// `r op= rhs` past the int fast path (5.3): as `compound_slot` and `compound` do it.
    #[inline(never)]
    fn compound_reg(&mut self, code: &Code, base: usize, site: u32, op: BinOp, r: u16, rhs: Value) -> Exec<()> {
        let s = &code.sites[site as usize];
        let op_span = s.span;
        let old = self.reg(base + r as usize).as_ref().expect("a declared local").clone();
        let old = match super::in_place(op, old, &rhs, |st, piece| env::grow(self.reg(base + r as usize).as_mut().expect("a declared local"), st, piece)) {
            Ok(()) => return Ok(()),
            Err(old) => old,
        };
        let new = self.at(ops::binop(op, &old, &rhs), op_span)?;
        let prev = self.reg(base + r as usize).replace(new);
        drop(prev);
        Ok(())
    }
}
