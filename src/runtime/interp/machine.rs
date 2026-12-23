//! Compiled code as machine code (INTERNALS 5.13): what each op's stencil is, the state machine
//! code shares with Rust, and the step that hands an op to the VM. The VM's ops stay the
//! definition: a stencil's fast path does what the VM's does for its common operands, and every
//! other case, and every other op, is the VM's own loop, which runs the rest of the run from that
//! op (`vm_loop`).

use super::vm::{Called, Code, Op, OpEnd, Resume, NONE};
use crate::runtime::env::Env;
use super::Interp;
use crate::runtime::builtins::BUILTINS;
use crate::runtime::env;
use crate::runtime::error::Exec;
use crate::runtime::jit::{self, Cache, Piece, Stencil, Vals};
use crate::runtime::methods;
use crate::runtime::value::Value;
use crate::syntax::ast::{BinOp, ExprKind, StmtKind, Target};

use crate::runtime::jit::stencils::*;

/// What machine code and Rust share (stencils.c's `St`): the first fields are the C side's.
#[repr(C)]
struct St {
    /// The running window's first register; Rust keeps it current after every helper.
    r: *mut Option<Value>,
    /// The op a step runs.
    pc: u64,
    step: extern "C" fn(&mut St) -> *const u8,
    made: *mut usize,
    ticks: *mut u32,
    gc_at: *const usize,
    leave: extern "C" fn(&mut St, u64, u64) -> u64,
    empty: extern "C" fn(&mut St, u64, u64) -> u64,
    env_get: extern "C" fn(&mut St, u64, u64, u64) -> u64,
    env_set: extern "C" fn(&mut St, u64, u64, u64) -> u64,
    cenv: extern "C" fn(&mut St, u64, u64, u64, u64) -> u64,
    ret: extern "C" fn(&mut St, u64) -> *const u8,
    prep: extern "C" fn(&mut St, u64, u64, *mut Cache) -> u64,
    prep_env: extern "C" fn(&mut St, u64, u64, u64, u64, *mut Cache) -> u64,
    call: extern "C" fn(&mut St, u64, u64, *mut Cache, *const u8) -> *const u8,
    /// The running code, its window, its frame chain; the activations below the run's, the
    /// records below them all, the depth a call may reach (5.9's two limits in one).
    code: *const Code,
    base: usize,
    captured: *const Env,
    floor: usize,
    calls_at: usize,
    depth_limit: usize,
    epoch: *const u64,
    /// The VM's own (`vm::Places`), and where machine code's activations go on (`jit::rets`).
    depth: *mut usize,
    top: *mut usize,
    regs: *const u8,
    regs_len: *const usize,
    frames: *const u8,
    frames_len: *mut usize,
    frames_cap: *const usize,
    rets: *mut *const u8,
    interrupted: *const bool,
    num: extern "C" fn(&mut St, u64) -> u64,
    /// `Str::chars` and `CharCache::known`.
    chars: *const Value,
    ascii: *const [usize; 2],
    find: extern "C" fn(&mut St, *const Option<Value>, *const Option<Value>) -> *mut Value,
    set_key: extern "C" fn(&mut St, *mut [Option<Value>; 3]) -> *mut Value,
    iters: *const u8,
    iters_len: *const usize,
    // Rust's own from here.
    interp: *mut Interp,
    /// The native stack the run began with, measured once, as `vm_loop` measures it.
    stack_used: usize,
    /// What the run came to: set when machine code leaves.
    result: Option<Exec<Value>>,
    /// A panic in a helper, resumed once machine code has left: it can't unwind through machine
    /// code (no unwind tables), and out of a C-convention function Rust aborts (6.5: a panic is
    /// exit 101, an abort a crash).
    panic: Option<Box<dyn std::any::Any + Send>>,
}

// stencils.c checks the same offsets of its `St`: the fields machine code reads come first.
const _: () = {
    use std::mem::offset_of;
    assert!(offset_of!(St, call) == 14 * 8 && offset_of!(St, code) == 15 * 8 && offset_of!(St, floor) == 18 * 8);
    assert!(offset_of!(St, epoch) == 21 * 8 && offset_of!(St, depth) == 22 * 8 && offset_of!(St, frames) == 26 * 8);
    assert!(offset_of!(St, rets) == 29 * 8 && offset_of!(St, num) == 31 * 8 && offset_of!(St, interp) == 38 * 8);
};

/// A helper's body, a panic in it kept in `st` (`failed` is returned then: the stencil goes to its
/// slow path, whose step sees the panic and leaves).
#[inline(always)]
fn guard<T>(st: &mut St, failed: T, body: impl FnOnce(&mut St) -> T) -> T {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(&mut *st))) {
        Ok(v) => v,
        Err(p) => {
            st.panic = Some(p);
            failed
        }
    }
}

/// A code's machine code, or `None`: machine code is off (another system, a layout the stencils
/// can't read, `V2_TEST_NO_JIT`) or it couldn't be made.
pub(super) fn make(code: &Code) -> Option<jit::Machine> {
    if jit::off() {
        return None;
    }
    make_on(code)
}

/// Every code gets machine code: each op has a stencil, or a call to its own helper (`helpers!`),
/// which costs what the VM's dispatch of it does (measured 2026-12-22). A run from Rust enters it
/// when it loops or makes calls, where machine code stays a while (`Machine::entered`).
fn make_on(code: &Code) -> Option<jit::Machine> {
    if !layout_ok() {
        return None;
    }
    let mut pieces: Vec<Piece> = code.ops.iter().enumerate().map(|(pc, op)| piece(code, pc, op)).collect();
    for pc in 0..pieces.len() {
        if let Some(p) = fused(code, &pieces, pc) {
            pieces[pc] = p;
        }
    }
    // Past the last loop's jump back, ops whose handing to the VM costs a run nothing.
    let tail = code.ops.iter().enumerate().filter(|&(pc, op)| jump_target(op).is_some_and(|to| to <= pc)).map(|(pc, _)| pc + 1).next_back();
    let calls = code.ops.iter().any(|op| matches!(op, Op::Call { .. }));
    jit::assemble(&pieces, tail.unwrap_or(code.ops.len()), tail.is_some() || calls || jit::all())
}

/// Whether the stencils can read V2's values, frames and the VM's vectors (`jit::layout`, and the
/// activations' vector like the others).
fn layout_ok() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| jit::layout().is_some_and(|l| super::vm::frames_vec_is(l.vec)))
}

/// Where an op may jump to.
fn jump_target(op: &Op) -> Option<usize> {
    match *op {
        Op::Jump { to } | Op::JumpIfNot { to, .. } | Op::JumpCmp { to, .. } | Op::JumpCmpI { to, .. } | Op::JumpIfFalsy { to, .. } | Op::JumpIfTruthy { to, .. } | Op::JumpIfNotNull { to, .. } | Op::JumpIfNull { to, .. } | Op::JumpNull { to, .. } | Op::CallField { to, .. } | Op::LoopLt { to, .. } | Op::IsRange { to, .. } | Op::IterNext { to, .. } => Some(to as usize),
        _ => None,
    }
}

