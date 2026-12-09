//! Native code's analysis and C (INTERNALS 5.14): where a `Native` op may start native code and
//! which ops that code runs, the types its registers and outer names hold there, and the C for it.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

use super::super::vm::{compiled, Code, Op};
use crate::runtime::env::Env;
use crate::runtime::value::{Callable, Value};
use crate::syntax::ast::{BinOp, FuncDecl};

/// What a register or a value holds, for native code. `Bot`: a call's result whose callee's
/// return isn't known yet (the analysis runs to a fixed point); `Undef`: nothing (a register
/// emptied or never written); `Other`: a value native code doesn't take; `Fn(k)`: the function
/// in outer name `k`, prepared for a call; `Conflict`: two of these on two paths.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) enum Ty {
    #[default]
    Bot,
    Undef,
    Int,
    Float,
    Bool,
    Null,
    Other,
    Fn(u16),
    Conflict,
}

pub(crate) fn join(a: Ty, b: Ty) -> Ty {
    match (a, b) {
        _ if a == b => a,
        (Ty::Bot, x) | (x, Ty::Bot) => x,
        (Ty::Undef, x) | (x, Ty::Undef) => x,
        _ => Ty::Conflict,
    }
}

/// A plain value's type (none for no value); `Other` for the rest.
pub(super) fn ty_of(v: Option<&Value>) -> Ty {
    match v {
        None => Ty::Undef,
        Some(Value::Int(_)) => Ty::Int,
        Some(Value::Float(_)) => Ty::Float,
        Some(Value::Bool(_)) => Ty::Bool,
        Some(Value::Null) => Ty::Null,
        Some(_) => Ty::Other,
    }
}

fn number(t: Ty) -> bool {
    matches!(t, Ty::Int | Ty::Float)
}

/// Why there is no native code: `Never` for this entry, whatever its values; `Types` for these
/// values (an op they would make fail every time, a value native code doesn't take).
#[derive(Debug, PartialEq)]
pub(crate) enum Refuse {
    Never,
    Types,
}

/// The ops native code runs. The rest (anything that makes or reads a container, a string, a
/// builtin, a by-name or framed op, `try`) stay the VM's.
fn allowed(op: &Op) -> bool {
    matches!(
        op,
        Op::Int { .. }
            | Op::Lit { .. }
            | Op::Get { .. }
            | Op::Move { .. }
            | Op::Dup { .. }
            | Op::EnvGet { .. }
            | Op::EnvSet { .. }
            | Op::Bin { .. }
            | Op::BinI { .. }
            | Op::Neg { .. }
            | Op::Not { .. }
            | Op::Jump { .. }
            | Op::JumpIfNot { .. }
            | Op::JumpCmp { .. }
            | Op::JumpCmpI { .. }
            | Op::JumpIfFalsy { .. }
            | Op::JumpIfTruthy { .. }
            | Op::Clear { .. }
            | Op::Declare { .. }
            | Op::Set { .. }
            | Op::Compound { .. }
            | Op::CompoundI { .. }
            | Op::CompoundEnvI { .. }
            | Op::CompoundEnvR { .. }
            | Op::CompoundEnvN { .. }
            | Op::CompoundOld { .. }
            | Op::CompoundStore { .. }
            | Op::Enter { .. }
            | Op::Leave { .. }
            | Op::PrepEnv { .. }
            | Op::Call { .. }
            | Op::Ret { .. }
            | Op::RetNull
            | Op::RangeCheck { .. }
            | Op::LoopLt { .. }
            | Op::DeclareInt { .. }
            | Op::Inc { .. }
            | Op::StopIfInterrupted
            | Op::Native { .. }
    )
}

fn target_mut(op: &mut Op) -> Option<&mut u32> {
    match op {
        Op::Jump { to } | Op::JumpIfNot { to, .. } | Op::JumpCmp { to, .. } | Op::JumpCmpI { to, .. } | Op::JumpIfFalsy { to, .. } | Op::JumpIfTruthy { to, .. } | Op::JumpIfNotNull { to, .. } | Op::JumpIfNull { to, .. } | Op::LoopLt { to, .. } | Op::IsRange { to, .. } | Op::IterNext { to, .. } => Some(to),
        _ => None,
    }
}

/// The loops: each jump back's target (the loop's head) and the jump.
fn loops(ops: &[Op]) -> Vec<(usize, usize)> {
    ops.iter()
        .enumerate()
        .filter_map(|(pc, op)| match *op {
            Op::Jump { to } if to as usize <= pc => Some((to as usize, pc)),
            _ => None,
        })
        .collect()
}

/// Where native code from the `Native` op at `pc` may run: the whole code when native code runs
/// all of it (and, from a function's start, it loops or calls: a short body costs more to enter
/// than it saves), else the outermost loop around a loop's head whose ops it all runs.
fn region(ops: &[Op], pc: usize) -> Option<(usize, usize)> {
    let ok = |lo: usize, hi: usize| ops[lo..=hi].iter().all(allowed);
    let all = loops(ops);
    let last = ops.len() - 1;
    if !all.iter().any(|&(h, _)| h == pc) {
        let busy = !all.is_empty() || ops.iter().any(|op| matches!(op, Op::Call { .. }));
        return (busy && ok(0, last)).then_some((0, last));
    }
    if ok(0, last) {
        return Some((0, last));
    }
    let mut around: Vec<(usize, usize)> = all.into_iter().filter(|&(h, b)| h <= pc && pc <= b).collect();
    around.sort_by_key(|&(h, b)| std::cmp::Reverse(b - h));
    around.into_iter().find(|&(h, b)| ok(h, b))
}

/// The `Native` ops at `at` that may start native code kept (their entries, in order), the rest
/// taken out (jumps and handlers moved down); when any is kept, a register more and a `Ret` of
/// it at the end, where a kept one goes on when its native code returns.
pub(super) fn plan(ops: &mut Vec<Op>, handlers: &mut [(u32, u16)], at: &[usize], nregs: &mut u16, on: bool) -> Vec<(u32, u32, u32)> {
    let keep: Vec<bool> = at.iter().map(|&pc| on && region(ops, pc).is_some()).collect();
    let gone: Vec<usize> = at.iter().zip(&keep).filter(|(_, &k)| !k).map(|(&pc, _)| pc).collect();
    if !gone.is_empty() {
        // An op's new place: less the ops taken out before it (a taken one's is its next op's).
        let moved = |p: u32| p - gone.iter().filter(|&&g| (g as u32) < p).count() as u32;
        for op in ops.iter_mut() {
            if let Some(to) = target_mut(op) {
                *to = moved(*to);
            }
        }
        for h in handlers.iter_mut() {
            h.0 = moved(h.0);
        }
        let mut pc = 0;
        ops.retain(|_| {
            pc += 1;
            !gone.contains(&(pc - 1))
        });
    }
    let kept: Vec<usize> = ops.iter().enumerate().filter(|(_, op)| matches!(op, Op::Native { .. })).map(|(pc, _)| pc).collect();
    if kept.is_empty() {
        return Vec::new();
    }
    let regions: Vec<(usize, usize)> = kept.iter().map(|&pc| region(ops, pc).expect("kept: it has one")).collect();
    let dst = *nregs;
    *nregs += 1;
    let ret = ops.len() as u32;
    ops.push(Op::Ret { src: dst });
    let mut out = Vec::new();
    for (e, (&pc, &(lo, hi))) in kept.iter().zip(&regions).enumerate() {
        ops[pc] = Op::Native { e: e as u16, dst, to: ret };
        out.push((pc as u32, lo as u32, hi as u32));
    }
    out
}

