//! Compiled code as machine code (INTERNALS 5.13): what each op's stencil is, the state machine
//! code shares with Rust, and the step that hands an op to the VM. The VM's ops stay the
//! definition: a stencil's fast path does what the VM's does for its common operands, and every
//! other case, and every other op, is the VM's own loop, which runs the rest of the run from that
//! op (`vm_loop`).

use super::vm::{Code, Op, NONE};
use crate::runtime::env::Env;
use super::Interp;
use crate::runtime::env;
use crate::runtime::error::Exec;
use crate::runtime::jit::{self, Piece, Stencil, Vals};
use crate::runtime::value::Value;
use crate::syntax::ast::BinOp;

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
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
    gc_active: *const bool,
    leave: extern "C" fn(&mut St, u64, u64) -> u64,
    empty: extern "C" fn(&mut St, u64, u64) -> u64,
    env_get: extern "C" fn(&mut St, u64, u64, u64) -> u64,
    env_set: extern "C" fn(&mut St, u64, u64, u64) -> u64,
    cenv: extern "C" fn(&mut St, u64, u64, u64, u64) -> u64,
    ret: extern "C" fn(&mut St, u64) -> u64,
    // Rust's own from here.
    interp: *mut Interp,
    /// The running code, its window, its frame chain, and the activations below the run's.
    code: *const Code,
    base: usize,
    captured: *const Env,
    floor: usize,
    /// What the run came to: set when machine code leaves.
    result: Option<Exec<Value>>,
    /// A panic in a helper, resumed once machine code has left: it can't unwind through machine
    /// code (no unwind tables), and out of a C-convention function Rust aborts (6.5: a panic is
    /// exit 101, an abort a crash).
    panic: Option<Box<dyn std::any::Any + Send>>,
}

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

/// Machine code only where it pays (7.2): code with a loop whose every op has a fast path. Each
/// op without one costs a trip from machine code to the VM's step and back, more than the VM's
/// own dispatch, so code that would make that trip in a loop stays on the VM; ops outside the
/// loops run once.
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
fn make_on(code: &Code) -> Option<jit::Machine> {
    jit::layout()?;
    let pieces: Vec<Piece> = code.ops.iter().enumerate().map(|(pc, op)| piece(code, pc, op)).collect();
    let fast: Vec<bool> = pieces.iter().map(|p| !std::ptr::eq(p.stencil, &OP_STEP)).collect();
    // Past the last loop's jump back: ops whose handing to the VM costs a run nothing.
    let mut tail = None;
    for (pc, op) in code.ops.iter().enumerate() {
        // A jump back closes a loop: everything from its target to it runs each time around.
        if let Some(to) = jump_target(op).filter(|&to| to <= pc) {
            tail = Some(pc + 1);
            if !fast[to..=pc].iter().all(|&f| f) {
                return None;
            }
        }
    }
    jit::assemble(&pieces, &OP_STEP, tail?)
}

/// Where an op may jump to.
fn jump_target(op: &Op) -> Option<usize> {
    match *op {
        Op::Jump { to } | Op::JumpIfNot { to, .. } | Op::JumpCmp { to, .. } | Op::JumpCmpI { to, .. } | Op::JumpIfFalsy { to, .. } | Op::JumpIfTruthy { to, .. } | Op::JumpIfNotNull { to, .. } | Op::JumpIfNull { to, .. } | Op::LoopLt { to, .. } | Op::IsRange { to, .. } | Op::IterNext { to, .. } => Some(to as usize),
        _ => None,
    }
}

#[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
fn make_on(_: &Code) -> Option<jit::Machine> {
    None
}