/// The ops from `pc` on as one step, where a stencil does them: `Get` of a local and what follows it, its
/// item, an item of that one, a field, its length, or an item set; `Leave` and what follows it, the next
/// round of a range's loop. In the first op's place; when the step can't be done that op's own code runs
/// instead, and the ops after it, which keep their places (so a jump to one of them is as before).
fn fused(code: &Code, pieces: &[Piece], pc: usize) -> Option<Piece> {
    if let (Op::Leave { scope }, Some(Op::Inc { r }), Some(&Op::Jump { to })) = (&code.ops[pc], code.ops.get(pc + 1), code.ops.get(pc + 2)) {
        let to = to as usize;
        let s = &code.scopes[*scope as usize];
        let round = matches!(code.ops.get(to..to + 3), Some([Op::LoopLt { i, end, .. }, Op::Enter { scope: again }, Op::DeclareInt { r: var, from }])
            if i == r && *end == r + 1 && again == scope && *var == s.first && from == r);
        let stencil = *[&OP_ROUND_1, &OP_ROUND_2, &OP_ROUND_3, &OP_ROUND_4].get(s.layout.len().checked_sub(1)?)?;
        let v = Vals { b: pieces[to].vals.a, jump: to + 3, ..pieces[pc].vals };
        return round.then_some(Piece { stencil, vals: v, slow: Some(&OP_LEAVE) });
    }
    let Op::Get { dst, src } = code.ops[pc] else { return None };
    let local = |x: u16| x < code.nlocals;
    if !local(src) {
        return None;
    }
    let mut v = pieces[pc].vals;
    let step = |stencil: &'static Stencil, v: Vals| Some(Piece { stencil, vals: v, slow: Some(&OP_GET_FIRST) });
    if let Some(Op::Member { dst: o, .. }) = code.ops.get(pc + 1) {
        let m = pieces[pc + 1].vals;
        if *o != dst || m.k == 0 || m.hint == 0 {
            return None;
        }
        (v.k, v.hint, v.jump) = (m.k, m.hint, pc + 2);
        return step(&OP_LOCAL_MEMBER, v);
    }
    if let Some(Op::CallBuiltin { dst: o, index, argc: 1, .. }) = code.ops.get(pc + 1) {
        if *o + 1 != dst || BUILTINS[*index as usize].name != "len" {
            return None;
        }
        (v.b, v.jump) = (i64::from(*o) * 24, pc + 2);
        return step(&OP_LOCAL_LEN, v);
    }
    // An int in a local, plus a constant, or a constant, in the register `at` from op `pc` on.
    let index = |pc: usize, at: u16| {
        let (i, plus) = match *code.ops.get(pc)? {
            Op::Int { dst, v } if dst == at => return Some((None, i64::from(i32::try_from(v).ok()?))),
            Op::Get { dst, src } if dst == at => (src, 0),
            Op::BinI { op: BinOp::Add, dst, a, imm, .. } if dst == at => (a, i64::from(imm)),
            Op::BinI { op: BinOp::Sub, dst, a, imm, .. } if dst == at => (a, -i64::from(imm)),
            _ => return None,
        };
        (local(i) && i32::try_from(plus).is_ok()).then_some((Some(i64::from(i) * 24), plus))
    };
    let item = |pc: usize| matches!(code.ops.get(pc), Some(Op::Index { dst: o, k, .. }) if *o == dst && *k == dst + 1);
    let (i, plus) = index(pc + 1, dst + 1)?;
    v.imm = plus;
    if item(pc + 2) {
        v.jump = pc + 3;
        let Some(i) = i else { return step(&OP_LOCAL_ITEM_I, v) };
        v.b = i;
        if let (Some((Some(j), plus)), true) = (index(pc + 3, dst + 1), item(pc + 4)) {
            (v.n, v.imm2, v.jump) = (j, plus, pc + 5);
            return step(&OP_LOCAL_ITEM_2, v);
        }
        return step(&OP_LOCAL_ITEM, v);
    }
    if !matches!(code.ops.get(pc + 3), Some(Op::SetIndex { o, .. }) if *o == dst) {
        return None;
    }
    (v.b, v.jump) = (i?, pc + 4);
    match code.ops[pc + 2] {
        Op::Get { dst: x, src } if x == dst + 2 && local(src) => {
            v.n = i64::from(src) * 24;
            step(&OP_LOCAL_SET, v)
        }
        Op::Int { dst: x, v: n } if x == dst + 2 => {
            v.imm2 = i64::from(i32::try_from(n).ok()?);
            step(&OP_LOCAL_SET_I, v)
        }
        Op::Lit { dst: x, .. } if x == dst + 2 => {
            v.k = pieces[pc + 2].vals.k;
            step(&OP_LOCAL_SET_K, v)
        }
        _ => None,
    }
}