// -- the analysis ---------------------------------------------------------------------------------

/// What an outer name holds where native code starts: a number, a bool or null; or the function
/// it calls, `decl` closed over the frame `hops` out from the code's own.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum SlotTy {
    Plain(Ty),
    Func { decl: *const FuncDecl, hops: u16 },
}

/// An outer name native code uses: where it is from the entry's frame chain, what it holds, and
/// whether native code may assign it.
#[derive(Clone, Debug)]
pub(super) struct Slot {
    pub hops: u16,
    pub index: u16,
    pub ty: SlotTy,
    pub written: bool,
}

/// A way out of native code but a bail: the op to go on at (`None`: the code returned, its value
/// of type `ret` in `Cx.ret`), and each touched register's type there.
#[derive(Debug)]
pub(super) struct Exit {
    pub to: Option<u32>,
    pub ret: Ty,
    pub regs: Vec<(u16, Ty)>,
}

/// Native code for an entry and these values: its C, the registers it touches with their types
/// where it starts (none: `Undef`), the outer names it uses, its ways out.
pub(super) struct Unit {
    pub source: String,
    pub regs: Vec<(u16, Ty)>,
    pub slots: Vec<Slot>,
    pub exits: Vec<Exit>,
}

/// A function native code calls, for these parameter types: its code, the frame its outer names
/// are found from (`base` hops out from the entry's), and its return type so far.
struct Fun {
    code: *const Code,
    params: Vec<Ty>,
    base: u16,
    ret: Ty,
}

/// One body's flow: the registers' types before each op (`None`: not reached), its ways out (a
/// jump out of the region, a return) from the op at `from` with the registers after it, and
/// the outer names it reads and writes.
#[derive(Default)]
struct Flow {
    ins: Vec<Option<Vec<Ty>>>,
    exits: Vec<(usize, Option<u32>, Ty, Vec<Ty>)>,
    ret: Ty,
    used: BTreeSet<usize>,
    written: BTreeSet<usize>,
}

enum Next {
    To(usize),
    Ret(Ty),
}

struct Analysis<'a> {
    captured: &'a Env,
    slots: Vec<Slot>,
    slot_of: HashMap<(u16, u16), usize>,
    funs: Vec<Fun>,
    fun_of: HashMap<(usize, Vec<Ty>), usize>,
}

/// Functions a unit may hold, and rounds to its fixed point: past either, no native code.
const MAX_FUNS: usize = 64;
const MAX_ROUNDS: usize = 64;

/// The registers the ops `lo..=hi` read, write or empty.
fn touched(code: &Code, lo: usize, hi: usize) -> BTreeSet<u16> {
    let mut w = BTreeSet::new();
    for op in &code.ops[lo..=hi] {
        let rs: Vec<u16> = match *op {
            Op::Int { dst, .. } | Op::Lit { dst, .. } | Op::EnvGet { dst, .. } => vec![dst],
            Op::Get { dst, src } | Op::Move { dst, src } | Op::Dup { dst, src } => vec![dst, src],
            Op::Declare { r, src } | Op::Set { r, src } => vec![r, src],
            Op::EnvSet { src, .. } => vec![src],
            Op::Bin { dst, a, b, .. } => vec![dst, a, b],
            Op::BinI { dst, a, .. } | Op::Neg { dst, a, .. } | Op::Not { dst, a } => vec![dst, a],
            Op::JumpIfNot { c, .. } | Op::JumpIfFalsy { c, .. } | Op::JumpIfTruthy { c, .. } => vec![c],
            Op::JumpCmp { a, b, .. } => vec![a, b],
            Op::JumpCmpI { a, .. } => vec![a],
            Op::Clear { r } | Op::CompoundI { r, .. } | Op::Inc { r } => vec![r],
            Op::Compound { r, rhs, .. } => vec![r, rhs],
            Op::CompoundEnvR { rhs, .. } => vec![rhs],
            Op::CompoundOld { dst, .. } => vec![dst],
            Op::CompoundStore { old, .. } => vec![old, old + 1],
            Op::Leave { scope } => {
                let s = &code.scopes[scope as usize];
                (s.first..s.first + s.layout.len() as u16).collect()
            }
            Op::PrepEnv { f, .. } => vec![f],
            Op::Call { dst, f, argc, .. } => (f..=f + argc).chain([dst]).collect(),
            Op::Ret { src } => vec![src],
            Op::RangeCheck { lo, hi, .. } => vec![lo, hi],
            Op::LoopLt { i, end, .. } => vec![i, end],
            Op::DeclareInt { r, from } => vec![r, from],
            _ => vec![],
        };
        w.extend(rs);
    }
    w
}

/// The result of `a op b` on these types, or why not. `Bot` in, `Bot` out.
pub(crate) fn bin_ty(op: BinOp, a: Ty, b: Ty) -> Result<Ty, Refuse> {
    if a == Ty::Bot || b == Ty::Bot {
        return Ok(Ty::Bot);
    }
    let plain = |t: Ty| matches!(t, Ty::Int | Ty::Float | Ty::Bool | Ty::Null);
    if !plain(a) || !plain(b) {
        return Err(Refuse::Types);
    }
    Ok(match op {
        BinOp::Eq | BinOp::Ne => Ty::Bool,
        BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge if number(a) && number(b) => Ty::Bool,
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Rem | BinOp::Pow if a == Ty::Int && b == Ty::Int => Ty::Int,
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Rem | BinOp::Pow | BinOp::Div if number(a) && number(b) => Ty::Float,
        _ => return Err(Refuse::Types),
    })
}

impl<'a> Analysis<'a> {
    /// The outer name at `hops` (from the entry's frame chain), `index`, as a slot of the unit.
    fn slot(&mut self, hops: u16, index: u16) -> Result<usize, Refuse> {
        if let Some(&k) = self.slot_of.get(&(hops, index)) {
            return Ok(k);
        }
        let frame = frame_at(self.captured, hops).ok_or(Refuse::Never)?;
        let ty = {
            let slots = crate::runtime::env::slots_at(frame, 0);
            let slot = slots.get(index as usize).ok_or(Refuse::Never)?.as_ref().ok_or(Refuse::Types)?;
            match &slot.value {
                Value::Func(c) => match &**c {
                    Callable::Closure { decl, env, .. } => {
                        let at = (0..64u16).find(|&h| frame_at(self.captured, h).is_some_and(|f| std::rc::Rc::ptr_eq(f, env))).ok_or(Refuse::Never)?;
                        SlotTy::Func { decl: std::rc::Rc::as_ptr(decl), hops: at }
                    }
                    _ => return Err(Refuse::Types),
                },
                v => match ty_of(Some(v)) {
                    Ty::Other => return Err(Refuse::Types),
                    t => SlotTy::Plain(t),
                },
            }
        };
        let k = self.slots.len();
        self.slots.push(Slot { hops, index, ty, written: false });
        self.slot_of.insert((hops, index), k);
        Ok(k)
    }