/// Op `pc`'s stencil and operands: a fast path where there is one, else the VM's step.
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
fn piece(code: &Code, pc: usize, op: &Op) -> Piece {
    let reg = |x: u16| i64::from(x) * 24;
    let temp = |x: u16| x >= code.nlocals;
    let mut v = Vals { pc: pc as i64, ..Vals::default() };
    let step = Piece { stencil: &OP_STEP, vals: v, slow: false };
    // A stencil whose fast path can give the op to the VM; one that can't.
    let fast = |s: &'static Stencil, v: Vals| Piece { stencil: s, vals: v, slow: true };
    let sure = |s: &'static Stencil, v: Vals| Piece { stencil: s, vals: v, slow: false };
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
        Piece { stencil: &OP_CENV, vals: v, slow: true }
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
        Op::Bin { op, dst, a, b, .. } => {
            let Some(s) = bin_rr(op) else { return step };
            v.d = reg(dst);
            v.a = reg(a);
            v.b = reg(b);
            fast(pick4(s, a, b), v)
        }
        Op::BinI { op, dst, a, imm, .. } => {
            let Some(s) = bin_ri(op) else { return step };
            v.d = reg(dst);
            v.a = reg(a);
            v.imm = i64::from(imm);
            fast(pick2(s, a), v)
        }
        Op::JumpCmp { op, a, b, to, .. } => {
            let Some(s) = jcmp_rr(op) else { return step };
            v.a = reg(a);
            v.b = reg(b);
            v.jump = to as usize;
            fast(pick4(s, a, b), v)
        }
        Op::JumpCmpI { op, a, imm, to, .. } => {
            let Some(s) = jcmp_ri(op) else { return step };
            v.a = reg(a);
            v.imm = i64::from(imm);
            v.jump = to as usize;
            fast(pick2(s, a), v)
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
            let s: &'static Stencil = match op {
                BinOp::Add => &OP_CADD_RI,
                BinOp::Sub => &OP_CSUB_RI,
                BinOp::Mul => &OP_CMUL_RI,
                _ => return step,
            };
            v.a = reg(r);
            v.imm = i64::from(imm);
            fast(s, v)
        }
        Op::Compound { op, r, rhs, .. } => {
            let s: [&'static Stencil; 2] = match op {
                BinOp::Add => [&OP_CADD_RR, &OP_CADD_RR_TB],
                BinOp::Sub => [&OP_CSUB_RR, &OP_CSUB_RR_TB],
                BinOp::Mul => [&OP_CMUL_RR, &OP_CMUL_RR_TB],
                _ => return step,
            };
            v.a = reg(r);
            v.b = reg(rhs);
            fast(pick2(s, rhs), v)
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
        Op::CompoundEnvI { op, hops, index, imm, .. } => cenv(op, hops, index, CENV_IMM, i64::from(imm)),
        Op::CompoundEnvR { op, hops, index, rhs, .. } => cenv(op, hops, index, CENV_REG, i64::from(rhs)),
        Op::CompoundEnvN { op, hops, index, rh, ri, .. } => cenv(op, hops, index, CENV_NAME, i64::from(rh) << 16 | i64::from(ri)),
        Op::Ret { src } => {
            v.a = i64::from(src);
            fast(&OP_RET, v)
        }
        Op::RetNull => {
            v.a = i64::from(NONE);
            fast(&OP_RET, v)
        }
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
            // Its slow path is only for a panic in the helper.
            fast(&OP_LEAVE, v)
        }
        _ => step,
    }
}

// `CompoundEnv*`'s right side: an immediate, a register, an outer name (hops << 16 | index).
const CENV_IMM: i64 = 0;
const CENV_REG: i64 = 1;
const CENV_NAME: i64 = 2;

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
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

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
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

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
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

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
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
        // Debug builds: V2_TEST_PANIC_STEP panics here, for 6.5's exit 101 through machine code.
        #[cfg(debug_assertions)]
        if std::env::var_os("V2_TEST_PANIC_STEP").is_some() {
            panic!("V2_TEST_PANIC_STEP is set");
        }
        // SAFETY: `run_machine`'s `&mut Interp`, unused while machine code runs; the running
        // code's owner holds it while it runs (5.12).
        let (interp, code, captured) = unsafe { (&mut *st.interp, &*st.code, &*st.captured) };
        if let Some(m) = code.machine.as_ref() {
            m.stepped(st.pc as usize);
        }
        st.result = Some(interp.vm_loop(code, st.base, captured, st.pc as usize));
        std::ptr::null()
    })
}

/// `Ret`'s and `RetNull`'s case at the run's floor: the result, as the VM's `Ret` makes it there.
/// Machine code makes no call of its own (7.2), so its returns are there; anything else is the
/// VM's.
extern "C" fn ret(st: &mut St, src: u64) -> u64 {
    guard(st, 0, |st| ret_here(st, src))
}

fn ret_here(st: &mut St, src: u64) -> u64 {
    // SAFETY: as in `step`.
    let (interp, code) = unsafe { (&mut *st.interp, &*st.code) };
    if interp.activations_len() != st.floor {
        return 0;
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
    1
}

/// `EnvGet`'s fast case (`env_get`: a copy of the declared value), or nothing.
extern "C" fn env_get(st: &mut St, hops: u64, index: u64, dst: u64) -> u64 {
    guard(st, 0, |st| {
        // SAFETY: as in `step`; the frame chain belongs to the running code's owner.
        let (interp, captured) = unsafe { (&mut *st.interp, &*st.captured) };
        u64::from(interp.env_get(captured, hops as u16, index as u16, st.base + dst as usize))
    })
}

/// `EnvSet`'s fast case: an int into a declared variable that isn't a constant, or nothing.
extern "C" fn env_set(st: &mut St, hops: u64, index: u64, src: u64) -> u64 {
    guard(st, 0, |st| env_set_here(st, hops, index, src))
}

fn env_set_here(st: &mut St, hops: u64, index: u64, src: u64) -> u64 {
    // SAFETY: as in `env_get`.
    let (interp, captured) = unsafe { (&mut *st.interp, &*st.captured) };
    let Some(n) = interp.peek_reg_int(st.base, src as u16) else { return 0 };
    if env::write_int(captured, hops as u32, index as u32, n).is_err() {
        return 0;
    }
    interp.forget_reg(st.base + src as usize);
    1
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
        let floor = self.activations_len();
        let (made, ticks, gc_active) = env::counters();
        let mut st = St { r: self.window_at(base), pc: 0, step, made, ticks, gc_active, leave, empty, env_get, env_set, cenv, ret, interp: self as *mut Interp, code, base, captured, floor, result: None, panic: None };
        // SAFETY: the copied `jit_enter` with the state stencils.c's `St` describes, and the
        // machine code of the code the run starts in.
        unsafe { enter(&mut st as *mut St as *mut u8, machine.entry(0)) };
        if let Some(p) = st.panic.take() {
            std::panic::resume_unwind(p);
        }
        st.result.take().expect("machine code leaves with the run's result")
    }
}