/// Op `pc`'s stencil and operands: a fast path where there is one, else the VM's step.
fn piece(code: &Code, pc: usize, op: &Op) -> Piece {
    let reg = |x: u16| i64::from(x) * 24;
    let temp = |x: u16| x >= code.nlocals;
    let mut v = Vals { pc: pc as i64, op: helper(op) as *const () as usize as i64, ..Vals::default() };
    // An op without a stencil: the VM's own code for it (7.4).
    let step = Piece { stencil: &OP_VM, vals: v, slow: None };
    // A stencil whose fast path can give the op to the VM's code for it; one that can't.
    let fast = |s: &'static Stencil, v: Vals| Piece { stencil: s, vals: v, slow: Some(&OP_VM) };
    let sure = |s: &'static Stencil, v: Vals| Piece { stencil: s, vals: v, slow: None };
    // One whose slow path is the VM's loop from there: a call too deep (its error is the loop's),
    // a panic in `Ret`'s or `Leave`'s helper.
    let loop_slow = |s: &'static Stencil, v: Vals| Piece { stencil: s, vals: v, slow: Some(&OP_STEP) };
    // One whose slow path does numbers with a float first; which operands are temporaries, as those
    // stencils read it.
    let numeric = |s: &'static Stencil, f: &'static Stencil, v: Vals| Piece { stencil: s, vals: v, slow: Some(f) };
    let temps = |a: u16, b: u16| i64::from(temp(a)) | i64::from(temp(b)) << 1;
    // The four stencils of an op on two registers: neither, a, b or both temporaries.
    let pick4 = |s: [&'static Stencil; 4], a: u16, b: u16| s[usize::from(temp(a)) | usize::from(temp(b)) << 1];
    let pick2 = |s: [&'static Stencil; 2], a: u16| s[usize::from(temp(a))];
    // `CompoundEnv*` on + - * (the operators `int_fast` does in place).
    let at = v;
    let cenv = |op: BinOp, hops: u16, index: u16, kind: i64, rhs: i64| {
        let k = match op {
            BinOp::Add => 0,
            BinOp::Sub => 1,
            BinOp::Mul => 2,
            _ => return step,
        };
        let v = Vals { a: i64::from(hops), b: i64::from(index), n: k | kind << 8, imm: rhs, ..at };
        Piece { stencil: &OP_CENV, vals: v, slow: Some(&OP_VM) }
    };
    match *op {
        Op::Int { dst, v: n } if i32::try_from(n).is_ok() => {
            v.d = reg(dst);
            v.imm = n;
            fast(&OP_INT, v)
        }
        Op::Move { dst, src } | Op::Declare { r: dst, src } | Op::Set { r: dst, src } => {
            v.d = reg(dst);
            v.a = reg(src);
            fast(&OP_MOVE, v)
        }
        Op::Get { dst, src } => {
            v.d = reg(dst);
            v.a = reg(src);
            fast(pick2([&OP_GET, &OP_GET_T], src), v)
        }
        Op::Dup { dst, src } => {
            v.d = reg(dst);
            v.a = reg(src);
            fast(&OP_GET, v)
        }
        Op::Index { dst, k, .. } => {
            v.d = reg(dst);
            v.b = reg(k);
            fast(&OP_INDEX, v)
        }
        Op::SetIndex { o, .. } => {
            v.d = reg(o);
            fast(&OP_SET_INDEX, v)
        }
        Op::IndexOld { o, .. } => {
            v.d = reg(o);
            fast(&OP_INDEX_OLD, v)
        }
        Op::CompoundIndex { o, site } => {
            let StmtKind::Assign { op: Some((op, _)), .. } = &code.sites[site as usize].node.stmt().kind else { return step };
            v.d = reg(o);
            let s: &'static Stencil = match op {
                BinOp::Add => &OP_CINDEX_ADD,
                BinOp::Sub => &OP_CINDEX_SUB,
                BinOp::Mul => &OP_CINDEX_MUL,
                BinOp::Div => &OP_CINDEX_DIV,
                _ => return step,
            };
            fast(s, v)
        }
        Op::Member { dst: o, site } | Op::SetMember { o, site } | Op::MemberOld { o, site } | Op::CompoundMember { o, site } => {
            let node = code.sites[site as usize].node;
            let (name, bop) = if let Op::Member { .. } = op {
                let ExprKind::Member { name, .. } = &node.expr().kind else { return step };
                (name, None)
            } else {
                let StmtKind::Assign { target: Target::Member(_, name), op, .. } = &node.stmt().kind else { return step };
                (name, op.map(|(op, _)| op))
            };
            v.d = reg(o);
            // The key's `Rc`, whose text is 16 bytes in (`dict_layout` checked it).
            v.k = (std::rc::Rc::as_ptr(&name.text) as *const u8 as usize - 16) as i64;
            v.hint = name.method.as_ptr() as usize as i64;
            let s: &'static Stencil = match (*op, bop) {
                (Op::Member { .. }, _) => &OP_MEMBER,
                (Op::SetMember { .. }, _) => &OP_SET_MEMBER,
                (Op::MemberOld { .. }, _) => &OP_MEMBER_OLD,
                (_, Some(BinOp::Add)) => &OP_CMEMBER_ADD,
                (_, Some(BinOp::Sub)) => &OP_CMEMBER_SUB,
                (_, Some(BinOp::Mul)) => &OP_CMEMBER_MUL,
                (_, Some(BinOp::Div)) => &OP_CMEMBER_DIV,
                _ => return step,
            };
            fast(s, v)
        }
        Op::PrepMethod { o, site, .. } | Op::CallMethod { o, site, .. } => {
            let ExprKind::Call { callee, .. } = &code.sites[site as usize].node.expr().kind else { return step };
            let ExprKind::Member { name, .. } = &callee.kind else { return step };
            v.d = reg(o);
            v.hint = name.method.as_ptr() as usize as i64;
            match *op {
                Op::PrepMethod { field: true, .. } => {
                    // As `Member`'s.
                    v.k = (std::rc::Rc::as_ptr(&name.text) as *const u8 as usize - 16) as i64;
                    fast(&OP_PREP_FIELD, v)
                }
                Op::CallMethod { argc: 1, npos: 1, .. } if &*name.text == "push" => {
                    v.imm = i64::from(super::vm::PUSH_AT);
                    fast(&OP_PUSH, v)
                }
                Op::CallMethod { argc: n @ (1 | 2), npos, plain: true, .. } if n == npos && &*name.text == "get" => {
                    v.n = i64::from(n);
                    v.imm = i64::from(super::vm::GET_AT);
                    fast(&OP_DICT_GET, v)
                }
                Op::PrepMethod { plain, .. } => {
                    v.n = i64::from(plain);
                    v.a = i64::from(methods::STR_KIND);
                    v.b = i64::from(methods::LIST_KIND);
                    fast(&OP_PREP_METHOD, v)
                }
                _ => step,
            }
        }
        Op::Lit { dst, k } => {
            v.d = reg(dst);
            v.k = &code.consts[k as usize] as *const Value as i64;
            fast(&OP_LIT, v)
        }
        // `/` and `**` have no int stencil.
        Op::Bin { op: BinOp::Pow, .. } | Op::BinI { op: BinOp::Pow, .. } => sure(&OP_NUM, v),
        Op::Bin { op: BinOp::Div, dst, a, b, .. } => {
            v.d = reg(dst);
            v.a = reg(a);
            v.b = reg(b);
            v.n = temps(a, b);
            sure(&OP_FDIV_RR, v)
        }
        Op::BinI { op: BinOp::Div, dst, a, imm, .. } => {
            v.d = reg(dst);
            v.a = reg(a);
            v.imm = i64::from(imm);
            v.n = temps(a, 0);
            sure(&OP_FDIV_RI, v)
        }
        Op::Bin { op, dst, a, b, .. } => {
            let Some(s) = bin_rr(op) else { return step };
            v.d = reg(dst);
            v.a = reg(a);
            v.b = reg(b);
            v.n = temps(a, b);
            numeric(pick4(s, a, b), float(op)[0], v)
        }
        Op::BinI { op, dst, a, imm, .. } => {
            let Some(s) = bin_ri(op) else { return step };
            v.d = reg(dst);
            v.a = reg(a);
            v.imm = i64::from(imm);
            v.n = temps(a, 0);
            numeric(pick2(s, a), float(op)[1], v)
        }
        Op::JumpCmp { op, a, b, to, .. } => {
            let Some(s) = jcmp_rr(op) else { return step };
            v.a = reg(a);
            v.b = reg(b);
            v.jump = to as usize;
            v.n = temps(a, b);
            numeric(pick4(s, a, b), jump_float(op)[0], v)
        }
        Op::JumpCmpI { op, a, imm, to, .. } => {
            let Some(s) = jcmp_ri(op) else { return step };
            v.a = reg(a);
            v.imm = i64::from(imm);
            v.jump = to as usize;
            v.n = temps(a, 0);
            numeric(pick2(s, a), jump_float(op)[1], v)
        }
        Op::Jump { to } => {
            v.jump = to as usize;
            sure(&OP_JUMP, v)
        }
        Op::Neg { dst, a, .. } => {
            v.d = reg(dst);
            v.a = reg(a);
            fast(pick2([&OP_NEG, &OP_NEG_T], a), v)
        }
        Op::Not { dst, a } => {
            v.d = reg(dst);
            v.a = reg(a);
            fast(pick2([&OP_NOT, &OP_NOT_T], a), v)
        }
        Op::JumpIfNot { c, to } => {
            v.a = reg(c);
            v.jump = to as usize;
            fast(&OP_JUMP_IF_NOT, v)
        }
        Op::JumpNull { c, when, to } => {
            v.a = reg(c);
            v.jump = to as usize;
            fast(pick2(if when { [&OP_JNULL, &OP_JNULL_T] } else { [&OP_JVALUE, &OP_JVALUE_T] }, c), v)
        }
        Op::IterNext { a, keep, two, .. } => {
            v.a = reg(a);
            v.b = reg(keep);
            v.n = std::mem::size_of::<super::vm::IterState>() as i64;
            fast(if two { &OP_ITER_NEXT_TWO } else { &OP_ITER_NEXT }, v)
        }
        Op::CallBuiltin { dst, index, argc, .. } => {
            v.d = reg(dst);
            let s = match (BUILTINS[index as usize].name, argc) {
                ("div", 2) => &OP_DIV,
                ("min", 2) => &OP_MIN,
                ("max", 2) => &OP_MAX,
                ("abs", 1) => &OP_ABS,
                _ => return step,
            };
            fast(s, v)
        }
        Op::LoopLt { i, end, to } => {
            v.a = reg(i);
            v.b = reg(end);
            v.jump = to as usize;
            sure(&OP_LOOP_LT, v)
        }
        Op::Inc { r } => {
            v.a = reg(r);
            sure(&OP_INC, v)
        }
        Op::DeclareInt { r, from } => {
            v.d = reg(r);
            v.a = reg(from);
            fast(&OP_DECLARE_INT, v)
        }
        Op::CompoundI { op, r, imm, .. } => {
            (v.a, v.d) = (reg(r), reg(r));
            v.imm = i64::from(imm);
            let s: &'static Stencil = match op {
                BinOp::Add => &OP_CADD_RI,
                BinOp::Sub => &OP_CSUB_RI,
                BinOp::Mul => &OP_CMUL_RI,
                BinOp::Div => return sure(&OP_FDIV_RI, v),
                _ => return step,
            };
            numeric(s, float(op)[1], v)
        }
        Op::Compound { op, r, rhs, .. } => {
            (v.a, v.d) = (reg(r), reg(r));
            v.b = reg(rhs);
            // The target is a variable: never moved out.
            v.n = temps(0, rhs) & 2;
            let s: [&'static Stencil; 2] = match op {
                BinOp::Add => [&OP_CADD_RR, &OP_CADD_RR_TB],
                BinOp::Sub => [&OP_CSUB_RR, &OP_CSUB_RR_TB],
                BinOp::Mul => [&OP_CMUL_RR, &OP_CMUL_RR_TB],
                BinOp::Div => return sure(&OP_FDIV_RR, v),
                _ => return step,
            };
            numeric(pick2(s, rhs), if op == BinOp::Add { &OP_APPEND } else { float(op)[0] }, v)
        }
        Op::Clear { r } => {
            v.a = reg(r);
            fast(&OP_CLEAR, v)
        }
        Op::EnvGet { dst, hops, index, .. } => {
            v.a = i64::from(hops);
            v.b = i64::from(index);
            v.d = i64::from(dst);
            fast(&OP_ENV_GET, v)
        }
        Op::EnvSet { hops, index, src, .. } => {
            v.a = i64::from(hops);
            v.b = i64::from(index);
            v.d = i64::from(src);
            fast(&OP_ENV_SET, v)
        }
        Op::CompoundOld { dst, hops, index, .. } => {
            v.a = i64::from(hops);
            v.b = i64::from(index);
            v.d = reg(dst);
            fast(&OP_COMPOUND_OLD, v)
        }
        Op::CompoundStore { old, hops, index, site } => {
            let StmtKind::Assign { op: Some((op, _)), .. } = &code.sites[site as usize].node.stmt().kind else { return step };
            v.a = i64::from(hops);
            v.b = i64::from(index);
            v.d = reg(old);
            let s: &'static Stencil = match op {
                BinOp::Add => &OP_CSTORE_ADD,
                BinOp::Sub => &OP_CSTORE_SUB,
                BinOp::Mul => &OP_CSTORE_MUL,
                BinOp::Div => &OP_CSTORE_DIV,
                _ => return step,
            };
            fast(s, v)
        }
        Op::CompoundEnvI { op, hops, index, imm, .. } => cenv(op, hops, index, CENV_IMM, i64::from(imm)),
        Op::CompoundEnvR { op, hops, index, rhs, .. } => cenv(op, hops, index, CENV_REG, i64::from(rhs)),
        Op::CompoundEnvN { op, hops, index, rh, ri, .. } => cenv(op, hops, index, CENV_NAME, i64::from(rh) << 16 | i64::from(ri)),
        Op::CallField { o, argc, to, .. } => {
            v.a = i64::from(o) + 1;
            v.n = i64::from(argc) | FIELD as i64;
            v.cache = true;
            v.jump = to as usize;
            fast(&OP_CALL_FIELD, v)
        }
        Op::Prep { f, argc, .. } => {
            v.a = i64::from(f);
            v.n = i64::from(argc);
            v.cache = true;
            fast(&OP_PREP, v)
        }
        Op::PrepEnv { f, hops, index, argc, .. } => {
            v.a = i64::from(f);
            v.b = i64::from(hops);
            v.d = i64::from(index);
            v.n = i64::from(argc);
            v.cache = true;
            fast(&OP_PREP_ENV, v)
        }
        Op::Call { dst, f, argc, site } => {
            v.d = i64::from(dst);
            v.a = i64::from(f);
            v.n = i64::from(argc);
            v.imm = i64::from(site);
            v.cache = true;
            loop_slow(&OP_CALL, v)
        }
        Op::Ret { src } => {
            v.a = i64::from(src);
            v.b = i64::from(temp(src));
            v.n = i64::from(code.fn_scope_len);
            loop_slow(&OP_RET, v)
        }
        Op::RetFramed { src } => {
            v.a = i64::from(src);
            loop_slow(&OP_RET_FRAMED, v)
        }
        Op::RetNull => {
            v.a = i64::from(NONE);
            v.n = i64::from(code.fn_scope_len);
            loop_slow(&OP_RET, v)
        }
        Op::StopIfInterrupted => fast(&OP_STOP_IF_INTERRUPTED, v),
        Op::RangeCheck { lo, hi, .. } => {
            v.a = reg(lo);
            v.b = reg(hi);
            fast(&OP_RANGE_CHECK, v)
        }
        Op::Enter { scope } => {
            v.n = code.scopes[scope as usize].layout.len() as i64 + 1;
            sure(&OP_ENTER, v)
        }
        Op::Leave { scope } => {
            let s = &code.scopes[scope as usize];
            // The scope's first register as a register number (the helper indexes from `st.r`).
            v.a = i64::from(s.first);
            v.n = s.layout.len() as i64;
            v.d = reg(s.first);
            match s.layout.len() {
                n @ 1..=4 => Piece { stencil: [&OP_LEAVE_1, &OP_LEAVE_2, &OP_LEAVE_3, &OP_LEAVE_4][n - 1], vals: v, slow: Some(&OP_LEAVE) },
                _ => sure(&OP_LEAVE, v),
            }
        }
        _ => step,
    }
}