    /// The function a call of the one in slot `k` with these argument types runs.
    fn fun(&mut self, k: usize, args: Vec<Ty>) -> Result<usize, Refuse> {
        let SlotTy::Func { decl, hops } = self.slots[k].ty else { return Err(Refuse::Types) };
        // SAFETY: a function's declaration lives as long as the program's AST.
        let decl = unsafe { &*decl };
        let code = compiled(decl).filter(|c| decl.rest.is_none() && c.nparams as usize == args.len()).ok_or(Refuse::Never)?;
        if !code.ops.iter().all(allowed) {
            return Err(Refuse::Never);
        }
        let key = (code as *const Code as usize, args);
        if let Some(&f) = self.fun_of.get(&key) {
            return Ok(f);
        }
        if self.funs.len() >= MAX_FUNS {
            return Err(Refuse::Never);
        }
        let f = self.funs.len();
        self.funs.push(Fun { code, params: key.1.clone(), base: hops, ret: Ty::Bot });
        self.fun_of.insert(key, f);
        Ok(f)
    }

    /// The flow of `code`'s ops `lo..=hi` from `start` with registers `init`, its outer names
    /// `base` hops out from the entry's.
    fn infer(&mut self, code: &Code, lo: usize, hi: usize, start: usize, init: Vec<Ty>, base: u16) -> Result<Flow, Refuse> {
        let mut flow = Flow { ins: vec![None; hi - lo + 1], ..Flow::default() };
        flow.ins[start - lo] = Some(init);
        let mut work = vec![start];
        while let Some(pc) = work.pop() {
            let mut s = flow.ins[pc - lo].clone().expect("reached");
            let nexts = self.step(code, pc, &mut s, base, &mut flow)?;
            for n in nexts {
                match n {
                    Next::To(to) if (lo..=hi).contains(&to) => {
                        let merged = match &flow.ins[to - lo] {
                            None => s.clone(),
                            Some(old) => old.iter().zip(&s).map(|(&a, &b)| join(a, b)).collect(),
                        };
                        if flow.ins[to - lo].as_ref() != Some(&merged) {
                            flow.ins[to - lo] = Some(merged);
                            work.push(to);
                        }
                    }
                    Next::To(to) => {
                        if !flow.exits.iter().any(|x| x.0 == pc && x.1 == Some(to as u32)) {
                            flow.exits.push((pc, Some(to as u32), Ty::Null, s.clone()));
                        } else if let Some(x) = flow.exits.iter_mut().find(|x| x.0 == pc && x.1 == Some(to as u32)) {
                            x.3 = x.3.iter().zip(&s).map(|(&a, &b)| join(a, b)).collect();
                        }
                    }
                    Next::Ret(t) => {
                        flow.ret = join(flow.ret, t);
                        match flow.exits.iter_mut().find(|x| x.0 == pc && x.1.is_none()) {
                            Some(x) => {
                                x.2 = join(x.2, t);
                                x.3 = x.3.iter().zip(&s).map(|(&a, &b)| join(a, b)).collect();
                            }
                            None => flow.exits.push((pc, None, t, s.clone())),
                        }
                    }
                }
            }
        }
        Ok(flow)
    }