// `CompoundEnv*`'s right side: an immediate, a register, an outer name (hops << 16 | index).
const CENV_IMM: i64 = 0;
const CENV_REG: i64 = 1;
const CENV_NAME: i64 = 2;

fn bin_rr(op: BinOp) -> Option<[&'static Stencil; 4]> {
    Some(match op {
        BinOp::Add => [&OP_ADD_RR, &OP_ADD_RR_TA, &OP_ADD_RR_TB, &OP_ADD_RR_TAB],
        BinOp::Sub => [&OP_SUB_RR, &OP_SUB_RR_TA, &OP_SUB_RR_TB, &OP_SUB_RR_TAB],
        BinOp::Mul => [&OP_MUL_RR, &OP_MUL_RR_TA, &OP_MUL_RR_TB, &OP_MUL_RR_TAB],
        BinOp::Rem => [&OP_REM_RR, &OP_REM_RR_TA, &OP_REM_RR_TB, &OP_REM_RR_TAB],
        BinOp::Lt => [&OP_LT_RR, &OP_LT_RR_TA, &OP_LT_RR_TB, &OP_LT_RR_TAB],
        BinOp::Le => [&OP_LE_RR, &OP_LE_RR_TA, &OP_LE_RR_TB, &OP_LE_RR_TAB],
        BinOp::Gt => [&OP_GT_RR, &OP_GT_RR_TA, &OP_GT_RR_TB, &OP_GT_RR_TAB],
        BinOp::Ge => [&OP_GE_RR, &OP_GE_RR_TA, &OP_GE_RR_TB, &OP_GE_RR_TAB],
        BinOp::Eq => [&OP_EQ_RR, &OP_EQ_RR_TA, &OP_EQ_RR_TB, &OP_EQ_RR_TAB],
        BinOp::Ne => [&OP_NE_RR, &OP_NE_RR_TA, &OP_NE_RR_TB, &OP_NE_RR_TAB],
        _ => return None,
    })
}

fn bin_ri(op: BinOp) -> Option<[&'static Stencil; 2]> {
    Some(match op {
        BinOp::Add => [&OP_ADD_RI, &OP_ADD_RI_TA],
        BinOp::Sub => [&OP_SUB_RI, &OP_SUB_RI_TA],
        BinOp::Mul => [&OP_MUL_RI, &OP_MUL_RI_TA],
        BinOp::Rem => [&OP_REM_RI, &OP_REM_RI_TA],
        BinOp::Lt => [&OP_LT_RI, &OP_LT_RI_TA],
        BinOp::Le => [&OP_LE_RI, &OP_LE_RI_TA],
        BinOp::Gt => [&OP_GT_RI, &OP_GT_RI_TA],
        BinOp::Ge => [&OP_GE_RI, &OP_GE_RI_TA],
        BinOp::Eq => [&OP_EQ_RI, &OP_EQ_RI_TA],
        BinOp::Ne => [&OP_NE_RI, &OP_NE_RI_TA],
        _ => return None,
    })
}

/// An operator on numbers with a float among them: its right side a register, an immediate.
fn float(op: BinOp) -> [&'static Stencil; 2] {
    match op {
        BinOp::Add => [&OP_FADD_RR, &OP_FADD_RI],
        BinOp::Sub => [&OP_FSUB_RR, &OP_FSUB_RI],
        BinOp::Mul => [&OP_FMUL_RR, &OP_FMUL_RI],
        BinOp::Lt => [&OP_FLT_RR, &OP_FLT_RI],
        BinOp::Le => [&OP_FLE_RR, &OP_FLE_RI],
        BinOp::Gt => [&OP_FGT_RR, &OP_FGT_RI],
        BinOp::Ge => [&OP_FGE_RR, &OP_FGE_RI],
        BinOp::Eq => [&OP_FEQ_RR, &OP_FEQ_RI],
        BinOp::Ne => [&OP_FNE_RR, &OP_FNE_RI],
        _ => [&OP_NUM, &OP_NUM],
    }
}

/// The same for a comparison that jumps.
fn jump_float(op: BinOp) -> [&'static Stencil; 2] {
    match op {
        BinOp::Lt => [&OP_FJLT_RR, &OP_FJLT_RI],
        BinOp::Le => [&OP_FJLE_RR, &OP_FJLE_RI],
        BinOp::Gt => [&OP_FJGT_RR, &OP_FJGT_RI],
        BinOp::Ge => [&OP_FJGE_RR, &OP_FJGE_RI],
        BinOp::Eq => [&OP_FJEQ_RR, &OP_FJEQ_RI],
        BinOp::Ne => [&OP_FJNE_RR, &OP_FJNE_RI],
        _ => [&OP_NUM, &OP_NUM],
    }
}

fn jcmp_rr(op: BinOp) -> Option<[&'static Stencil; 4]> {
    Some(match op {
        BinOp::Lt => [&OP_JLT_RR, &OP_JLT_RR_TA, &OP_JLT_RR_TB, &OP_JLT_RR_TAB],
        BinOp::Le => [&OP_JLE_RR, &OP_JLE_RR_TA, &OP_JLE_RR_TB, &OP_JLE_RR_TAB],
        BinOp::Gt => [&OP_JGT_RR, &OP_JGT_RR_TA, &OP_JGT_RR_TB, &OP_JGT_RR_TAB],
        BinOp::Ge => [&OP_JGE_RR, &OP_JGE_RR_TA, &OP_JGE_RR_TB, &OP_JGE_RR_TAB],
        BinOp::Eq => [&OP_JEQ_RR, &OP_JEQ_RR_TA, &OP_JEQ_RR_TB, &OP_JEQ_RR_TAB],
        BinOp::Ne => [&OP_JNE_RR, &OP_JNE_RR_TA, &OP_JNE_RR_TB, &OP_JNE_RR_TAB],
        _ => return None,
    })
}

fn jcmp_ri(op: BinOp) -> Option<[&'static Stencil; 2]> {
    Some(match op {
        BinOp::Lt => [&OP_JLT_RI, &OP_JLT_RI_TA],
        BinOp::Le => [&OP_JLE_RI, &OP_JLE_RI_TA],
        BinOp::Gt => [&OP_JGT_RI, &OP_JGT_RI_TA],
        BinOp::Ge => [&OP_JGE_RI, &OP_JGE_RI_TA],
        BinOp::Eq => [&OP_JEQ_RI, &OP_JEQ_RI_TA],
        BinOp::Ne => [&OP_JNE_RI, &OP_JNE_RI_TA],
        _ => return None,
    })
}

/// The VM from the op machine code gives it (`op_step`): the rest of the run, so the VM's loop
/// stays as it is (`vm_loop`). Null: machine code leaves with the result.
extern "C" fn step(st: &mut St) -> *const u8 {
    if st.panic.is_some() {
        // A helper panicked: out of machine code, and `run_machine` resumes it.
        return std::ptr::null();
    }
    guard(st, std::ptr::null(), |st| {
        test_panic(false);
        // SAFETY: `run_machine`'s `&mut Interp`, unused while machine code runs; the running
        // code's owner holds it while it runs (5.12).
        let code = unsafe { &*st.code };
        if let Some(m) = code.machine.as_ref() {
            m.stepped(st.pc as usize);
        }
        let at = Resume { code: st.code, base: st.base, captured: st.captured, pc: st.pc as usize };
        resume(st, at)
    })
}

/// Machine code going on at `at`: there, when its code has machine code and no step is due; else
/// the VM. At the run's floor the VM runs the rest of the run (null: machine code leaves with the
/// result); above it, the VM finishes that compiled call (`machine_finish`) and its caller goes on
/// the same way.
fn resume(st: &mut St, mut at: Resume) -> *const u8 {
    // SAFETY: as in `step`.
    let interp = unsafe { &mut *st.interp };
    loop {
        if interp.activations_len() == st.floor {
            // SAFETY: the code and frame chain are held by their owners (5.12).
            let (code, captured) = unsafe { (&*at.code, &*at.captured) };
            st.result = Some(interp.vm_loop(code, at.base, captured, at.pc));
            return std::ptr::null();
        }
        match interp.machine_finish(at, st.floor) {
            Ok(next) => {
                // SAFETY: as above.
                if let Some(m) = unsafe { &*next.code }.machine.as_ref() {
                    go(st, next);
                    return m.entry(next.pc);
                }
                at = next;
            }
            Err(r) => {
                st.result = Some(r);
                return std::ptr::null();
            }
        }
    }
}

/// `Bin`, `BinI`, `JumpCmp`, `JumpCmpI` on numbers, one a float, where they can't fail
/// (`machine_num`): 1 done, 2 done and the jump taken, 0 nothing done.
extern "C" fn num(st: &mut St, pc: u64) -> u64 {
    if st.panic.is_some() {
        return 0;
    }
    guard(st, 0, |st| {
        // SAFETY: as in `op`.
        let (interp, code) = unsafe { (&mut *st.interp, &*st.code) };
        interp.machine_num(code, st.base, unsafe { *code.ops.get_unchecked(pc as usize) })
    })
}

/// Debug builds: `V2_TEST_PANIC_STEP` panics in the step and in the VM's code for an op (`op`),
/// for 6.5's exit 101 through machine code.
/// With the value `env`, in `EnvGet`'s helper instead, whose slow path is the VM's code for the op.
fn test_panic(env: bool) {
    #[cfg(debug_assertions)]
    {
        static SET: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
        if *SET.get_or_init(|| std::env::var_os("V2_TEST_PANIC_STEP").map(|v| v == "env")) == Some(env) {
            panic!("V2_TEST_PANIC_STEP is set");
        }
    }
    let _ = env;
}