    /// One op's effect on the registers' types, and where it goes on.
    fn step(&mut self, code: &Code, pc: usize, s: &mut [Ty], base: u16, flow: &mut Flow) -> Result<Vec<Next>, Refuse> {
        let temp = |r: u16| r >= code.nlocals;
        // A register read: a value native code has; a temporary is moved out.
        let read = |s: &mut [Ty], r: u16, take: bool| -> Result<Ty, Refuse> {
            let t = s[r as usize];
            if matches!(t, Ty::Undef | Ty::Other | Ty::Conflict | Ty::Fn(_)) {
                return Err(Refuse::Types);
            }
            if take && temp(r) {
                s[r as usize] = Ty::Undef;
            }
            Ok(t)
        };
        let next = vec![Next::To(pc + 1)];
        let jump = |to: u32| vec![Next::To(pc + 1), Next::To(to as usize)];
        Ok(match code.ops[pc] {
            Op::Int { dst, .. } => {
                s[dst as usize] = Ty::Int;
                next
            }
            Op::Lit { dst, k } => {
                let t = ty_of(Some(&code.consts[k as usize]));
                if t == Ty::Other {
                    return Err(Refuse::Never);
                }
                s[dst as usize] = t;
                next
            }
            Op::Get { dst, src } => {
                let t = read(s, src, true)?;
                s[dst as usize] = t;
                next
            }
            Op::Move { dst, src } => {
                let t = s[src as usize];
                if matches!(t, Ty::Other | Ty::Fn(_) | Ty::Conflict) {
                    return Err(Refuse::Types);
                }
                s[src as usize] = Ty::Undef;
                s[dst as usize] = t;
                next
            }
            Op::Dup { dst, src } => {
                let t = read(s, src, false)?;
                s[dst as usize] = t;
                next
            }
            Op::Declare { r, src } => {
                let t = s[src as usize];
                if matches!(t, Ty::Other | Ty::Fn(_) | Ty::Conflict) {
                    return Err(Refuse::Types);
                }
                s[src as usize] = Ty::Undef;
                s[r as usize] = t;
                next
            }
            Op::Set { r, src } => {
                let t = read(s, src, false)?;
                s[src as usize] = Ty::Undef;
                s[r as usize] = t;
                next
            }
            Op::Clear { r } => {
                s[r as usize] = Ty::Undef;
                next
            }
            Op::EnvGet { dst, hops, index, .. } => {
                let k = self.slot(base + hops, index)?;
                let SlotTy::Plain(t) = self.slots[k].ty else { return Err(Refuse::Types) };
                flow.used.insert(k);
                s[dst as usize] = t;
                next
            }
            Op::EnvSet { hops, index, src, .. } => {
                let t = read(s, src, false)?;
                s[src as usize] = Ty::Undef;
                self.store(base + hops, index, t, flow)?;
                next
            }
            Op::Bin { op, dst, a, b, .. } => {
                let x = read(s, a, true)?;
                let y = read(s, b, true)?;
                s[dst as usize] = bin_ty(op, x, y)?;
                next
            }
            Op::BinI { op, dst, a, .. } => {
                let x = read(s, a, true)?;
                s[dst as usize] = bin_ty(op, x, Ty::Int)?;
                next
            }
            Op::Neg { dst, a, .. } => {
                let x = read(s, a, true)?;
                if !number(x) && x != Ty::Bot {
                    return Err(Refuse::Types);
                }
                s[dst as usize] = x;
                next
            }
            Op::Not { dst, a } => {
                read(s, a, true)?;
                s[dst as usize] = Ty::Bool;
                next
            }
            Op::Jump { to } => vec![Next::To(to as usize)],
            Op::JumpIfNot { c, to } => {
                read(s, c, false)?;
                s[c as usize] = Ty::Undef;
                jump(to)
            }
            Op::JumpCmp { op, a, b, to, .. } => {
                let x = read(s, a, true)?;
                let y = read(s, b, true)?;
                if !matches!(op, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge) {
                    return Err(Refuse::Never);
                }
                bin_ty(op, x, y)?;
                jump(to)
            }
            Op::JumpCmpI { op, a, to, .. } => {
                let x = read(s, a, true)?;
                if !matches!(op, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge) {
                    return Err(Refuse::Never);
                }
                bin_ty(op, x, Ty::Int)?;
                jump(to)
            }
            Op::JumpIfFalsy { c, to } | Op::JumpIfTruthy { c, to } => {
                read(s, c, false)?;
                jump(to)
            }
            Op::Compound { op, r, rhs, .. } => {
                let y = read(s, rhs, true)?;
                let x = read(s, r, false)?;
                s[r as usize] = bin_ty(op, x, y)?;
                next
            }
            Op::CompoundI { op, r, .. } => {
                let x = read(s, r, false)?;
                s[r as usize] = bin_ty(op, x, Ty::Int)?;
                next
            }
            Op::CompoundEnvI { op, hops, index, .. } => {
                let t = self.plain_slot(base + hops, index, flow)?;
                self.store(base + hops, index, bin_ty(op, t, Ty::Int)?, flow)?;
                next
            }
            Op::CompoundEnvR { op, hops, index, rhs, .. } => {
                let y = read(s, rhs, false)?;
                let t = self.plain_slot(base + hops, index, flow)?;
                self.store(base + hops, index, bin_ty(op, t, y)?, flow)?;
                next
            }
            Op::CompoundEnvN { op, hops, index, rh, ri, .. } => {
                let y = self.plain_slot(base + rh, ri, flow)?;
                let t = self.plain_slot(base + hops, index, flow)?;
                self.store(base + hops, index, bin_ty(op, t, y)?, flow)?;
                next
            }
            Op::CompoundOld { dst, hops, index, .. } => {
                s[dst as usize] = self.plain_slot(base + hops, index, flow)?;
                next
            }
            Op::CompoundStore { old, hops, index, site } => {
                let op = compound_op(code, site)?;
                let x = read(s, old, true)?;
                let y = read(s, old + 1, true)?;
                self.store(base + hops, index, bin_ty(op, x, y)?, flow)?;
                next
            }
            Op::Enter { .. } | Op::StopIfInterrupted | Op::Native { .. } => next,
            Op::Leave { scope } => {
                let sc = &code.scopes[scope as usize];
                for r in sc.first..sc.first + sc.layout.len() as u16 {
                    s[r as usize] = Ty::Undef;
                }
                next
            }
            Op::PrepEnv { f, hops, index, .. } => {
                let k = self.slot(base + hops, index)?;
                if !matches!(self.slots[k].ty, SlotTy::Func { .. }) {
                    return Err(Refuse::Types);
                }
                s[f as usize] = Ty::Fn(k as u16);
                next
            }
            Op::Call { dst, f, argc, .. } => {
                let Ty::Fn(k) = s[f as usize] else { return Err(Refuse::Never) };
                let mut args = Vec::new();
                for i in 0..argc {
                    let r = f + 1 + i;
                    let t = s[r as usize];
                    if !matches!(t, Ty::Int | Ty::Float | Ty::Bool | Ty::Null | Ty::Bot) {
                        return Err(Refuse::Types);
                    }
                    args.push(t);
                    s[r as usize] = Ty::Undef;
                }
                s[f as usize] = Ty::Undef;
                s[dst as usize] = if args.contains(&Ty::Bot) {
                    Ty::Bot
                } else {
                    let g = self.fun(k as usize, args)?;
                    self.funs[g].ret
                };
                next
            }
            Op::Ret { src } => {
                let t = s[src as usize];
                if matches!(t, Ty::Undef | Ty::Other | Ty::Conflict | Ty::Fn(_)) {
                    return Err(Refuse::Types);
                }
                if temp(src) {
                    s[src as usize] = Ty::Undef;
                }
                vec![Next::Ret(t)]
            }
            Op::RetNull => vec![Next::Ret(Ty::Null)],
            Op::RangeCheck { lo, hi, .. } => {
                let (a, b) = (s[lo as usize], s[hi as usize]);
                if !matches!(a, Ty::Int | Ty::Bot) || !matches!(b, Ty::Int | Ty::Bot) {
                    return Err(Refuse::Types);
                }
                next
            }
            Op::LoopLt { to, .. } => jump(to),
            Op::DeclareInt { r, .. } => {
                s[r as usize] = Ty::Int;
                next
            }
            Op::Inc { .. } => next,
            _ => return Err(Refuse::Never),
        })
    }

    fn plain_slot(&mut self, hops: u16, index: u16, flow: &mut Flow) -> Result<Ty, Refuse> {
        let k = self.slot(hops, index)?;
        flow.used.insert(k);
        match self.slots[k].ty {
            SlotTy::Plain(t) => Ok(t),
            SlotTy::Func { .. } => Err(Refuse::Types),
        }
    }

    /// An assignment of a `t` to an outer name: it keeps its type, so its value stays in one C
    /// variable (`Bot` is the type it will have).
    fn store(&mut self, hops: u16, index: u16, t: Ty, flow: &mut Flow) -> Result<(), Refuse> {
        let k = self.slot(hops, index)?;
        match self.slots[k].ty {
            SlotTy::Plain(have) if have == t || t == Ty::Bot => {
                self.slots[k].written = true;
                flow.used.insert(k);
                flow.written.insert(k);
                Ok(())
            }
            _ => Err(Refuse::Types),
        }
    }
}

/// The operator of the `op=` at `site`.
fn compound_op(code: &Code, site: u32) -> Result<BinOp, Refuse> {
    match &code.sites[site as usize].node.stmt().kind {
        crate::syntax::ast::StmtKind::Assign { op: Some((op, _)), .. } => Ok(*op),
        _ => Err(Refuse::Never),
    }
}

fn frame_at(env: &Env, hops: u16) -> Option<&Env> {
    let mut f = env;
    for _ in 0..hops {
        f = f.parent.as_ref()?;
    }
    Some(f)
}

/// Native code from `code`'s op `pc` (its region `lo..=hi`) for the values its window and outer
/// names hold now.
pub(super) fn unit(code: &Code, pc: usize, lo: usize, hi: usize, window: &[Option<Value>], captured: &Env) -> Result<Unit, Refuse> {
    let mut a = Analysis { captured, slots: Vec::new(), slot_of: HashMap::new(), funs: Vec::new(), fun_of: HashMap::new() };
    let touched = touched(code, lo, hi);
    let mut init = vec![Ty::Undef; code.nregs as usize];
    for &r in &touched {
        let t = ty_of(window[r as usize].as_ref());
        if t == Ty::Other {
            return Err(Refuse::Types);
        }
        init[r as usize] = t;
    }
    let mut rounds = 0;
    let (entry, flows) = loop {
        rounds += 1;
        if rounds > MAX_ROUNDS {
            return Err(Refuse::Never);
        }
        let entry = a.infer(code, lo, hi, pc, init.clone(), 0)?;
        let mut flows = Vec::new();
        let mut k = 0;
        while k < a.funs.len() {
            let (c, params, base) = (a.funs[k].code, a.funs[k].params.clone(), a.funs[k].base);
            // SAFETY: a function's code lives as long as its declaration.
            let c = unsafe { &*c };
            let mut start = vec![Ty::Undef; c.nregs as usize];
            start[..params.len()].copy_from_slice(&params);
            flows.push(a.infer(c, 0, c.ops.len() - 1, 0, start, base)?);
            k += 1;
        }
        let mut changed = false;
        for (f, flow) in a.funs.iter_mut().zip(&flows) {
            let r = join(f.ret, flow.ret);
            if r != f.ret {
                f.ret = r;
                changed = true;
            }
        }
        if !changed && flows.len() == a.funs.len() {
            break (entry, flows);
        }
    };
    let mut c = Gen { a: &a, out: String::new() };
    c.out.push_str(PRELUDE);
    c.out.push_str(NUMBERS);
    for (k, f) in a.funs.iter().enumerate() {
        let ret = c_type(f.ret).ok_or(Refuse::Types)?;
        let params: Vec<String> = f.params.iter().enumerate().map(|(i, &t)| format!("{} p{i}", c_type(t).unwrap_or("int"))).collect();
        let _ = writeln!(c.out, "static {ret} fn{k}({}Cx *cx, int64_t d);", params.iter().map(|p| format!("{p}, ")).collect::<String>());
    }
    for (k, (f, flow)) in a.funs.iter().zip(&flows).enumerate() {
        // SAFETY: as above.
        let fc = unsafe { &*f.code };
        c.body(fc, 0, fc.ops.len() - 1, 0, flow, Some(k), &touched)?;
    }
    c.body(code, lo, hi, pc, &entry, None, &touched)?;
    // A register whose type at an exit isn't known (an int on one path, a float on another) can't
    // be written back, and the VM may read it there.
    if entry.exits.iter().any(|(_, _, _, s)| touched.iter().any(|&r| matches!(s[r as usize], Ty::Conflict | Ty::Bot | Ty::Fn(_) | Ty::Other))) {
        return Err(Refuse::Types);
    }
    let regs = touched.iter().map(|&r| (r, init[r as usize])).collect();
    let exits = entry
        .exits
        .iter()
        .map(|(_, to, ret, s)| Exit { to: *to, ret: *ret, regs: touched.iter().map(|&r| (r, s[r as usize])).collect() })
        .collect();
    Ok(Unit { source: c.out, regs, slots: a.slots, exits })
}

// -- the C ----------------------------------------------------------------------------------------

/// Before every unit: `Cx` is native.rs's, field for field.
const PRELUDE: &str = r#"#include <stdint.h>
#include <string.h>
#include <math.h>
typedef struct { uint64_t *g; int64_t depth; uintptr_t floor; uint64_t made, ticks, ret; int32_t bail; } Cx;
"#;

/// The C `bin_c` and the code around it use: numbers as `ops.rs` computes them, the stack
/// pointer, a float's bits. Built programs' typed code (`build/typed.rs`) has it too.
pub(crate) const NUMBERS: &str = r#"/* The stack pointer, for the stack guard's line (no frame pointer needed). */
static inline uintptr_t SP(void) {
    uintptr_t sp;
#if defined(__x86_64__)
    __asm__ volatile("mov %%rsp, %0" : "=r"(sp));
#elif defined(__aarch64__)
    __asm__ volatile("mov %0, sp" : "=r"(sp));
#else
    sp = (uintptr_t)__builtin_frame_address(0);
#endif
    return sp;
}
static inline uint64_t BF(double x) { uint64_t u; memcpy(&u, &x, 8); return u; }
static inline double FB(uint64_t u) { double x; memcpy(&x, &u, 8); return x; }
/* ops.rs floor_rem_int and floor_rem_float. */
static inline int64_t vn_irem(int64_t a, int64_t b) {
    if (b == -1) return 0;
    int64_t r = a % b;
    if (r != 0 && ((r < 0) != (b < 0))) r += b;
    return r;
}
static inline double vn_frem(double a, double b) {
    double r = fmod(a, b);
    if (r == 0.0) return copysign(0.0, b);
    if ((r < 0.0) != (b < 0.0)) return r + b;
    return r;
}
/* ops.rs cmp_int_float: -1, 0, 1; 2 for NaN. */
static inline int vn_cmp_if(int64_t i, double f) {
    if (f != f) return 2;
    if (f >= 9223372036854775808.0) return -1;
    if (f < -9223372036854775808.0) return 1;
    double t = trunc(f);
    int64_t ti = (int64_t)t;
    if (i != ti) return i < ti ? -1 : 1;
    double frac = f - t;
    return frac > 0.0 ? -1 : frac < 0.0 ? 1 : 0;
}
/* ops.rs int_float_eq. */
static inline int vn_eq_if(int64_t i, double f) {
    return f - trunc(f) == 0.0 && f >= -9223372036854775808.0 && f < 9223372036854775808.0 && (int64_t)f == i;
}
/* ops.rs int_pow on ints; non-zero: what the VM does (a float, an error). */
static int vn_ipow(int64_t b, int64_t e, int64_t *out) {
    if (e < 0) return 1;
    if (e > 4294967295LL) {
        if (b == 0 || b == 1) { *out = b; return 0; }
        if (b == -1) { *out = e % 2 == 0 ? 1 : -1; return 0; }
        return 1;
    }
    uint32_t x = (uint32_t)e;
    if (x == 0) { *out = 1; return 0; }
    int64_t acc = 1;
    for (;;) {
        if (x & 1) {
            if (__builtin_mul_overflow(acc, b, &acc)) return 1;
            if (x == 1) { *out = acc; return 0; }
        }
        x /= 2;
        if (__builtin_mul_overflow(b, b, &b)) return 1;
    }
}
"#;

pub(crate) fn c_type(t: Ty) -> Option<&'static str> {
    match t {
        Ty::Int => Some("int64_t"),
        Ty::Float => Some("double"),
        Ty::Bool | Ty::Null => Some("int"),
        _ => None,
    }
}

/// A register's C variable for its type there.
fn reg(r: u16, t: Ty) -> Result<String, Refuse> {
    Ok(match t {
        Ty::Int => format!("ri{r}"),
        Ty::Float => format!("rf{r}"),
        Ty::Bool => format!("rb{r}"),
        Ty::Null => "0".into(),
        _ => return Err(Refuse::Types),
    })
}

/// An outer name's C variable (its type never changes).
fn glob(k: usize, t: Ty) -> Result<String, Refuse> {
    Ok(match t {
        Ty::Int => format!("gi{k}"),
        Ty::Float => format!("gf{k}"),
        Ty::Bool => format!("gb{k}"),
        Ty::Null => "0".into(),
        _ => return Err(Refuse::Types),
    })
}

pub(crate) fn int_lit(v: i64) -> String {
    if v == i64::MIN {
        "(-9223372036854775807LL - 1)".into()
    } else {
        format!("{v}LL")
    }
}

/// `x` as a double.
fn dbl(x: &str, t: Ty) -> String {
    if t == Ty::Int {
        format!("((double){x})")
    } else {
        x.to_string()
    }
}