/// Op `pc` as the VM does it (`machine_op`, the VM's own code): null, on to the next op; or machine
/// code goes on at a jump's target or a `try`'s handler; 1, it leaves with the run's result (or a
/// panic). `is` tells the op's kind, known where this is inlined, so each helper is one op's code:
/// one function for them all cost several hundred instructions a call.
///
/// # Safety
/// `is` holds for op `pc` of the running code.
#[inline(always)]
unsafe fn do_op(st: &mut St, pc: u64, is: impl Fn(&super::vm::Op) -> bool) -> *const u8 {
    if st.panic.is_some() {
        // A helper panicked and its slow path came here: out of machine code, as the step does.
        return std::ptr::dangling();
    }
    guard(st, std::ptr::dangling(), |st| {
        test_panic(false);
        // SAFETY: as in `env_get`; the running code has machine code (this is in it).
        let (interp, code, captured) = unsafe { (&mut *st.interp, &*st.code, &*st.captured) };
        let pc = pc as usize;
        // SAFETY: `pc` is one of the code's ops (`piece`).
        let op = unsafe { *code.ops.get_unchecked(pc) };
        if !is(&op) {
            // SAFETY: the caller's word.
            unsafe { std::hint::unreachable_unchecked() }
        }
        if let super::vm::Op::Index { dst, k, .. } = op {
            if interp.index_fast(st.base, dst, k) {
                return std::ptr::null();
            }
        }
        let mut flow = None;
        let end = interp.machine_op(code, st.base, captured, op, &mut flow);
        // The op may have run V2 code, which can move the register stack.
        st.r = interp.window_at(st.base);
        match end {
            OpEnd::Next => std::ptr::null(),
            OpEnd::Jump(to) => code.machine.as_ref().expect("machine code").entry(to as usize),
            OpEnd::Fail(site) => {
                let at = Resume { code: st.code, base: st.base, captured: st.captured, pc: pc + 1 };
                match interp.machine_fail(at, site, flow.expect("an error"), st.floor) {
                    Ok(handler) => left(go_on(st, handler)),
                    Err(r) => {
                        st.result = Some(r);
                        std::ptr::dangling()
                    }
                }
            }
            OpEnd::Out => {
                st.result = Some(Err(flow.expect("a flow")));
                std::ptr::dangling()
            }
        }
    })
}

/// Each op's helper (the loop's own ops have a stencil that never takes theirs).
macro_rules! helpers {
    ($($name:ident $kind:ident,)*) => {
        $(extern "C" fn $name(st: &mut St, pc: u64) -> *const u8 {
            // SAFETY: `helper` gives this one to its own kind of op.
            unsafe { do_op(st, pc, |op| matches!(op, Op::$kind { .. })) }
        })*
        /// The helper that does `op` as the VM does it.
        fn helper(op: &Op) -> extern "C" fn(&mut St, u64) -> *const u8 {
            match op {
                $(Op::$kind { .. } => $name,)*
            }
        }
    };
}
helpers! {
    do_int Int, do_lit Lit, do_get Get, do_move Move, do_env_get EnvGet, do_builtin_get BuiltinGet,
    do_call_builtin CallBuiltin, do_name_get NameGet, do_bin Bin, do_bin_i BinI, do_neg Neg, do_not Not, do_jump Jump,
    do_jump_if_not JumpIfNot, do_jump_cmp JumpCmp, do_jump_cmp_i JumpCmpI, do_jump_if_falsy JumpIfFalsy,
    do_jump_if_truthy JumpIfTruthy, do_jump_if_not_null JumpIfNotNull, do_jump_if_null JumpIfNull, do_jump_null JumpNull, do_member Member,
    do_index Index, do_slice Slice, do_prep_method PrepMethod, do_call_method CallMethod, do_call_field CallField, do_make_list MakeList,
    do_new_dict NewDict, do_dict_key DictKey, do_dict_put_k DictPutK, do_dict_put_r DictPutR, do_make_dict MakeDict,
    do_f_str_new FStrNew, do_f_str_lit FStrLit, do_f_str_part FStrPart, do_f_str_end FStrEnd, do_prep_args PrepArgs,
    do_prep_named PrepNamed, do_call_named CallNamed, do_new_args NewArgs, do_arg_pos ArgPos, do_arg_named ArgNamed,
    do_arg_spread ArgSpread, do_call_args CallArgs, do_call_method_args CallMethodArgs, do_iter_start IterStart,
    do_is_range IsRange, do_iter_range IterRange, do_iter_next IterNext, do_iter_end IterEnd,
    do_stop_if_interrupted StopIfInterrupted, do_rethrow Rethrow, do_dup Dup, do_set_member SetMember,
    do_set_index SetIndex, do_member_old MemberOld, do_compound_member CompoundMember, do_index_old IndexOld,
    do_compound_index CompoundIndex, do_const_set ConstSet, do_compound_env_i CompoundEnvI,
    do_compound_env_r CompoundEnvR, do_compound_env_n CompoundEnvN, do_compound_old CompoundOld,
    do_compound_store CompoundStore, do_walker_stmt WalkerStmt, do_clear Clear, do_declare Declare, do_set Set,
    do_env_set EnvSet, do_name_set NameSet, do_compound Compound, do_compound_i CompoundI, do_enter Enter,
    do_leave Leave, do_prep Prep, do_prep_env PrepEnv, do_call Call, do_ret Ret, do_ret_null RetNull, do_ret_framed RetFramed,
    do_return_out ReturnOut, do_throw Throw, do_range_check RangeCheck, do_loop_lt LoopLt, do_declare_int DeclareInt,
    do_inc Inc, do_frame Frame,
}

/// Machine code going on at `at`, where it has some; else as `resume` (null: machine code leaves
/// with the run's result).
fn go_on(st: &mut St, at: Resume) -> *const u8 {
    // SAFETY: as in `step`.
    match unsafe { &*at.code }.machine.as_ref() {
        Some(m) if m.on() => {
            go(st, at);
            m.entry(at.pc)
        }
        _ => resume(st, at),
    }
}

/// A helper's way out of machine code (`resume`'s null) as `call` and `ret` say it: 1.
fn left(next: *const u8) -> *const u8 {
    if next.is_null() {
        std::ptr::dangling::<u8>()
    } else {
        next
    }
}

/// The state machine code runs with, at `at`.
fn go(st: &mut St, at: Resume) {
    st.code = at.code;
    st.base = at.base;
    st.captured = at.captured;
    // SAFETY: as in `step`.
    st.r = unsafe { &mut *st.interp }.window_at(at.base);
}

/// `Ret`'s and `RetNull`'s case at the run's floor: the result, as the VM's `Ret` makes it there.
/// Machine code makes no call of its own (7.2), so its returns are there; anything else is the
/// VM's.
extern "C" fn ret(st: &mut St, src: u64) -> *const u8 {
    guard(st, std::ptr::null(), |st| ret_here(st, src))
}

/// `Ret` and `RetNull`: at the run's floor, the result (1); above it, the activation ends as the
/// VM's `Ret` ends it, and the caller's machine code goes on (the caller made the call from
/// machine code, so it has some).
fn ret_here(st: &mut St, src: u64) -> *const u8 {
    // SAFETY: as in `step`.
    let (interp, code) = unsafe { (&mut *st.interp, &*st.code) };
    if interp.activations_len() != st.floor {
        let next = interp.machine_return(code, st.base, src as u16, st.captured);
        // SAFETY: as in `step`.
        return match unsafe { &*next.code }.machine.as_ref() {
            Some(m) => {
                go(st, next);
                m.entry(next.pc)
            }
            None => left(resume(st, next)),
        };
    }
    let v = if src == u64::from(NONE) {
        Value::Null
    } else {
        let (base, src) = (st.base, src as u16);
        match interp.peek_reg_int(base, src) {
            Some(n) => {
                if src >= code.nlocals {
                    interp.forget_reg(base + src as usize);
                }
                Value::Int(n)
            }
            None => interp.get(code, base, src),
        }
    };
    st.result = Some(Ok(v));
    // Address 1: the result is set.
    std::ptr::dangling::<u8>()
}

/// `prep`'s arguments with this added are `CallField`'s: only a window counts (`field_window`).
const FIELD: u64 = 1 << 16;

/// `Prep`'s case for a function or a handle (`machine_prep`), or nothing; a compiled closure's
/// window count goes in the site's cache.
extern "C" fn prep(st: &mut St, f: u64, argc: u64, cache: *mut Cache) -> u64 {
    guard(st, 0, |st| {
        // SAFETY: as in `step`.
        let interp = unsafe { &mut *st.interp };
        let made = if argc & FIELD != 0 {
            interp.field_window(st.base + f as usize, argc as u16).map(|n| n as u64)
        } else {
            interp.machine_prep(st.base, f as u16, argc as u16)
        };
        seen_prep(cache, interp.decl_word(st.base + f as usize), made)
    })
}