pub(crate) fn truthy(x: &str, t: Ty) -> String {
    match t {
        Ty::Int => format!("({x} != 0)"),
        Ty::Float => format!("({x} != 0.0)"),
        Ty::Bool => format!("({x})"),
        _ => "0".into(),
    }
}

/// C for `d = a op b` (`d` of the result's type), as `ops::binop` makes it when it succeeds;
/// a bail (`goto bail`) where it would fail.
pub(crate) fn bin_c(op: BinOp, (a, ta): (&str, Ty), (b, tb): (&str, Ty), d: &str) -> Result<String, Refuse> {
    bin_ty(op, ta, tb)?;
    let both_int = ta == Ty::Int && tb == Ty::Int;
    Ok(match op {
        BinOp::Add | BinOp::Sub | BinOp::Mul if both_int => {
            let f = match op {
                BinOp::Add => "add",
                BinOp::Sub => "sub",
                _ => "mul",
            };
            format!("if (__builtin_{f}_overflow({a}, {b}, &{d})) goto bail;")
        }
        BinOp::Add => format!("{d} = {} + {};", dbl(a, ta), dbl(b, tb)),
        BinOp::Sub => format!("{d} = {} - {};", dbl(a, ta), dbl(b, tb)),
        BinOp::Mul => format!("{d} = {} * {};", dbl(a, ta), dbl(b, tb)),
        BinOp::Div => format!("{{ double x_ = {}, y_ = {}; if (y_ == 0.0) goto bail; {d} = x_ / y_; }}", dbl(a, ta), dbl(b, tb)),
        BinOp::Rem if both_int => format!("{{ int64_t y_ = {b}; if (y_ == 0) goto bail; {d} = vn_irem({a}, y_); }}"),
        BinOp::Rem => format!("{{ double x_ = {}, y_ = {}; if (y_ == 0.0) goto bail; {d} = vn_frem(x_, y_); }}", dbl(a, ta), dbl(b, tb)),
        BinOp::Pow if both_int => format!("if (vn_ipow({a}, {b}, &{d})) goto bail;"),
        BinOp::Pow => format!("{{ double x_ = {}, y_ = {}; if (x_ == 0.0 && y_ < 0.0) goto bail; {d} = pow(x_, y_); }}", dbl(a, ta), dbl(b, tb)),
        BinOp::Eq | BinOp::Ne => {
            let eq = match (ta, tb) {
                (Ty::Int, Ty::Int) | (Ty::Float, Ty::Float) | (Ty::Bool, Ty::Bool) => format!("({a} == {b})"),
                (Ty::Int, Ty::Float) => format!("vn_eq_if({a}, {b})"),
                (Ty::Float, Ty::Int) => format!("vn_eq_if({b}, {a})"),
                (Ty::Null, Ty::Null) => "1".into(),
                _ => "0".into(),
            };
            if op == BinOp::Eq {
                format!("{d} = {eq};")
            } else {
                format!("{d} = !{eq};")
            }
        }
        BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge => {
            let sym = match op {
                BinOp::Lt => "<",
                BinOp::Gt => ">",
                BinOp::Le => "<=",
                _ => ">=",
            };
            match (ta, tb) {
                (Ty::Int, Ty::Float) | (Ty::Float, Ty::Int) => {
                    // The order of the int and the float, then of a and b.
                    let (i, f, flip) = if ta == Ty::Int { (a, b, false) } else { (b, a, true) };
                    let (less, more) = if flip { ("1", "-1") } else { ("-1", "1") };
                    let test = match op {
                        BinOp::Lt => format!("c_ == {less}"),
                        BinOp::Gt => format!("c_ == {more}"),
                        BinOp::Le => format!("(c_ == {less} || c_ == 0)"),
                        _ => format!("(c_ == {more} || c_ == 0)"),
                    };
                    format!("{{ int c_ = vn_cmp_if({i}, {f}); {d} = {test}; }}")
                }
                _ => format!("{d} = ({a} {sym} {b});"),
            }
        }
        BinOp::In | BinOp::NotIn => return Err(Refuse::Never),
    })
}

struct Gen<'a, 'b> {
    a: &'b Analysis<'a>,
    out: String,
}

impl Gen<'_, '_> {
    /// One C function: `fn<k>` for function `k` (its parameters in, its result out), or the
    /// entry `v2n_entry` (its registers and outer names in `R` and `cx->g`, out through its
    /// exits: 2 + the exit's number; a bail is 0).
    #[allow(clippy::too_many_arguments)]
    fn body(&mut self, code: &Code, lo: usize, hi: usize, start: usize, flow: &Flow, fun: Option<usize>, touched: &BTreeSet<u16>) -> Result<(), Refuse> {
        let a = self.a;
        let mut o = String::new();
        let n = code.nregs as usize;
        match fun {
            Some(k) => {
                let f = &a.funs[k];
                let params: Vec<String> = f.params.iter().enumerate().map(|(i, &t)| format!("{} p{i}", c_type(t).unwrap_or("int"))).collect();
                let _ = writeln!(o, "static {} fn{k}({}Cx *cx, int64_t d) {{", c_type(f.ret).ok_or(Refuse::Types)?, params.iter().map(|p| format!("{p}, ")).collect::<String>());
            }
            None => {
                let _ = writeln!(o, "int v2n_entry(uint64_t *R, Cx *cx) {{\n    int64_t d = cx->depth;");
            }
        }
        let _ = writeln!(o, "    uint64_t *G = cx->g; uint64_t md = 0, tk = 0; (void)G;");
        for r in 0..n {
            let _ = writeln!(o, "    int64_t ri{r} = 0; double rf{r} = 0; int rb{r} = 0;");
        }
        for &k in &flow.used {
            let SlotTy::Plain(t) = a.slots[k].ty else { continue };
            // A null has no C variable: its uses are nothing.
            if t == Ty::Null {
                continue;
            }
            if let Some(ct) = c_type(t) {
                let _ = writeln!(o, "    {ct} {} = {};", glob(k, t).unwrap_or_default(), load(&format!("G[{k}]"), t));
            }
        }
        // Outer names this body assigned, back to `G` (before a call, on the way out); all it
        // uses, from `G` (after a call).
        let store: String = flow.written.iter().filter_map(|&k| plain(a, k).filter(|&t| t != Ty::Null).map(|t| format!("G[{k}] = {}; ", bits(&glob(k, t).unwrap_or_default(), t)))).collect();
        let reload: String = flow.used.iter().filter_map(|&k| plain(a, k).filter(|&t| t != Ty::Null).map(|t| format!("{} = {}; ", glob(k, t).unwrap_or_default(), load(&format!("G[{k}]"), t)))).collect();
        let flush = "cx->made += md; cx->ticks += tk;";
        match fun {
            Some(k) => {
                let _ = writeln!(o, "    if (d <= 0 || SP() < cx->floor) goto bail;");
                for (i, &t) in a.funs[k].params.iter().enumerate() {
                    if t != Ty::Null {
                        let _ = writeln!(o, "    {} = p{i};", reg(i as u16, t)?);
                    }
                }
            }
            None => {
                let ins = flow.ins[start - lo].as_ref().expect("the start");
                for &r in touched {
                    let t = ins[r as usize];
                    if matches!(t, Ty::Int | Ty::Float | Ty::Bool) {
                        let _ = writeln!(o, "    {} = {};", reg(r, t)?, load(&format!("R[{r}]"), t));
                    }
                }
                let _ = writeln!(o, "    goto L{start};");
            }
        }
        let mut exits = String::new();
        for pc in lo..=hi {
            let Some(s) = &flow.ins[pc - lo] else { continue };
            if s.contains(&Ty::Bot) && uses_bot(code, pc, s) {
                return Err(Refuse::Types);
            }
            let _ = writeln!(o, "L{pc}:;");
            let c = self.op(code, pc, s, fun, flow, lo, hi, &store, &reload, flush, &mut exits)?;
            if !c.is_empty() {
                let _ = writeln!(o, "    {c}");
            }
        }
        o.push_str(&exits);
        match fun {
            Some(_) => {
                let _ = writeln!(o, "bail: cx->bail = 1; return 0;\n}}");
            }
            None => {
                let _ = writeln!(o, "bail: return 0;\n}}");
            }
        }
        self.out.push_str(&o);
        Ok(())
    }

    /// The C for op `pc`, its registers' types `s` before it.
    #[allow(clippy::too_many_arguments)]
    fn op(&self, code: &Code, pc: usize, s: &[Ty], fun: Option<usize>, flow: &Flow, lo: usize, hi: usize, store: &str, reload: &str, flush: &str, exits: &mut String) -> Result<String, Refuse> {
        let a = self.a;
        let t = |r: u16| s[r as usize];
        let r = |x: u16| reg(x, s[x as usize]);
        let base = fun.map_or(0, |k| a.funs[k].base);
        let slot = |hops: u16, index: u16| -> Result<(usize, Ty), Refuse> {
            let k = *a.slot_of.get(&(base + hops, index)).ok_or(Refuse::Never)?;
            Ok((k, plain(a, k).ok_or(Refuse::Types)?))
        };
        // Where control goes for a jump to `to`: its label, or the exit made for it.
        let goto = |to: u32, exits: &mut String| -> Result<String, Refuse> {
            let to = to as usize;
            if (lo..=hi).contains(&to) {
                return Ok(format!("goto L{to};"));
            }
            let k = flow.exits.iter().position(|x| x.0 == pc && x.1 == Some(to as u32)).ok_or(Refuse::Never)?;
            let label = format!("X{pc}_{to}");
            let _ = writeln!(exits, "{label}: {store}{}{flush} return {};", self.write_back(&flow.exits[k].3, k)?, 2 + k);
            Ok(format!("goto {label};"))
        };
        // The register types after the op, for exits from it.
        Ok(match code.ops[pc] {
            Op::Int { dst, v } => format!("ri{dst} = {};", int_lit(v)),
            Op::Lit { dst, k } => match &code.consts[k as usize] {
                Value::Int(v) => format!("ri{dst} = {};", int_lit(*v)),
                Value::Float(x) => format!("rf{dst} = FB({:#x}ULL);", x.to_bits()),
                Value::Bool(b) => format!("rb{dst} = {};", u8::from(*b)),
                Value::Null => String::new(),
                _ => return Err(Refuse::Never),
            },
            Op::Get { dst, src } | Op::Move { dst, src } | Op::Dup { dst, src } | Op::Declare { r: dst, src } | Op::Set { r: dst, src } => {
                if matches!(t(src), Ty::Undef | Ty::Null) {
                    String::new()
                } else {
                    format!("{} = {};", reg(dst, t(src))?, r(src)?)
                }
            }
            Op::Clear { .. } | Op::Native { .. } | Op::StopIfInterrupted | Op::RangeCheck { .. } => String::new(),
            Op::EnvGet { dst, hops, index, .. } => {
                let (k, ty) = slot(hops, index)?;
                if ty == Ty::Null {
                    String::new()
                } else {
                    format!("{} = {};", reg(dst, ty)?, glob(k, ty)?)
                }
            }
            Op::EnvSet { hops, index, src, .. } => {
                let (k, ty) = slot(hops, index)?;
                if ty == Ty::Null {
                    String::new()
                } else {
                    format!("{} = {};", glob(k, ty)?, r(src)?)
                }
            }
            Op::Bin { op, dst, a: x, b: y, .. } => {
                let ty = bin_ty(op, t(x), t(y))?;
                bin_c(op, (&r(x)?, t(x)), (&r(y)?, t(y)), &reg(dst, ty)?)?
            }
            Op::BinI { op, dst, a: x, imm, .. } => {
                let ty = bin_ty(op, t(x), Ty::Int)?;
                bin_c(op, (&r(x)?, t(x)), (&int_lit(imm.into()), Ty::Int), &reg(dst, ty)?)?
            }
            Op::Neg { dst, a: x, .. } => match t(x) {
                Ty::Int => format!("if ({0} == (-9223372036854775807LL - 1)) goto bail; ri{dst} = -{0};", r(x)?),
                _ => format!("rf{dst} = -{};", r(x)?),
            },
            Op::Not { dst, a: x } => format!("rb{dst} = !{};", truthy(&r(x).unwrap_or_else(|_| "0".into()), t(x))),
            Op::Jump { to } => goto(to, exits)?,
            Op::JumpIfNot { c, to } => format!("if (!{}) {}", truthy(&r(c).unwrap_or_else(|_| "0".into()), t(c)), goto(to, exits)?),
            Op::JumpIfFalsy { c, to } => format!("if (!{}) {}", truthy(&r(c).unwrap_or_else(|_| "0".into()), t(c)), goto(to, exits)?),
            Op::JumpIfTruthy { c, to } => format!("if ({}) {}", truthy(&r(c).unwrap_or_else(|_| "0".into()), t(c)), goto(to, exits)?),
            Op::JumpCmp { op, a: x, b: y, to, .. } => {
                let x_ = r(x).unwrap_or_else(|_| "0".into());
                let y_ = r(y).unwrap_or_else(|_| "0".into());
                format!("{{ int c0_; {} if (!c0_) {} }}", bin_c(op, (&x_, t(x)), (&y_, t(y)), "c0_")?, goto(to, exits)?)
            }
            Op::JumpCmpI { op, a: x, imm, to, .. } => {
                let x_ = r(x).unwrap_or_else(|_| "0".into());
                format!("{{ int c0_; {} if (!c0_) {} }}", bin_c(op, (&x_, t(x)), (&int_lit(imm.into()), Ty::Int), "c0_")?, goto(to, exits)?)
            }
            Op::Compound { op, r: d, rhs, .. } => {
                let ty = bin_ty(op, t(d), t(rhs))?;
                bin_c(op, (&r(d)?, t(d)), (&r(rhs)?, t(rhs)), &reg(d, ty)?)?
            }
            Op::CompoundI { op, r: d, imm, .. } => {
                let ty = bin_ty(op, t(d), Ty::Int)?;
                bin_c(op, (&r(d)?, t(d)), (&int_lit(imm.into()), Ty::Int), &reg(d, ty)?)?
            }
            Op::CompoundEnvI { op, hops, index, imm, .. } => {
                let (k, ty) = slot(hops, index)?;
                let g = glob(k, ty)?;
                bin_c(op, (&g, ty), (&int_lit(imm.into()), Ty::Int), &g)?
            }
            Op::CompoundEnvR { op, hops, index, rhs, .. } => {
                let (k, ty) = slot(hops, index)?;
                let g = glob(k, ty)?;
                bin_c(op, (&g, ty), (&r(rhs)?, t(rhs)), &g)?
            }
            Op::CompoundEnvN { op, hops, index, rh, ri, .. } => {
                let (k, ty) = slot(hops, index)?;
                let (q, qt) = slot(rh, ri)?;
                let g = glob(k, ty)?;
                bin_c(op, (&g, ty), (&glob(q, qt)?, qt), &g)?
            }
            Op::CompoundOld { dst, hops, index, .. } => {
                let (k, ty) = slot(hops, index)?;
                if ty == Ty::Null {
                    String::new()
                } else {
                    format!("{} = {};", reg(dst, ty)?, glob(k, ty)?)
                }
            }
            Op::CompoundStore { old, hops, index, site } => {
                let (k, ty) = slot(hops, index)?;
                let op = compound_op(code, site)?;
                bin_c(op, (&r(old)?, t(old)), (&r(old + 1)?, t(old + 1)), &glob(k, ty)?)?
            }
            Op::Enter { scope } => format!("md += {};", code.scopes[scope as usize].layout.len() + 1),
            Op::Leave { .. } => "tk += 1;".into(),
            Op::PrepEnv { hops, index, .. } => {
                let k = *a.slot_of.get(&(base + hops, index)).ok_or(Refuse::Never)?;
                let SlotTy::Func { decl, .. } = a.slots[k].ty else { return Err(Refuse::Types) };
                // SAFETY: as in `Analysis::fun`.
                let c = compiled(unsafe { &*decl }).ok_or(Refuse::Never)?;
                format!("md += {};", c.fn_scope_len as usize + 1)
            }
            Op::Call { dst, f, argc, .. } => {
                let Ty::Fn(k) = t(f) else { return Err(Refuse::Never) };
                let args: Vec<Ty> = (0..argc).map(|i| t(f + 1 + i)).collect();
                let SlotTy::Func { decl, .. } = a.slots[k as usize].ty else { return Err(Refuse::Types) };
                // SAFETY: as in `Analysis::fun`.
                let callee = compiled(unsafe { &*decl }).ok_or(Refuse::Never)?;
                let g = *a.fun_of.get(&(callee as *const Code as usize, args.clone())).ok_or(Refuse::Types)?;
                let ret = a.funs[g].ret;
                let mut call_args = String::new();
                for (i, &ty) in args.iter().enumerate() {
                    let _ = write!(call_args, "{}, ", if ty == Ty::Null { "0".into() } else { reg(f + 1 + i as u16, ty)? });
                }
                // The callee's function scope left at its return: a tick (`end_activation`).
                let into = if ret == Ty::Null { String::new() } else { format!("{} = v_; ", reg(dst, ret)?) };
                format!("{{ {store}{} v_ = fn{g}({call_args}cx, d - 1); if (cx->bail) return 0; {reload}{into}tk += 1; }}", c_type(ret).ok_or(Refuse::Types)?)
            }
            Op::Ret { src } => self.ret(fun, flow, pc, &r(src).unwrap_or_else(|_| "0".into()), t(src), store, flush, exits)?,
            Op::RetNull => self.ret(fun, flow, pc, "0", Ty::Null, store, flush, exits)?,
            Op::LoopLt { i, end, to } => format!("if (ri{i} >= ri{end}) {}", goto(to, exits)?),
            Op::DeclareInt { r: d, from } => format!("ri{d} = ri{from};"),
            Op::Inc { r: d } => format!("ri{d} += 1;"),
            _ => return Err(Refuse::Never),
        })
    }