/// `PrepEnv`'s case for an outer name holding a function or a handle, or nothing; as `prep`.
extern "C" fn prep_env(st: &mut St, f: u64, hops: u64, index: u64, argc: u64, cache: *mut Cache) -> u64 {
    guard(st, 0, |st| {
        // SAFETY: as in `env_get`.
        let (interp, captured) = unsafe { (&mut *st.interp, &*st.captured) };
        let made = interp.machine_prep_env(captured, st.base, f as u16, hops as u16, index as u16, argc as u16);
        seen_prep(cache, interp.decl_word(st.base + f as usize), made)
    })
}

/// A `Prep` done (`Some`): a window's count (non-zero) is the cache's for the callee's `decl`.
fn seen_prep(cache: *mut Cache, decl: u64, made: Option<u64>) -> u64 {
    match made {
        Some(n) => {
            if n > 0 && decl != 0 {
                // SAFETY: the op's own cache (`jit::assemble`), which machine code only reads.
                let c = unsafe { &mut *cache };
                (c.decl, c.epoch, c.made) = (decl, current_epoch(), n);
            }
            1
        }
        None => 0,
    }
}

fn current_epoch() -> u64 {
    // SAFETY: the thread's epoch.
    unsafe { *jit::epoch() }
}

/// `Call` (`machine_call`), as the VM's: a compiled callee with machine code goes on there, the
/// caller resuming at the op after this one (`pc`, at `cont` in its machine code), the callee in
/// the site's cache; one without runs on the VM (`resume`); any other call is made here and
/// machine code goes on at `cont`, or where a `try` took its error. Null, nothing changed, when
/// the call is too deep (the VM's step raises it); 1, machine code leaves with the run's result.
/// `ops` is dst | f << 16 | argc << 32, `site_pc` site | pc << 32.
extern "C" fn call(st: &mut St, ops: u64, site_pc: u64, cache: *mut Cache, cont: *const u8) -> *const u8 {
    guard(st, std::ptr::null(), |st| {
        // SAFETY: as in `step`.
        let interp = unsafe { &mut *st.interp };
        let (dst, f, argc) = (ops as u16, (ops >> 16) as u16, (ops >> 32) as u16);
        let (site, pc) = (site_pc as u32, (site_pc >> 32) as usize);
        // A call of a compiled callee without machine code counts as handing an op to the VM: past
        // the limit (`Machine::stepped`), the VM runs the rest of the run, as it makes such calls
        // more cheaply.
        if interp.machine_call_slow(st.base, f, argc) {
            // SAFETY: as in `step`.
            let m = unsafe { &*st.code }.machine.as_ref().expect("machine code");
            m.stepped(pc);
            if !m.on() {
                return std::ptr::null();
            }
        }
        let decl = interp.decl_word(st.base + f as usize);
        let at = Resume { code: st.code, base: st.base, captured: st.captured, pc: pc + 1 };
        let next = match interp.machine_call(at, f, dst, argc, site, st.stack_used) {
            Called::Machine(next) => next,
            Called::Vm(next) => return left(resume(st, next)),
            Called::No => return std::ptr::null(),
            Called::Prepared => {
                if let Some(next) = interp.enter_framed(at, f, dst, argc, site, st.stack_used) {
                    // SAFETY: as below. (The cache is for calls that make no frame.)
                    let Some(m) = unsafe { &*next.code }.machine.as_ref().filter(|m| m.on()) else { return left(resume(st, next)) };
                    unsafe { *st.rets.add(interp.activations_len() - 1) = cont };
                    m.ran();
                    go(st, next);
                    return m.entry(0);
                }
                // SAFETY: as in `step`.
                let code = unsafe { &*st.code };
                return match interp.machine_call_prepared(code, st.base, f, dst, argc, site) {
                    Ok(()) => {
                        go(st, at);
                        cont
                    }
                    Err(flow) => match interp.machine_fail(at, site, flow, st.floor) {
                        Ok(handler) => left(go_on(st, handler)),
                        Err(r) => {
                            st.result = Some(r);
                            left(std::ptr::null())
                        }
                    },
                };
            }
        };
        // SAFETY: the activation just pushed is below 5.9's limit (`jit::rets`' size).
        unsafe { *st.rets.add(interp.activations_len() - 1) = cont };
        // SAFETY: `machine_call` took only a callee that has machine code; its value, in `f`
        // until the call ends, holds the code.
        let callee = unsafe { &*next.code };
        let m = callee.machine.as_ref().expect("machine code");
        m.ran();
        // SAFETY: as in `seen_prep`.
        unsafe {
            *cache = Cache { decl, epoch: current_epoch(), made: 0, entry: m.entry(0), code: next.code as *const u8, nregs: u64::from(callee.nregs), runs: m.runs() };
        }
        go(st, next);
        m.entry(0)
    })
}

/// `EnvGet`'s fast case (`env_get`: a copy of the declared value), or nothing.
extern "C" fn env_get(st: &mut St, hops: u64, index: u64, dst: u64) -> u64 {
    guard(st, 0, |st| {
        test_panic(true);
        // SAFETY: as in `step`; the frame chain belongs to the running code's owner.
        let (interp, captured) = unsafe { (&mut *st.interp, &*st.captured) };
        u64::from(interp.env_get(captured, hops as u16, index as u16, st.base + dst as usize))
    })
}

/// `EnvSet`'s case: a value into a declared variable that isn't a constant, or nothing.
extern "C" fn env_set(st: &mut St, hops: u64, index: u64, src: u64) -> u64 {
    guard(st, 0, |st| {
        // SAFETY: as in `env_get`.
        let (interp, captured) = unsafe { (&mut *st.interp, &*st.captured) };
        u64::from(interp.machine_env_set(captured, st.base, hops as u16, index as u16, src as u16))
    })
}

/// A dict's value for a key, both in registers, for the stencil to read or to write over at once: null
/// when it isn't there or the dict is in use.
extern "C" fn find(st: &mut St, dict: *const Option<Value>, key: *const Option<Value>) -> *mut Value {
    guard(st, std::ptr::null_mut(), |_| {
        // SAFETY: two registers of the running window.
        let (Some(Value::Dict(d)), Some(Value::Str(k))) = (unsafe { (&*dict, &*key) }) else { return std::ptr::null_mut() };
        let Ok(mut d) = d.try_borrow_mut() else { return std::ptr::null_mut() };
        d.find(k).map_or(std::ptr::null_mut(), |i| d.at_mut(i))
    })
}

/// `SetIndex`'s dict, str key and value: `find`, and a key that isn't there is put in with the value, out
/// of its register; then 1, no value's address.
extern "C" fn set_key(st: &mut St, o: *mut [Option<Value>; 3]) -> *mut Value {
    guard(st, std::ptr::null_mut(), |_| {
        // SAFETY: three registers of the running window.
        let [Some(Value::Dict(d)), Some(Value::Str(k)), v] = (unsafe { &mut *o }) else { return std::ptr::null_mut() };
        let Ok(mut d) = d.try_borrow_mut() else { return std::ptr::null_mut() };
        match d.add(k, v) {
            Some(old) => old,
            None => {
                env::made(1);
                std::ptr::without_provenance_mut(1)
            }
        }
    })
}

/// `CompoundEnv*`'s fast case: an int variable updated in place by an int, or nothing.
extern "C" fn cenv(st: &mut St, hops: u64, index: u64, op_kind: u64, rhs: u64) -> u64 {
    guard(st, 0, |st| cenv_here(st, hops, index, op_kind, rhs))
}

fn cenv_here(st: &mut St, hops: u64, index: u64, op_kind: u64, rhs: u64) -> u64 {
    // SAFETY: as in `env_get`.
    let (interp, captured) = unsafe { (&mut *st.interp, &*st.captured) };
    let op = [BinOp::Add, BinOp::Sub, BinOp::Mul][(op_kind & 0xff) as usize];
    let q = match (op_kind >> 8) as i64 {
        CENV_IMM => rhs as i64,
        CENV_REG => match interp.peek_reg_int(st.base, rhs as u16) {
            Some(q) => q,
            None => return 0,
        },
        _ => match env::read_int(captured, (rhs >> 16) as u32, (rhs & 0xffff) as u32) {
            Some(q) => q,
            None => return 0,
        },
    };
    u64::from(env::update_int(captured, hops as u32, index as u32, |p| super::vm::int_fast(op, p, q)))
}

/// `Leave`: the scope's `len` registers from register `first` left as a frame is (5.12).
/// `Leave`'s registers from one that needs a drop: emptied in order (`env::empty_registers`).
extern "C" fn empty(st: &mut St, first: u64, len: u64) -> u64 {
    guard(st, 0, |st| {
        // SAFETY: as in `leave`.
        let regs = unsafe { std::slice::from_raw_parts_mut(st.r.add(first as usize), len as usize) };
        env::empty_registers(regs);
        1
    })
}

extern "C" fn leave(st: &mut St, first: u64, len: u64) -> u64 {
    guard(st, 0, |st| {
        // SAFETY: the scope's registers are in the window `st.r` starts, checked when the code
        // was built; nothing else refers to them during the call.
        let regs = unsafe { std::slice::from_raw_parts_mut(st.r.add(first as usize), len as usize) };
        env::leave_registers(regs);
        1
    })
}

impl Interp {
    /// `code` run as machine code from its first op, as `run_code` runs it.
    pub(super) fn run_machine(&mut self, machine: &jit::Machine, code: &Code, base: usize, captured: &Env) -> Exec<Value> {
        let Some(enter) = jit::enter() else { return self.vm_loop(code, base, captured, 0) };
        machine.ran();
        let mut st = self.machine_state(code, base, captured);
        // SAFETY: the copied `jit_enter` with the state stencils.c's `St` describes, and the
        // machine code of the code the run starts in.
        unsafe { enter(&mut st as *mut St as *mut u8, machine.entry(0)) };
        if let Some(p) = st.panic.take() {
            std::panic::resume_unwind(p);
        }
        st.result.take().expect("machine code leaves with the run's result")
    }

    /// `call_compiled_values` with each of `next`'s arguments (`call_each`), as machine code with one
    /// state for all the runs. Nothing is done, or the rest left, where there is no machine code or it is given up.
    pub(super) fn run_each<K>(&mut self, code: &Code, captured: &Env, name: &std::rc::Rc<str>, next: &mut impl FnMut() -> Option<(Value, K)>, at: crate::syntax::span::Span, take: &mut impl FnMut(K, Value)) -> Exec<()> {
        let (Some(enter), Some(machine)) = (jit::enter(), code.machine.as_ref().filter(|m| m.on())) else { return Ok(()) };
        let Some((mut x, mut k)) = next() else { return Ok(()) };
        // The call's record stays while `take` and `next` run: they run no code of V2's.
        self.enter(name, at)?;
        let base = self.window(code.nregs);
        let mut st = self.machine_state(code, base, captured);
        let end = loop {
            // SAFETY: the interpreter `st` was made of, which nothing else uses now.
            let interp = unsafe { &mut *st.interp };
            env::made(code.fn_scope_len as usize + 1);
            *interp.reg(base) = Some(x);
            // Where the last run left off is no matter; the registers may have moved.
            (st.r, st.code, st.base, st.captured) = (interp.window_at(base), code, base, captured);
            machine.ran();
            // SAFETY: as in `run_machine`.
            unsafe { enter(&mut st as *mut St as *mut u8, machine.entry(0)) };
            if let Some(p) = st.panic.take() {
                std::panic::resume_unwind(p);
            }
            let r = st.result.take().expect("machine code leaves with the run's result");
            // SAFETY: as above.
            let interp = unsafe { &mut *st.interp };
            env::leave_registers(&mut interp.vm.regs[base..base + code.fn_scope_len as usize]);
            match r {
                Ok(v) => take(k, v),
                Err(flow) => break Err(flow),
            }
            if !machine.on() {
                break Ok(());
            }
            match next() {
                Some(n) => (x, k) = n,
                None => break Ok(()),
            }
        };
        self.end_call();
        self.leave_window(base);
        end
    }

    /// The state of a run of machine code that starts in `code`, in the window at `base`.
    #[inline(always)]
    fn machine_state(&mut self, code: &Code, base: usize, captured: &Env) -> St {
        let floor = self.activations_len();
        let (made, ticks, gc_at) = env::counters();
        let stack_used = self.stack_base.saturating_sub(super::stack_here());
        let calls_at = self.calls.len();
        // `enter_compiled`'s two checks: under 10,000 calls, and the stack they would take.
        let depth_limit = super::MAX_CALLS.saturating_sub(calls_at).min(self.stack_limit.saturating_sub(stack_used) / super::vm::VM_FRAME);
        let vec = jit::layout().expect("machine code is made only with a layout").vec;
        let rets = jit::rets(super::MAX_CALLS);
        let ascii = self.chars.known();
        let interp = self as *mut Interp;
        let p = super::vm::places(interp, vec);
        St {
            r: self.window_at(base),
            pc: 0,
            step,
            made,
            ticks,
            gc_at,
            leave,
            empty,
            env_get,
            env_set,
            cenv,
            ret,
            prep,
            prep_env,
            call,
            code,
            base,
            captured,
            floor,
            calls_at,
            depth_limit,
            epoch: jit::epoch(),
            depth: p.depth,
            top: p.top,
            regs: p.regs,
            regs_len: p.regs_len,
            frames: p.frames,
            frames_len: p.frames_len,
            frames_cap: p.frames_cap,
            iters: p.iters,
            iters_len: p.iters_len,
            rets,
            interrupted: crate::engines::process::INTERRUPTED.as_ptr(),
            num,
            chars: crate::runtime::value::Str::chars(),
            ascii,
            find,
            set_key,
            interp,
            stack_used,
            result: None,
            panic: None,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_stencils_can_read_the_vms_vectors() {
        // A layout the stencils can't read turns machine code off without a word: this says so.
        assert!(super::layout_ok(), "the VM's activations or V2's frames changed layout: the stencils can't read them");
    }

    #[test]
    fn the_stencils_can_read_a_function() {
        use crate::runtime::value::{Callable, Value};
        use crate::syntax::ast::{ExprKind, StmtKind};
        let prog = crate::syntax::parser::parse_str("let f = () => 1").unwrap();
        let StmtKind::Let(_, Some(e)) = &prog[0].kind else { panic!("let") };
        let ExprKind::Func(decl) = &e.kind else { panic!("func") };
        let env = crate::runtime::env::new_frame(&decl.layout, None);
        let f = Value::func(Callable::Closure { decl: decl.clone(), env: env.clone(), name: "f".into() });
        let Value::Func(c) = &f else { panic!("a function") };
        let Callable::Closure { decl: d, env: e, .. } = &**c else { panic!("a closure") };
        // stencils.c: FN_KIND, FN_DECL, FN_ENV.
        let words = &**c as *const Callable as *const u64;
        assert_eq!(d as *const _ as usize - words as usize, 8);
        assert_eq!(e as *const _ as usize - words as usize, 16);
        // SAFETY: `Callable` is `repr(u64)`: its first word is its kind.
        assert_eq!(unsafe { *words }, 0);
        let other = Callable::Route { route: 0, name: "g".into() };
        assert_ne!(unsafe { *(&other as *const Callable as *const u64) }, 0);
    }
}