    /// A return: from a function, its value; from the entry, an exit.
    #[allow(clippy::too_many_arguments)]
    fn ret(&self, fun: Option<usize>, flow: &Flow, pc: usize, x: &str, t: Ty, store: &str, flush: &str, exits: &mut String) -> Result<String, Refuse> {
        if fun.is_some() {
            return Ok(format!("{store}{flush} return {x};"));
        }
        let k = flow.exits.iter().position(|e| e.0 == pc && e.1.is_none()).ok_or(Refuse::Never)?;
        let label = format!("X{pc}_r");
        let _ = writeln!(exits, "{label}: {store}{}{flush} return {};", self.write_back(&flow.exits[k].3, k)?, 2 + k);
        Ok(format!("cx->ret = {}; goto {label};", if t == Ty::Null { "0".into() } else { bits(x, t) }))
    }

    /// The touched registers' values into `R`, as exit `k`'s types say (none and the rest: the
    /// Rust side empties them).
    fn write_back(&self, s: &[Ty], _k: usize) -> Result<String, Refuse> {
        let mut w = String::new();
        for (r, &t) in s.iter().enumerate() {
            if matches!(t, Ty::Int | Ty::Float | Ty::Bool) {
                let _ = write!(w, "R[{r}] = {}; ", bits(&reg(r as u16, t)?, t));
            }
        }
        Ok(w)
    }
}

fn plain(a: &Analysis, k: usize) -> Option<Ty> {
    match a.slots[k].ty {
        SlotTy::Plain(t) => Some(t),
        SlotTy::Func { .. } => None,
    }
}

fn load(x: &str, t: Ty) -> String {
    match t {
        Ty::Int => format!("(int64_t){x}"),
        Ty::Float => format!("FB({x})"),
        _ => format!("({x} != 0)"),
    }
}

fn bits(x: &str, t: Ty) -> String {
    match t {
        Ty::Int => format!("(uint64_t){x}"),
        Ty::Float => format!("BF({x})"),
        _ => format!("(uint64_t)({x} != 0)"),
    }
}

/// Whether op `pc` reads a register whose type is still `Bot` (a callee that never returns).
fn uses_bot(code: &Code, pc: usize, s: &[Ty]) -> bool {
    let reads: Vec<u16> = match code.ops[pc] {
        Op::Get { src, .. } | Op::Move { src, .. } | Op::Dup { src, .. } | Op::Declare { src, .. } | Op::Set { src, .. } | Op::EnvSet { src, .. } => vec![src],
        Op::Bin { a, b, .. } | Op::JumpCmp { a, b, .. } => vec![a, b],
        Op::BinI { a, .. } | Op::Neg { a, .. } | Op::Not { a, .. } | Op::JumpCmpI { a, .. } => vec![a],
        Op::JumpIfNot { c, .. } | Op::JumpIfFalsy { c, .. } | Op::JumpIfTruthy { c, .. } => vec![c],
        Op::Compound { r, rhs, .. } => vec![r, rhs],
        Op::CompoundI { r, .. } => vec![r],
        Op::CompoundEnvR { rhs, .. } => vec![rhs],
        Op::CompoundStore { old, .. } => vec![old, old + 1],
        Op::Call { f, argc, .. } => (f + 1..=f + argc).collect(),
        Op::Ret { src } => vec![src],
        _ => vec![],
    };
    reads.iter().any(|&r| s[r as usize] == Ty::Bot)
}
