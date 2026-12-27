//! Frames and environments (INTERNALS 5.6).

use std::cell::{Cell, RefCell, UnsafeCell};
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::mem::{ManuallyDrop, MaybeUninit};
use std::rc::{Rc, Weak};

use super::error::ErrorValue;
use super::value::{release, Callable, Dict, Func, List, Str, Value};
use crate::syntax::ast::Layout;

/// A frame and the frames it can see. Builtins frame ← module frame ← call frames ← block
/// frames.
pub type Env = Rc<Frame>;

pub struct Frame {
    /// The names of `slots`.
    layout: Layout,
    /// `None`: not declared yet.
    slots: RefCell<Vec<Option<Slot>>>,
    pub parent: Option<Env>,
    /// Closures created over this frame; when non-zero, leaving the frame looks for the
    /// closure-in-own-frame cycle (5.6).
    pub closures: Cell<u32>,
    /// Left while something else still held it, so in `Gc::remembered` (5.1).
    pub remembered: Cell<bool>,
    /// Waiting in `Gc::recheck`.
    queued: Cell<bool>,
    /// What its last check looked at, and when (in frames left): what a recheck must wait for.
    weight: Cell<u32>,
    checked: Cell<u32>,
    /// Frames left before it was made: a walk from a younger frame doesn't go into it. A loop's
    /// shared frame is made again for each iteration (`shared_frame`).
    born: Cell<u32>,
    /// While framed code runs in it (5.12): one more than the register of its first slot. A walk
    /// finds the values its slots lack there (`WINDOWS`).
    window: Cell<u32>,
    /// Its own handle while a compiled call runs in it (`lend`).
    me: UnsafeCell<MaybeUninit<Env>>,
}

pub struct Slot {
    pub value: Value,
    pub is_const: bool,
}

pub enum AssignError {
    NotDeclared,
    Const,
    /// A name found only in the builtins frame, which is read-only (5.6).
    Builtin,
}

/// Why a write by position didn't happen. `Empty` hands the value back: the name isn't declared
/// here yet, so it means an outer one (5.6).
pub enum WriteError {
    Const,
    Empty(Value),
}

/// The collector's counters, for machine code together (stencils.c `Counts`).
#[repr(C)]
pub struct Counts {
    /// List items, dict entries and frame slots made so far: what starts a collection (5.1).
    made: Cell<usize>,
    /// `Gc::at`, kept where leaving a scope and machine code read it.
    at: Cell<usize>,
    /// Frames left so far: their age, and what pays for rechecks (5.1).
    ticks: Cell<u32>,
}

thread_local! {
    static COUNTS: Counts = const { Counts { made: Cell::new(0), at: Cell::new(NEVER), ticks: Cell::new(0) } };
    /// The strings, bytes and handles counted toward the next collection, by address: each
    /// counts once, however many frames reach it.
    static COUNTED: RefCell<HashSet<usize, ByAddress>> = RefCell::new(HashSet::default());
    /// Slot arrays of frames that are gone: a malloc and a free less per call.
    static SPARE: RefCell<Vec<Vec<Option<Slot>>>> = const { RefCell::new(Vec::new()) };
    /// Frames that were left with nothing else holding them, emptied, for `new_frame` to reuse:
    /// a call or a loop iteration makes no allocation (5.6).
    static POOL: RefCell<Vec<Env>> = const { RefCell::new(Vec::new()) };
}

/// How many spare arrays to keep: about the depth of a program's usual recursion.
const MAX_SPARE: usize = 256;

/// One more frame left: how many are.
#[inline]
fn tick() -> u32 {
    COUNTS.with(|c| {
        c.ticks.set(c.ticks.get().wrapping_add(1));
        c.ticks.get()
    })
}

/// `n` more values made in lists, dicts or frames.
#[inline]
pub fn made(n: usize) {
    let _ = COUNTS.try_with(|c| c.made.set(c.made.get().wrapping_add(n)));
}

/// What `f` makes, or None: what it made by then is thrown away, and isn't counted.
pub fn made_whole<T>(f: impl FnOnce() -> Option<T>) -> Option<T> {
    let before = COUNTS.with(|c| c.made.get());
    let out = f();
    if out.is_none() {
        COUNTS.with(|c| c.made.set(before));
    }
    out
}

pub fn new_frame(layout: &Layout, parent: Option<&Env>) -> Env {
    made(layout.len() + 1);
    if let Some(mut env) = POOL.with(|p| p.borrow_mut().pop()) {
        let born = COUNTS.with(|c| c.ticks.get());
        let f = Rc::get_mut(&mut env).expect("a pooled frame has no other holder");
        if !Rc::ptr_eq(&f.layout, layout) {
            f.layout = layout.clone();
        }
        let slots = f.slots.get_mut();
        if slots.len() != layout.len() {
            slots.resize_with(layout.len(), || None);
        }
        f.parent = parent.cloned();
        f.born.set(born);
        f.weight.set(0);
        f.checked.set(0);
        f.closures.set(0);
        debug_assert_eq!(f.window.get(), 0);
        return env;
    }
    // (An array of its own is as long as the frame's names: a program may keep a million frames.)
    let mut slots = SPARE.with(|s| s.borrow_mut().pop()).unwrap_or_else(|| Vec::with_capacity(layout.len()));
    slots.resize_with(layout.len(), || None);
    borrowed(layout, slots, parent)
}

impl Drop for Frame {
    fn drop(&mut self) {
        let mut slots = std::mem::take(self.slots.get_mut());
        slots.clear();
        // Gone at thread exit, when the array is simply freed.
        let _ = SPARE.try_with(|s| {
            let mut spare = s.borrow_mut();
            if spare.len() < MAX_SPARE && slots.capacity() != 0 {
                spare.push(slots);
            }
        });
    }
}

/// Declare the name at `index` of `env`'s layout.
#[inline]
pub fn declare_at(env: &Env, index: u32, value: Value, is_const: bool) {
    env.slots.borrow_mut()[index as usize] = Some(Slot { value, is_const });
}

/// Declare `name` in `env` itself, by name: what the resolver leaves to the statement (13.4).
/// Redeclaration is a static error (4.5), so this replaces.
pub fn declare(env: &Env, name: Rc<str>, value: Value, is_const: bool) {
    let index = env.layout.iter().position(|n| *n == name).expect("the resolver lists what a statement declares");
    declare_at(env, index as u32, value, is_const);
}

/// `env`, then the frames above it.
pub fn chain(env: &Env) -> impl Iterator<Item = &Env> {
    std::iter::successors(Some(env), |f| f.parent.as_ref())
}

/// The frame `hops` up from `env`.
#[inline]
fn frame_at(env: &Env, hops: u32) -> &Env {
    let mut f = env;
    for _ in 0..hops {
        f = f.parent.as_ref().expect("the resolver counted frames that exist");
    }
    f
}

/// The value at a position, or `None` if it isn't declared yet.
#[inline]
pub fn read(env: &Env, hops: u32, index: u32) -> Option<Value> {
    frame_at(env, hops).slots.borrow()[index as usize].as_ref().map(|slot| slot.value.clone())
}

/// Where machine code finds a frame's slots (5.13), as byte offsets from a `Frame`: its parent (an
/// `Option<Env>`, null for none), its `remembered`, its slots' borrow flag (negative while mutably borrowed), their
/// vector's pointer and length; a slot's size, its value's offset and its constant flag's. A
/// `None` slot is a `Some`'s size (its niche is in the flag, or in the value's tag): a flag over 1
/// or a tag no value has says empty, and the stencils check both.
#[derive(Clone, Copy, Debug)]
pub struct FrameLayout {
    pub parent: usize,
    pub remembered: usize,
    pub flag: usize,
    pub ptr: usize,
    pub len: usize,
    pub slot_size: usize,
    pub slot_value: usize,
    pub slot_const: usize,
}

/// The layout, read from probes made here without a frame (`new_frame` would count toward the
/// next collection): `None` when it isn't one the stencils can read.
/// `none_tag` is the tag of no value, which must be an empty slot's too.
pub fn frame_layout(vec: crate::runtime::jit::VecWords, none_tag: u8) -> Option<FrameLayout> {
    use std::mem::{offset_of, size_of};
    if size_of::<Option<Slot>>() != size_of::<Slot>() || size_of::<Option<Env>>() != 8 || std::mem::align_of::<Frame>() > 16 {
        return None;
    }
    // SAFETY: an `Option<Rc>` is a word, null for none (checked by value).
    let none: usize = unsafe { std::mem::transmute_copy(&None::<Env>) };
    let mut slots: Vec<Option<Slot>> = Vec::with_capacity(7);
    slots.extend([None, None]);
    if none != 0 || crate::runtime::jit::vec_words(&slots)? != vec {
        return None;
    }
    // SAFETY: a slot's value begins with its tag, inside the slot; whether an empty one
    // is marked there is what is read.
    let empty = unsafe { std::ptr::read_volatile((slots.as_ptr() as *const u8).add(offset_of!(Slot, value))) };
    if empty != none_tag {
        return None;
    }
    let (flag, value) = crate::runtime::jit::cell_words(RefCell::new(slots))?;
    let slots = offset_of!(Frame, slots) + value;
    Some(FrameLayout {
        parent: offset_of!(Frame, parent),
        remembered: offset_of!(Frame, remembered),
        flag: offset_of!(Frame, slots) + flag,
        ptr: slots + vec.ptr,
        len: slots + vec.len,
        slot_size: size_of::<Slot>(),
        slot_value: offset_of!(Slot, value),
        slot_const: offset_of!(Slot, is_const),
    })
}

/// The slots of the frame `hops` up, borrowed.
#[inline]
pub fn slots_at(env: &Env, hops: u32) -> std::cell::Ref<'_, Vec<Option<Slot>>> {
    frame_at(env, hops).slots.borrow()
}

/// The int at a position, without a copy of the value: `None` if it isn't declared yet or holds
/// something else.
#[inline]
pub fn read_int(env: &Env, hops: u32, index: u32) -> Option<i64> {
    match frame_at(env, hops).slots.borrow()[index as usize] {
        Some(Slot { value: Value::Int(n), .. }) => Some(n),
        _ => None,
    }
}

/// `x = f(x)` for the int `x` at a position, in place: whether it was done (the slot holds an
/// int, isn't a constant, and `f` gave one). Otherwise nothing changed.
#[inline]
pub fn update_int(env: &Env, hops: u32, index: u32, f: impl FnOnce(i64) -> Option<i64>) -> bool {
    match &mut frame_at(env, hops).slots.borrow_mut()[index as usize] {
        Some(Slot { value: Value::Int(n), is_const: false }) => match f(*n) {
            Some(r) => {
                *n = r;
                true
            }
            None => false,
        },
        _ => false,
    }
}

/// Write the slot at a position.
#[inline]
pub fn write(env: &Env, hops: u32, index: u32, value: Value) -> Result<(), WriteError> {
    let old = match &mut frame_at(env, hops).slots.borrow_mut()[index as usize] {
        Some(slot) if slot.is_const => return Err(WriteError::Const),
        Some(slot) => std::mem::replace(&mut slot.value, value),
        None => return Err(WriteError::Empty(value)),
    };
    drop(old);
    Ok(())
}

/// `write` of an int, made in the slot (a value passed through memory just after it was made is
/// read back wider than it was written: a stall).
#[inline]
pub fn write_int(env: &Env, hops: u32, index: u32, n: i64) -> Result<(), WriteError> {
    match &mut frame_at(env, hops).slots.borrow_mut()[index as usize] {
        Some(slot) if slot.is_const => Err(WriteError::Const),
        // An int over an int, in place: nothing to drop.
        Some(Slot { value: Value::Int(p), .. }) => {
            *p = n;
            Ok(())
        }
        Some(slot) => {
            let old = std::mem::replace(&mut slot.value, Value::Int(n));
            drop(old);
            Ok(())
        }
        None => Err(WriteError::Empty(Value::Int(n))),
    }
}

/// `s += piece` on the variable at a position, in place: see `grow`. `old` comes back when the
/// slot is a constant or empty, for the usual path and its errors.
pub fn append_at(env: &Env, hops: u32, index: u32, old: Str, piece: &str) -> Result<(), Str> {
    match &mut frame_at(env, hops).slots.borrow_mut()[index as usize] {
        Some(slot) if !slot.is_const => grow(&mut slot.value, old, piece),
        _ => Err(old),
    }
}

/// `x += piece` where `x` was `old` before `piece` was evaluated (5.3): when `target` still holds
/// that string, `old` goes first, so the string grows in place if `target` was its only other
/// holder. Otherwise `old` comes back.
pub fn grow(target: &mut Value, old: Str, piece: &str) -> Result<(), Str> {
    match target {
        Value::Str(s) if Str::ptr_eq(s, &old) => {
            drop(old);
            s.append(piece);
            Ok(())
        }
        _ => Err(old),
    }
}

/// Whether `f`'s scope declares `name`, by now or later (a `let` that hasn't run yet, 5.9).
pub fn scope_declares(f: &Frame, name: &str) -> bool {
    f.layout.iter().any(|n| &**n == name)
}

/// Where `name` is declared by now in `f` itself.
fn position(f: &Frame, name: &str) -> Option<usize> {
    let index = f.layout.iter().position(|n| &**n == name)?;
    f.slots.borrow()[index].is_some().then_some(index)
}

/// The value of `name` in `env` itself, and whether it is a constant.
pub fn own(env: &Env, name: &str) -> Option<(Value, bool)> {
    let i = position(env, name)?;
    env.slots.borrow()[i].as_ref().map(|slot| (slot.value.clone(), slot.is_const))
}

/// By name, innermost frame first, skipping what isn't declared yet.
pub fn lookup(env: &Env, name: &str) -> Option<Value> {
    chain(env).find_map(|f| Some(own(f, name)?.0))
}

/// By name, as `lookup` finds it.
pub fn assign(env: &Env, name: &str, value: Value) -> Result<(), AssignError> {
    let Some((f, index)) = chain(env).find_map(|f| Some((f, position(f, name)?))) else { return Err(AssignError::NotDeclared) };
    if f.parent.is_none() {
        return Err(AssignError::Builtin);
    }
    write(f, 0, index as u32, value).map_err(|_| AssignError::Const)
}

/// The frame's bindings in layout order, without what was never declared.
pub fn bindings(env: &Env) -> Vec<(Rc<str>, Value)> {
    let slots = env.slots.borrow();
    env.layout.iter().zip(slots.iter()).filter_map(|(name, slot)| slot.as_ref().map(|s| (name.clone(), s.value.clone()))).collect()
}

/// Every visible name, innermost frame first, each frame in declaration order (the did-you-mean
/// tie-break, 5.9), in two lists: the program's, then the builtins' (the frame at the root, which
/// has no parent). A name not declared yet isn't visible.
pub fn visible_names_split(env: &Env) -> (Vec<Rc<str>>, Vec<Rc<str>>) {
    let (mut own, mut builtins) = (Vec::new(), Vec::new());
    for f in chain(env) {
        let slots = f.slots.borrow();
        let names = f.layout.iter().zip(slots.iter()).filter(|(_, slot)| slot.is_some()).map(|(name, _)| name.clone());
        if f.parent.is_some() {
            own.extend(names);
        } else {
            builtins.extend(names);
        }
    }
    (own, builtins)
}

/// Take a frame's values out, to free them outside it; when none of them may hold others, they are freed here, in slot
/// order. The array stays with the frame, for the next one (`SPARE`).
pub fn take_values(env: &Env) -> Vec<Value> {
    let Ok(mut slots) = env.slots.try_borrow_mut() else { return Vec::new() };
    let mut own = std::mem::take(&mut *slots);
    drop(slots);
    let mut values = Vec::new();
    if own.iter().flatten().any(|slot| slot.value.holds_values()) {
        values.extend(own.iter_mut().filter_map(Option::take).map(|slot| slot.value));
    }
    own.clear();
    *env.slots.borrow_mut() = own;
    values
}

/// Items a check at a scope exit, or a recheck, looks at before it leaves the frame to the next
/// collection; values it holds at most (5.1).
const CHECK_BUDGET: usize = if cfg!(test) { 1_000 } else { 10_000_000 };
const MAX_NODES: usize = if cfg!(test) { 1_000 } else { 1_000_000 };
/// A remembered frame is checked again only once the frames left since its last check, times
/// this, reach what that check looked at: a big group costs each call a few items, not itself.
const RECHECK_RATE: usize = 8;
/// Values the program must make before the first collection.
const FIRST_COLLECTION: usize = 100_000;
/// A remembered frame whose last check looked at more is not walked again from another
/// frame's check: rechecks and collections see to it (5.1).
const SMALL_GROUP: u32 = 64;

/// The cycle collector of 5.1.
struct Gc {
    /// Frames left while something else still held them.
    remembered: Vec<Weak<Frame>>,
    /// How many of those were alive at the last collection or tidying.
    kept: usize,
    /// Remembered frames that a closure over them, or below them, has let go of since.
    recheck: Vec<Weak<Frame>>,
    /// `Counts::made` at the last collection, and how much more starts the next.
    since: usize,
    due: usize,
}

thread_local! {
    static GC: RefCell<Gc> = const {
        RefCell::new(Gc { remembered: Vec::new(), kept: 0, recheck: Vec::new(), since: 0, due: FIRST_COLLECTION })
    };
}

/// `Counts::at` while no frame is remembered.
const NEVER: usize = usize::MAX;

impl Gc {
    /// The `Counts::made` from which a scope being left has work for the collector: a recheck waits (0), or
    /// the next collection is due.
    fn at(&self) -> usize {
        match (self.remembered.is_empty(), self.recheck.is_empty()) {
            (_, false) => 0,
            (false, true) => self.since.saturating_add(self.due).min(NEVER - 1),
            (true, true) => NEVER,
        }
    }
}

/// Whether a scope being left has a recheck to do, and whether a collection is due.
#[inline]
fn work() -> (bool, bool) {
    if COUNTS.with(|c| c.made.get() < c.at.get()) { (false, false) } else { work_now() }
}

#[cold]
#[inline(never)]
fn work_now() -> (bool, bool) {
    let so_far = COUNTS.with(|c| c.made.get());
    GC.try_with(|g| {
        let g = g.borrow();
        (!g.recheck.is_empty(), !g.remembered.is_empty() && so_far >= g.since.saturating_add(g.due))
    })
    .unwrap_or((false, false))
}

/// A closure over `env` is going and leaves at most one holder: each remembered frame from `env`
/// up may be garbage now, so it is checked again at the next scope exit. Not a `leaf`: a cycle
/// through it goes on through its parent, which is looked at too.
#[inline]
pub fn closure_dropped(env: &Env) {
    // Only a remembered frame is acted on.
    if COUNTS.with(|c| c.at.get()) == NEVER {
        return;
    }
    closure_dropped_checked(env);
}

#[inline(never)]
fn closure_dropped_checked(env: &Env) {
    for f in chain(env) {
        if f.remembered.get() && !f.queued.get() && !leaf(f) {
            let queued = GC.try_with(|g| g.try_borrow_mut().map(|mut g| g.recheck.push(Rc::downgrade(f))).is_ok());
            if queued == Ok(true) {
                COUNTS.with(|c| c.at.set(0));
                f.queued.set(true);
            }
        }
    }
}

/// Called when `env` goes out of scope. A closure over the frame that the frame itself holds,
/// in a slot or in a list or dict in one, makes an `Rc` cycle. If only that cycle holds the
/// frame now, its slots are cleared so it goes; if something else still does (a closure that
/// was returned), it is remembered, for rechecks and collections (5.1).
#[inline]
pub fn leave(env: Env) {
    let ticks = tick();
    // The usual frame: the collector has nothing to do, and no closure was made over it.
    if env.closures.get() == 0 && COUNTS.with(|c| c.made.get() < c.at.get()) {
        pool(env);
        return;
    }
    leave_checked(env, ticks);
}

/// `leave` when the collector may have work, or a closure was made over the frame.
#[inline(never)]
fn leave_checked(env: Env, ticks: u32) {
    let (pending, due) = work();
    if pending {
        recheck(ticks);
    }
    // Nothing else holds it, so no closure does: it goes when `env` does.
    if env.closures.get() == 0 || Rc::strong_count(&env) == 1 {
        pool(env);
        if due {
            collect();
        }
        return;
    }
    trim(&env);
    // What trim let go of held the last closure over it, and what is left reaches no other frame:
    // the walk would find this one garbage and nothing else (5.1). Or it keeps nothing: a cycle through
    // it is one through its parent, which is looked at when it is left.
    if hollow(&env) || Rc::strong_count(&env) == 1 && env.slots.borrow().iter().flatten().all(|s| leads_nowhere(&s.value)) {
        pool(env);
        if due {
            collect();
        }
        return;
    }
    let weight = match weight_of_leaf(&env) {
        Some(weight) => weight,
        None => match walk(std::slice::from_ref(&env), true, CHECK_BUDGET, MAX_NODES) {
            Some(found) if !found.dead.is_empty() => {
                // Garbage: nothing it holds counts, and a collection that is due runs (5.1).
                free(found.frames);
                drop(env);
                if due {
                    collect();
                }
                return;
            }
            Some(found) => {
                // What it holds now waits for a collection, as if made now: strings, bytes and
                // handles too, which `made` doesn't see; each once until then.
                made(found.held);
                COUNTED.with(|c| c.borrow_mut().extend(found.counted));
                found.work
            }
            None => CHECK_BUDGET,
        },
    };
    env.weight.set(u32::try_from(weight).unwrap_or(u32::MAX));
    env.checked.set(ticks);
    env.remembered.set(true);
    let _ = GC.try_with(|g| {
        let mut g = g.borrow_mut();
        g.remembered.push(Rc::downgrade(&env));
        // A dead entry keeps its frame's memory: tidy once they could outnumber the rest.
        if g.remembered.len() >= 2 * g.kept.max(512) {
            g.remembered.retain(|w| w.strong_count() > 0);
            g.kept = g.remembered.len();
        }
        COUNTS.with(|c| c.at.set(g.at()));
    });
    drop(env);
    if due {
        collect();
    }
}

/// Whether nothing made in the scope uses its names (`Names::hollow`). A walk sees no slots in such a
/// frame and doesn't count it as work, so compiled code may leave it out (`stand_in`).
fn hollow(env: &Env) -> bool {
    env.layout.hollow()
}

/// What a function made in a scope that compiled code gave no frame, as it is `hollow`, has for that
/// frame (5.12): not counted as made (the scope's registers are), and nothing to leave.
pub fn stand_in(parent: &Env) -> Env {
    thread_local!(static NONE: Layout = Layout::default());
    NONE.with(|none| borrowed(none, Vec::new(), Some(parent)))
}

/// Whether no value in the frame leads to another: at a glance, so not when it holds a long list or
/// dict. A call of a closure lets go of the call's copy each time, over such a frame as a rule.
fn leaf(env: &Env) -> bool {
    const GLANCE: usize = 8;
    env.slots.try_borrow().is_ok_and(|slots| {
        slots.iter().flatten().all(|s| match &s.value {
            Value::List(l) => l.try_borrow().is_ok_and(|l| l.len() <= GLANCE && l.iter().all(leads_nowhere)),
            Value::Dict(d) => d.try_borrow().is_ok_and(|d| d.len() <= GLANCE && d.values().all(leads_nowhere)),
            v => leads_nowhere(v),
        })
    })
}

/// What a walk from `env`, held by more than the scope leaving it, finds the work to be when nothing
/// can be garbage: its values lead nowhere and weigh nothing, and its parent has other holders, so the
/// walk ends there.
fn weight_of_leaf(env: &Env) -> Option<usize> {
    if env.parent.as_ref().is_some_and(|p| Rc::strong_count(p) == 1) {
        return None;
    }
    let mut n = 1 + usize::from(env.parent.as_ref().is_some_and(|p| !hollow(p)));
    for slot in env.slots.borrow().iter().flatten() {
        if !leads_nowhere(&slot.value) || weight(&slot.value).is_some() {
            return None;
        }
        n += 1;
    }
    debug_assert!(matches!(walk(std::slice::from_ref(env), true, CHECK_BUDGET, MAX_NODES), Some(f) if f.dead.is_empty() && f.held == 0 && f.work == n));
    Some(n)
}

/// The scope of `env` ended while a closure holds its frame (5.6): what no function made inside
/// the scope uses goes now, in slot order, so a closure keeps only the variables functions of
/// its scope use. A slot cleared so reads as not declared, which only those functions could ask.
fn trim(env: &Env) {
    let gone: Vec<Slot> = {
        let mut slots = env.slots.borrow_mut();
        slots.iter_mut().enumerate().filter(|(i, _)| !env.layout.kept(*i)).filter_map(|(_, s)| s.take()).collect()
    };
    drop(gone);
}

/// A compiled scope's registers being left (INTERNALS 5.12): what `leave` does for a frame no
/// closure was made over, in its order. The frames-left count and any recheck first, then its
/// values go, in slot order, then a collection if one is due.
#[inline]
pub fn leave_registers(regs: &mut [Option<Value>]) {
    let ticks = tick();
    if COUNTS.with(|c| c.made.get() < c.at.get()) {
        empty_registers(regs);
        return;
    }
    leave_registers_checked(regs, ticks);
}

#[inline(never)]
fn leave_registers_checked(regs: &mut [Option<Value>], ticks: u32) {
    let (pending, due) = work_now();
    if pending {
        recheck(ticks);
    }
    empty_registers(regs);
    if due {
        collect();
    }
}

/// Where this thread's collector counters are, for machine code (INTERNALS 5.13), which does
/// `made` and the common case of `leave_registers` itself.
pub fn counters() -> *const Counts {
    COUNTS.with(std::ptr::from_ref)
}

/// Registers emptied in order, as `pool` empties a frame's slots. A scalar needs no drop.
#[inline]
pub fn empty_registers(regs: &mut [Option<Value>]) {
    for r in regs.iter_mut() {
        match r {
            Some(Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_)) => std::mem::forget(r.take()),
            _ => *r = None,
        }
    }
}

/// A call frame's values moved out to a compiled body's registers (5.12); `put_values` moves
/// them back before the frame is left.
pub fn take_values_for_registers(env: &Env, regs: &mut [Option<Value>]) {
    let mut slots = env.slots.borrow_mut();
    for (r, slot) in regs.iter_mut().zip(slots.iter_mut()) {
        *r = slot.take().map(|s| s.value);
    }
}

pub fn put_values(env: &Env, regs: &mut [Option<Value>], consts: &[bool]) {
    let mut slots = env.slots.borrow_mut();
    for ((slot, r), &is_const) in slots.iter_mut().zip(regs.iter_mut()).zip(consts) {
        *slot = r.take().map(|value| Slot { value, is_const });
    }
}

thread_local! {
    /// The interpreter's registers, for `Frame.window`.
    static WINDOWS: Cell<*const Vec<Option<Value>>> = const { Cell::new(std::ptr::null()) };
}

/// `take_values_for_registers` for framed code (5.12), into the registers from `base` on: the values
/// of the slots `in_frame` doesn't mark. Until `put_values_not_in`, a walk finds them there.
pub fn take_values_not_in(env: &Env, all: &mut Vec<Option<Value>>, base: usize, in_frame: &[bool]) {
    window_at(env, all, base);
    let regs = &mut all[base..base + in_frame.len()];
    let mut slots = env.slots.borrow_mut();
    for ((r, slot), &stays) in regs.iter_mut().zip(slots.iter_mut()).zip(in_frame) {
        if !stays {
            *r = slot.take().map(|s| s.value);
        }
    }
}

/// `env`'s values that its slots lack are in the registers from `base` on.
pub fn window_at(env: &Env, all: &Vec<Option<Value>>, base: usize) {
    WINDOWS.with(|w| w.set(all));
    env.window.set(u32::try_from(base + 1).expect("a register"));
}

/// The frame a compiled call runs in, made for it, given to the call: a place for its handle
/// that stays while the call runs, which reads it out at its end and leaves the frame.
pub fn lend(env: Env) -> *const Env {
    let at = env.me.get();
    // SAFETY: the frame holds the place, and the handle in it holds the frame. No one else writes
    // there: a frame has one call.
    unsafe { (*at).write(env) }
}

pub fn put_values_not_in(env: &Env, all: &mut [Option<Value>], base: usize, consts: &[bool], in_frame: &[bool]) {
    env.window.set(0);
    let regs = &mut all[base..base + in_frame.len()];
    let mut slots = env.slots.borrow_mut();
    for (((slot, r), &is_const), &stays) in slots.iter_mut().zip(regs.iter_mut()).zip(consts).zip(in_frame) {
        if !stays {
            *slot = r.take().map(|value| Slot { value, is_const });
        }
    }
}

/// A frame that holds `slots`, not counted as made (`new_frame` counts its own). A compiled scope
/// lends its registers so to code that needs a real frame (5.6); `unborrow` gives them back.
pub fn borrowed(layout: &Layout, slots: Vec<Option<Slot>>, parent: Option<&Env>) -> Env {
    Rc::new(Frame {
        layout: layout.clone(),
        slots: RefCell::new(slots),
        parent: parent.cloned(),
        closures: Cell::new(0),
        remembered: Cell::new(false),
        queued: Cell::new(false),
        weight: Cell::new(0),
        checked: Cell::new(0),
        born: Cell::new(COUNTS.with(|c| c.ticks.get())),
        window: Cell::new(0),
        me: UnsafeCell::new(MaybeUninit::uninit()),
    })
}

/// The slots of a frame from `borrowed`.
pub fn unborrow(env: &Env) -> Vec<Option<Slot>> {
    std::mem::take(&mut *env.slots.borrow_mut())
}

/// A frame being left: kept emptied for `new_frame` when nothing else holds it (a closure over it
/// would) or can find it (no weak handle: the collector's lists) and the collector isn't keeping
/// it; else dropped. Its values go first, then its parent, as when it is dropped. It counts no frame
/// left: a loop's shared frame was left by its `end_iteration`s.
pub fn pool(mut env: Env) {
    if env.remembered.get() || env.queued.get() || Rc::weak_count(&env) != 0 {
        return;
    }
    let Some(f) = Rc::get_mut(&mut env) else { return };
    // Emptied in place: the next frame of the same layout needn't size the array again. A
    // scalar (an int, a bool) needs no drop.
    for slot in f.slots.get_mut().iter_mut() {
        match slot {
            Some(Slot { value: Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_), .. }) => std::mem::forget(slot.take()),
            _ => *slot = None,
        }
    }
    f.parent = None;
    let _ = POOL.try_with(|p| {
        let mut pool = p.borrow_mut();
        if pool.len() < MAX_SPARE {
            pool.push(env);
        }
    });
}

/// The frame a loop's iterations share (`Body.reusable`) for its next iteration: made on the
/// first, and for each later one renewed as `new_frame` would make it, so the collector sees each
/// iteration as a frame made, of its own age (5.1, 5.6).
#[inline]
pub fn shared_frame<'a>(shared: &'a mut Option<Env>, layout: &Layout, parent: &Env) -> &'a Env {
    match shared {
        Some(env) => {
            made(layout.len() + 1);
            env.born.set(COUNTS.with(|c| c.ticks.get()));
            env.weight.set(0);
            env.checked.set(0);
            env
        }
        None => shared.insert(new_frame(layout, Some(parent))),
    }
}

/// A loop iteration ending in its shared frame: what `leave` does, in its order. The frames-left
/// count and any recheck first, then the values go, then a collection if one is due (5.1, 5.6).
/// They go under one borrow: no value can lead back to this frame, as no closure can be made
/// over it (`Body.reusable`), so no drop can look at its slots.
pub fn end_iteration(env: &Env) {
    let ticks = tick();
    let (pending, due) = work();
    if pending {
        recheck(ticks);
    }
    // A scalar needs no drop (as in `pool`).
    for slot in env.slots.borrow_mut().iter_mut() {
        match slot {
            Some(Slot { value: Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_), .. }) => std::mem::forget(slot.take()),
            _ => *slot = None,
        }
    }
    if due {
        collect();
    }
}

/// Check the remembered frames a closure has let go of, each once the frames left since its
/// last check pay for it; the rest wait for a collection.
fn recheck(ticks: u32) {
    let Ok(mut frames) = GC.try_with(|g| {
        let mut g = g.borrow_mut();
        let frames = std::mem::take(&mut g.recheck);
        COUNTS.with(|c| c.at.set(g.at()));
        frames
    }) else {
        return;
    };
    // Outermost first: freeing it frees what is below it too.
    for env in frames.iter().rev().filter_map(Weak::upgrade) {
        env.queued.set(false);
        let paid = (ticks.wrapping_sub(env.checked.get()) as usize + 1).saturating_mul(RECHECK_RATE);
        if !env.remembered.get() || paid < env.weight.get() as usize {
            continue;
        }
        match walk(std::slice::from_ref(&env), true, CHECK_BUDGET, MAX_NODES) {
            Some(found) if !found.dead.is_empty() => free(found.frames),
            found => {
                let weight = found.map_or(CHECK_BUDGET, |f| f.work);
                env.weight.set(u32::try_from(weight).unwrap_or(u32::MAX));
                env.checked.set(ticks);
            }
        }
    }
    // Its memory for the next ones, unless a drop here queued some.
    frames.clear();
    let _ = GC.try_with(|g| {
        let mut g = g.borrow_mut();
        if g.recheck.is_empty() {
            g.recheck = frames;
        }
    });
}

/// Check every remembered frame together, with no budget: this frees a cycle through several of
/// them, one made after its frame was left, one a dropped list or dict let go of, and one too big
/// for a check at a scope exit. The next comes once the program has made as many values as this
/// one found alive, so the work stays in proportion to the program's and garbage to what lives.
pub fn collect() {
    let Ok(weak) = GC.try_with(|g| std::mem::take(&mut g.borrow_mut().remembered)) else { return };
    let seeds: Vec<Env> = weak.iter().filter_map(Weak::upgrade).filter(|f| f.remembered.get()).collect();
    drop(weak);
    let found = walk(&seeds, false, usize::MAX, usize::MAX);
    let mut dead = vec![false; seeds.len()];
    for &k in found.as_ref().map_or(&[][..], |f| &f.dead) {
        dead[k] = true;
    }
    let kept: Vec<Weak<Frame>> = seeds.iter().zip(dead).filter(|(_, d)| !d).map(|(f, _)| Rc::downgrade(f)).collect();
    // (`None`: more than a walk can count, so it is the last one.)
    let live = found.as_ref().map_or(usize::MAX, |f| f.live);
    let _ = GC.try_with(|g| {
        let mut g = g.borrow_mut();
        g.remembered.extend(kept);
        g.kept = g.remembered.len();
        g.since = COUNTS.with(|c| c.made.get());
        COUNTED.with(|c| c.borrow_mut().clear());
        g.due = FIRST_COLLECTION.max(live);
        COUNTS.with(|c| c.at.set(g.at()));
    });
    drop(seeds);
    if let Some(found) = found {
        free(found.frames);
    }
}

/// Clear frames nothing outside reaches, so their cycles go.
fn free(frames: Vec<Env>) {
    let mut values = Vec::new();
    for f in &frames {
        f.remembered.set(false);
        values.extend(take_values(f));
    }
    drop(frames);
    release(values);
}

/// A frame, list, dict, function or error that a walk reached: the reference it was reached by,
/// copied without being counted, so never dropped.
enum Node {
    Frame(ManuallyDrop<Env>),
    List(ManuallyDrop<List>),
    Dict(ManuallyDrop<Dict>),
    Func(ManuallyDrop<Func>),
    Error(ManuallyDrop<Rc<ErrorValue>>),
}

impl Node {
    fn addr(&self) -> usize {
        match self {
            Node::Frame(f) => Rc::as_ptr(f) as usize,
            Node::List(l) => l.addr(),
            Node::Dict(d) => d.addr(),
            Node::Func(f) => f.addr(),
            Node::Error(e) => Rc::as_ptr(e) as usize,
        }
    }

    /// Calls `f` on each reference it holds while `f` returns true. One being changed right now
    /// is taken to hold nothing, which only makes more look held.
    fn each(&self, f: &mut dyn FnMut(Ref<'_>) -> bool) -> bool {
        match self {
            Node::Frame(env) => {
                if let (false, Ok(slots)) = (hollow(env), env.slots.try_borrow()) {
                    let window = env.window.get() as usize;
                    for (i, slot) in slots.iter().enumerate() {
                        let value = match slot {
                            Some(slot) => Some(&slot.value),
                            // SAFETY: `take_values_not_in` set both, for the registers of the
                            // thread's interpreter, which outlive the run of the framed code; a
                            // walk runs no code that could move them. That one register alone is
                            // read: a scope being left has others borrowed.
                            None if window != 0 => unsafe {
                                let regs = &*WINDOWS.get();
                                debug_assert!(window - 1 + i < regs.len());
                                (*regs.as_ptr().add(window - 1 + i)).as_ref()
                            },
                            None => None,
                        };
                        if value.is_some_and(|v| !f(Ref::Value(v))) {
                            return false;
                        }
                    }
                }
                env.parent.as_ref().is_none_or(|p| f(Ref::Frame(p)))
            }
            Node::List(l) => l.try_borrow().map_or(true, |items| items.iter().all(|v| f(Ref::Value(v)))),
            Node::Dict(d) => d.try_borrow().map_or(true, |map| map.values().all(|v| f(Ref::Value(v)))),
            Node::Func(func) => match &***func {
                Callable::Closure { env, .. } => f(Ref::Frame(env)),
                Callable::Waiting { resolved, .. } => resolved.get().is_none_or(|v| f(Ref::Value(v))),
                _ => true,
            },
            Node::Error(e) => f(Ref::Value(&e.data)) && f(Ref::Value(&e.cause)),
        }
    }
}

/// A value a walk doesn't go into (`Ref::target` gives `None`): it can't lead to a frame.
fn leads_nowhere(v: &Value) -> bool {
    !matches!(v, Value::List(_) | Value::Dict(_) | Value::Func(_) | Value::Error(_))
}

/// How many items a list or dict has whose items all lead nowhere, each that weighs something given to `f`; `None`
/// for any other value, and for one of more than `most` items.
fn each_plain(v: &Value, most: usize, f: impl FnMut(&Value)) -> Option<usize> {
    match v {
        Value::List(l) => {
            let items = l.try_borrow().ok().filter(|items| items.len() <= most && items.iter().all(leads_nowhere))?;
            items.iter().filter(|v| weight(v).is_some()).for_each(f);
            Some(items.len())
        }
        Value::Dict(d) => {
            let map = d.try_borrow().ok().filter(|map| map.len() <= most && map.values().all(leads_nowhere))?;
            map.values().filter(|v| weight(v).is_some()).for_each(f);
            Some(map.len())
        }
        _ => None,
    }
}

/// A reference a walk follows.
enum Ref<'a> {
    Value(&'a Value),
    Frame(&'a Env),
}

impl Ref<'_> {
    /// The address of what it points at and that value's holders; `None` for a value that holds
    /// nothing a walk follows (an int, a string, a handle).
    fn target(&self) -> Option<(usize, usize)> {
        Some(match self {
            Ref::Frame(f) => (Rc::as_ptr(f) as usize, Rc::strong_count(f)),
            Ref::Value(Value::List(l)) => (l.addr(), l.strong_count()),
            Ref::Value(Value::Dict(d)) => (d.addr(), d.strong_count()),
            Ref::Value(Value::Func(f)) => (f.addr(), f.strong_count()),
            Ref::Value(Value::Error(e)) => (Rc::as_ptr(e) as usize, Rc::strong_count(e)),
            Ref::Value(_) => return None,
        })
    }

    /// # Safety
    /// The node must not be used once what it was reached by may have changed.
    unsafe fn node(&self) -> Option<Node> {
        unsafe fn copy<T>(at: &T) -> ManuallyDrop<T> {
            // SAFETY: never dropped, and used only while `at` holds its value (the caller's).
            unsafe { ManuallyDrop::new(std::ptr::read(at)) }
        }
        // SAFETY: the caller's.
        unsafe {
            Some(match self {
                Ref::Frame(f) => Node::Frame(copy(*f)),
                Ref::Value(Value::List(l)) => Node::List(copy(l)),
                Ref::Value(Value::Dict(d)) => Node::Dict(copy(d)),
                Ref::Value(Value::Func(f)) => Node::Func(copy(f)),
                Ref::Value(Value::Error(e)) => Node::Error(copy(e)),
                Ref::Value(_) => return None,
            })
        }
    }
}

/// A value a walk reached. A program may have millions: 40 bytes each.
struct Entry {
    node: Node,
    /// How many of its holders weren't found among the walked ones (`left`).
    left: u32,
    /// Where its own references start in the walk's list of them, and how many they are.
    edges: (u32, u32),
    items: usize,
    /// It was the first to reach a string, bytes or a handle that weighs something.
    heavy: bool,
    walked: bool,
    /// Not to be walked.
    closed: bool,
}

const _: () = assert!(size_of::<Entry>() == 40);

/// What stays of `holders` until a walk finds them, one by one. `u32::MAX` stands for so many or more and is
/// never counted down: such a value lives.
fn left(holders: usize) -> u32 {
    u32::try_from(holders).unwrap_or(u32::MAX)
}

/// Hashes an address with one multiplication: a program doesn't choose its addresses, so it can't make them collide.
#[derive(Default)]
struct Address(u64);

impl Hasher for Address {
    fn write_usize(&mut self, at: usize) {
        let m = u128::from(at as u64) * 0x9e37_79b9_7f4a_7c15;
        self.0 = m as u64 ^ (m >> 64) as u64;
    }

    fn write(&mut self, _: &[u8]) {
        unreachable!("only addresses");
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

type ByAddress = BuildHasherDefault<Address>;

/// Where the values a walk reached are in its list, by address: in each place the low half of an address (in blocks of
/// 16 bytes) and the value's position from 1 on; 0 is a free one. At most half of them are taken, and past one that
/// another has the next is looked at.
struct Places {
    all: Vec<(u32, u32)>,
    /// What is left of a hash of 64 bits shifted by it is a place: its top bits, which spread addresses at any one
    /// distance from each other.
    shift: u32,
}

impl Places {
    fn of(nodes: &[Entry]) -> Places {
        let all = vec![(0, 0); (nodes.len() * 4).next_power_of_two()];
        let mut places = Places { shift: all.len().leading_zeros() + 1, all };
        for (k, e) in nodes.iter().enumerate() {
            let addr = e.node.addr();
            if let Err(at) = places.find(nodes, addr) {
                places.all[at] = ((addr >> 4) as u32, k as u32 + 1);
            }
        }
        places
    }

    /// The value at `addr`, or the free place for it.
    fn find(&self, nodes: &[Entry], addr: usize) -> Result<u32, usize> {
        let last = self.all.len() - 1;
        let mut at = (((addr >> 4) as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> self.shift) as usize;
        loop {
            match self.all[at] {
                (_, 0) => return Err(at),
                (low, k) if low == (addr >> 4) as u32 && nodes[k as usize - 1].node.addr() == addr => return Ok(k - 1),
                _ => at = (at + 1) & last,
            }
        }
    }
}

/// What a walk found.
struct Found {
    /// The seeds nothing outside reaches, by position.
    dead: Vec<usize>,
    /// Every frame nothing outside reaches, the seeds among them.
    frames: Vec<Env>,
    /// Items looked at, and those of them in values that live; in a collection with what the strings,
    /// bytes and handles weigh that live.
    work: usize,
    live: usize,
    /// What the strings, bytes and handles looked at weigh, in items (5.1).
    held: usize,
    /// In a check at a scope exit, their addresses: the check that counts `held` marks them
    /// counted (`COUNTED`), one that doesn't leaves them for the next.
    counted: Vec<usize>,
}

/// A handle's weight in items: its object, in another process, could be big.
const HANDLE_WEIGHT: usize = 1_000;

/// What a value that holds nothing a walk follows weighs, in items of 16 bytes, and its address.
/// Who else holds it doesn't matter: a value shared when its frame is left may be the garbage's
/// alone later.
fn weight(v: &Value) -> Option<(usize, usize)> {
    match v {
        Value::Str(s) if s.len() >= 16 => Some((s.addr(), s.len() / 16)),
        Value::Bytes(b) if b.len() >= 16 => Some((Rc::as_ptr(b) as *const u8 as usize, b.len() / 16)),
        Value::Handle(h) => Some((Rc::as_ptr(h) as usize, HANDLE_WEIGHT)),
        _ => None,
    }
}

/// How many hold a value that has a `weight`.
fn holders(v: &Value) -> usize {
    match v {
        Value::Str(s) => s.strong_count(),
        Value::Bytes(b) => Rc::strong_count(b),
        Value::Handle(h) => Rc::strong_count(h),
        _ => 0,
    }
}

/// Whether `f` is a frame below `seed`'s: its own nested calls and bodies.
fn below(f: &Frame, seed: usize) -> bool {
    f.parent.as_ref().is_some_and(|p| chain(p).any(|f| Rc::as_ptr(f) as usize == seed))
}

/// A walk's lists, kept for the next one so a small walk allocates nothing.
struct Scratch {
    nodes: Vec<Entry>,
    edges: Vec<u32>,
    todo: Vec<u32>,
    live: Vec<bool>,
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = const { RefCell::new(Scratch { nodes: Vec::new(), edges: Vec::new(), todo: Vec::new(), live: Vec::new() }) };
}

/// Whether anything outside the values reached from `seeds` still reaches each of them. Every
/// frame, list, dict, function and error reached is counted with its references from the walked
/// ones; one with more holders than that is held from outside, so it lives, with all it reaches
/// (followed along each value's own references, so linear). A reference the walk misses only
/// makes more look held, so a wrong answer can keep memory but never frees what is in use.
/// `lazy`: a value is walked only once all its holders are found among walked ones, so what the
/// rest of the program shares (data passed in, a running frame, another call's function) costs
/// nothing. Nor is a frame older than the seeds, or one checked before whose group was big: it was
/// checked when it was left, and a chain of closures, each over the frame before (built by a loop
/// or by recursion), would make every walk go back to the first one. `None`: more than `budget`
/// items or `max_nodes` values, or more of either than a `u32` counts.
fn walk(seeds: &[Env], lazy: bool, budget: usize, max_nodes: usize) -> Option<Found> {
    // Made in place: copied out, it cost more than a small walk.
    let mut found = None;
    let _ = SCRATCH.try_with(|s| {
        let mut s = s.borrow_mut();
        walk_in(&mut found, &mut s, seeds, lazy, budget, max_nodes);
        s.nodes.clear();
        s.edges.clear();
        s.todo.clear();
        s.live.clear();
        // A big walk's lists go, not kept for the rest of the run.
        if s.nodes.capacity() > 4096 || s.edges.capacity() > 16384 {
            *s = Scratch { nodes: Vec::new(), edges: Vec::new(), todo: Vec::new(), live: Vec::new() };
        }
    });
    found
}

/// `walk` into `out` with its lists, empty. It runs no code of the program's and drops no value, so what it reaches
/// stays as it is until it returns: its nodes are copies nobody counts.
fn walk_in(out: &mut Option<Found>, scratch: &mut Scratch, seeds: &[Env], lazy: bool, mut budget: usize, max_nodes: usize) {
    let Scratch { nodes, edges, todo, live } = scratch;
    let n = seeds.len();
    if n > u32::MAX as usize {
        return;
    }
    // A seed's owner is a holder that isn't a reference from a walked value.
    // SAFETY: as above.
    let entry = |f: &Env, holders| Entry { node: unsafe { Ref::Frame(f).node() }.expect("a frame"), left: left(holders), edges: (0, 0), items: 0, heavy: false, walked: true, closed: false };
    nodes.extend(seeds.iter().map(|s| entry(s, Rc::strong_count(s) - 1)));
    let youngest = seeds.iter().map(|s| s.born.get()).max().unwrap_or(0);
    let checked = seeds.first().map_or(0, |s| Rc::as_ptr(s) as usize);
    let mut found = Found { dead: Vec::new(), frames: Vec::new(), work: 0, live: 0, held: 0, counted: Vec::new() };
    let mut seen: HashSet<usize, ByAddress> = HashSet::default();
    // Lists and dicts that are in no node (`each_plain`).
    let mut plain = 0;
    todo.extend((0..n as u32).rev());
    // A collection begins with the module's frame, which lives: what garbage shares with its data is seen to live at once.
    // (Above it is only that of the builtins.)
    let module = seeds.first().and_then(|s| chain(s).take_while(|f| f.parent.is_some()).last());
    let module = module.filter(|m| !lazy && !seeds.iter().any(|s| Rc::ptr_eq(s, m)));
    if let Some(module) = module {
        todo.push(n as u32);
        nodes.push(entry(module, Rc::strong_count(module)));
    }
    // Found by address in that list while it is short, then through a table.
    let mut places = (n >= 32).then(|| Places::of(nodes));
    while let Some(k) = todo.pop() {
        let k = k as usize;
        // SAFETY: as above; a copy, as `nodes` grows under it.
        let node = ManuallyDrop::new(unsafe { std::ptr::read(&nodes[k].node) });
        let first = edges.len();
        // A frame that keeps nothing isn't work, wherever a run has one (`stand_in`).
        let skips = |r: &Ref<'_>| matches!(r, Ref::Frame(f) if hollow(f));
        let own = usize::from(!matches!(&*node, Node::Frame(f) if hollow(f)));
        let mut items = own;
        let mut held = 0;
        let mut over = false;
        let mut weigh = |v: &Value| {
            if let Some((at, w)) = weight(v) {
                // Once per walk, and in a check at a scope exit once until the next
                // collection: a value many frames reach counts once.
                if seen.insert(at) && (!lazy || !COUNTED.with(|c| c.borrow().contains(&at))) {
                    held += w;
                    if lazy {
                        found.counted.push(at);
                    }
                }
            }
        };
        node.each(&mut |r| {
            if budget == 0 {
                over = true;
                return false;
            }
            budget -= 1;
            items += usize::from(!skips(&r)) * own;
            let Some((addr, count)) = r.target() else {
                match r {
                    Ref::Value(v) if weight(v).is_some() => weigh(v),
                    _ => {}
                }
                return true;
            };
            if let (1, Ref::Value(v)) = (count, &r) {
                // Data that only this value holds and that leads nowhere lives as it does: with it, in no node.
                if let Some(many) = each_plain(v, budget, &mut weigh) {
                    items += 1 + many;
                    plain += 1;
                    budget -= many;
                    return true;
                }
            }
            let known = match &places {
                Some(all) => all.find(nodes, addr),
                None => nodes.iter().position(|e| e.node.addr() == addr).map(|j| j as u32).ok_or(0),
            };
            let j = match known {
                Ok(j) => {
                    let e = &mut nodes[j as usize];
                    if e.left != u32::MAX {
                        e.left = e.left.saturating_sub(1);
                    }
                    // Every holder found: walk it too.
                    if e.left == 0 && !e.walked && !e.closed {
                        e.walked = true;
                        todo.push(j);
                    }
                    j
                }
                Err(at) => {
                    // SAFETY: as above.
                    let Some(node) = (unsafe { r.node() }) else { return true };
                    let j = nodes.len() as u32;
                    // Made before the frame checked (wrapping like the ticks), or checked before
                    // with a big group and not the checked frame's own nested call: a chain built
                    // by recursion would be walked at every level.
                    let closed = lazy
                        && matches!(&node, Node::Frame(f) if (youngest.wrapping_sub(f.born.get()) as i32) > 0
                            || (f.remembered.get() && f.weight.get() > SMALL_GROUP && !below(f, checked)));
                    let walked = !lazy || (count == 1 && !closed);
                    nodes.push(Entry { node, left: left(count - 1), edges: (0, 0), items: 0, heavy: false, walked, closed });
                    match &mut places {
                        Some(Places { all, .. }) if nodes.len() * 2 <= all.len() => all[at] = ((addr >> 4) as u32, j + 1),
                        None if j < 32 => {}
                        _ => {
                            places = None; // (Its memory first.)
                            places = Some(Places::of(nodes));
                        }
                    }
                    if walked {
                        todo.push(j);
                    }
                    j
                }
            };
            edges.push(j);
            true
        });
        if over || nodes.len() + plain > max_nodes || nodes.len().max(edges.len()) > u32::MAX as usize {
            return;
        }
        nodes[k].edges = (first as u32, (edges.len() - first) as u32);
        nodes[k].items = items;
        nodes[k].heavy = held > 0;
        found.work += items;
        found.held += held;
    }
    drop(places);
    // What something outside holds lives, with all it reaches.
    live.resize(nodes.len(), false);
    todo.extend((0..nodes.len() as u32).filter(|&k| nodes[k as usize].left > 0));
    while let Some(k) = todo.pop() {
        if !std::mem::replace(&mut live[k as usize], true) {
            let (first, many) = nodes[k as usize].edges;
            todo.extend_from_slice(&edges[first as usize..][..many as usize]);
        }
    }
    let mut heavy = false;
    for (k, (e, &l)) in nodes.iter().zip(live.iter()).enumerate() {
        if l {
            found.live += e.items;
            continue;
        }
        heavy |= e.heavy;
        if k < n {
            found.dead.push(k);
        }
        if let Node::Frame(f) = &e.node {
            found.frames.push(Env::clone(f));
        }
    }
    // A string, bytes or a handle lives too, unless garbage alone holds it. (Only a collection asks.)
    if !lazy {
        found.live += found.held - if heavy { weight_of_garbage(nodes, live) } else { 0 };
    }
    *out = Some(found);
}

/// What the strings, bytes and handles weigh that a collection's garbage alone holds.
fn weight_of_garbage(nodes: &[Entry], live: &[bool]) -> usize {
    let mut all = 0;
    // How many of their holders were found, of those that have more than one.
    let mut found: HashMap<usize, usize, ByAddress> = HashMap::default();
    let mut look = |v: &Value| {
        let Some((at, w)) = weight(v) else { return };
        let holders = holders(v);
        let known = if holders == 1 { &mut 0 } else { found.entry(at).or_default() };
        *known += 1;
        if *known == holders {
            all += w;
        }
    };
    for (e, _) in nodes.iter().zip(live).filter(|(_, &l)| !l) {
        e.node.each(&mut |r| {
            if let Ref::Value(v) = r {
                look(v);
                if r.target().is_some_and(|(_, count)| count == 1) {
                    each_plain(v, usize::MAX, &mut look);
                }
            }
            true
        });
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::ast::{ExprKind, StmtKind};
    use crate::syntax::parser::parse_str;

    /// A closure over `frame`.
    fn closure_over(frame: &Env) -> Value {
        let prog = parse_str("let f = () => 1").unwrap();
        let StmtKind::Let(_, Some(e)) = &prog[0].kind else { panic!("let") };
        let ExprKind::Func(decl) = &e.kind else { panic!("func") };
        frame.closures.set(frame.closures.get() + 1);
        Value::func(Callable::Closure { decl: decl.clone(), env: frame.clone(), name: "f".into() })
    }

    /// A closure over `frame`, stored in `frame` (the cycle of a local `func`).
    fn closure_in(frame: &Env) -> Value {
        let f = closure_over(frame);
        declare(frame, "f".into(), f.clone(), false);
        f
    }

    /// A frame the tests declare names in: one no resolver walked, so not `hollow`.
    fn frame() -> Env {
        new_frame(&Rc::new(["f", "box", "shared", "me", "big"].map(Rc::from).into_iter().collect()), None)
    }

    #[test]
    fn leaving_a_frame_frees_its_closure_cycle() {
        let frame = frame();
        let weak = Rc::downgrade(&frame);
        drop(closure_in(&frame));
        leave(frame);
        assert!(weak.upgrade().is_none(), "the frame was freed");
    }

    /// `frame` holding a closure over itself inside a list, and the closure.
    fn closure_in_list(frame: &Env) -> Value {
        let f = closure_in(frame);
        declare(frame, "box".into(), Value::list(vec![f.clone()]), false);
        // The slot `f` is cleared, so only the list holds the closure.
        let _ = write(frame, 0, 0, Value::Null);
        f
    }

    #[test]
    fn a_closure_in_a_list_in_its_frame_is_freed_with_it() {
        let frame = frame();
        let weak = Rc::downgrade(&frame);
        drop(closure_in_list(&frame));
        leave(frame);
        assert!(weak.upgrade().is_none(), "the frame was freed");
    }

    #[test]
    fn a_closure_in_a_slot_and_a_list_is_freed_with_its_frame() {
        let frame = frame();
        let weak = Rc::downgrade(&frame);
        let f = closure_in(&frame);
        declare(&frame, "box".into(), Value::list(vec![f.clone()]), false);
        drop(f);
        leave(frame);
        assert!(weak.upgrade().is_none(), "the frame was freed");
    }

    #[test]
    fn a_returned_closure_frees_its_frame_once_dropped() {
        let frame = frame();
        let weak = Rc::downgrade(&frame);
        let returned = closure_in_list(&frame);
        leave(frame);
        assert!(weak.upgrade().is_some(), "the returned closure still reaches it");
        drop(returned);
        collect();
        assert!(weak.upgrade().is_none(), "the next collection freed it");
    }

    #[test]
    fn a_value_shared_with_others_doesnt_keep_the_frame() {
        // `inc` passed in is held outside too, but nothing outside reaches the frame through it.
        let outside = Value::list(vec![Value::Int(1)]);
        let frame = frame();
        let weak = Rc::downgrade(&frame);
        declare(&frame, "shared".into(), outside.clone(), false);
        drop(closure_in(&frame));
        leave(frame);
        assert!(weak.upgrade().is_none(), "the frame was freed");
        drop(outside);
    }

    #[test]
    fn a_list_held_outside_keeps_the_frame() {
        let frame = frame();
        let weak = Rc::downgrade(&frame);
        drop(closure_in_list(&frame));
        let outside = lookup(&frame, "box").unwrap();
        leave(frame);
        collect();
        let kept = weak.upgrade().expect("the list reaches the closure, which reaches the frame");
        assert!(lookup(&kept, "box").is_some(), "its slots were not cleared");
        drop(kept);
        drop(outside);
        collect();
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn a_cycle_made_after_leaving_is_freed() {
        // No cycle when it is left, but the frame is remembered: the closure that escaped can
        // still store itself there.
        let frame = frame();
        let weak = Rc::downgrade(&frame);
        let escaped = closure_over(&frame);
        leave(frame);
        let kept = weak.upgrade().expect("the closure still reaches its frame");
        declare(&kept, "me".into(), escaped.clone(), false);
        drop(kept);
        drop(escaped);
        leave(self::frame());
        assert!(weak.upgrade().is_none(), "the recheck at the next scope exit freed it");
    }

    #[test]
    fn a_group_too_big_to_check_is_collected() {
        let frame = frame();
        let weak = Rc::downgrade(&frame);
        drop(closure_in(&frame));
        declare(&frame, "big".into(), Value::list(vec![Value::Int(0); CHECK_BUDGET]), false);
        leave(frame);
        assert!(weak.upgrade().is_some(), "too big to check when it was left");
        collect();
        assert!(weak.upgrade().is_none(), "a collection has no budget");
    }

    /// Each reference and each value is an item, 16 bytes of a text weigh one, and data that leads nowhere counts the
    /// same though it has no node (5.1).
    #[test]
    fn what_a_walk_counts() {
        let frame = frame();
        let closure = closure_in(&frame);
        declare(&frame, "box".into(), Value::list(vec![Value::Int(1), Value::str(&"x".repeat(32)), Value::Int(2)]), false);
        let mut map = crate::runtime::value::DictMap::new();
        map.insert("a".into(), Value::Int(1));
        declare(&frame, "big".into(), Value::dict(map), false);
        let counts = |lazy, budget, values| walk(std::slice::from_ref(&frame), lazy, budget, values).map(|f| (f.dead.len(), f.work, f.held, f.live));
        // The frame and its three, the closure and its frame, the list and its three, the dict and its one.
        assert_eq!(counts(false, 100, 100), Some((0, 12, 2, 14)), "the closure is held here, so all of it lives");
        drop(closure);
        assert_eq!(counts(false, 100, 100), Some((1, 12, 2, 0)));
        assert_eq!(counts(true, 8, 4), Some((1, 12, 2, 0)), "eight references, four values");
        assert_eq!((counts(true, 7, 4), counts(true, 8, 3)), (None, None));
        let last = self::frame();
        declare(&last, "big".into(), Value::list(vec![Value::Int(0); 3]), false);
        let fits = |budget| walk(std::slice::from_ref(&last), true, budget, 100).is_some();
        assert_eq!((fits(4), fits(3)), (true, false), "the list and its three");
        let mut seen = 0;
        assert_eq!((each_plain(&lookup(&last, "big").unwrap(), 2, |_| seen += 1), seen), (None, 0), "a longer one isn't gone over");
    }

    /// A string, bytes or a handle that garbage shares with something that lives counts among what lives, wherever the
    /// garbage has it: else the next collection could come after each such object (5.1).
    #[test]
    fn what_garbage_shares_lives() {
        let text = Value::str(&"x".repeat(160));
        let bytes = Value::Bytes(vec![0u8; 320].into());
        let both = [frame(), frame()];
        for f in &both {
            drop(closure_in(f));
            declare(f, "shared".into(), text.clone(), false);
            declare(f, "box".into(), Value::list(vec![text.clone(), bytes.clone(), Value::Int(1), text.clone()]), false);
        }
        declare(&both[1], "me".into(), Value::str(&"y".repeat(48)), false);
        let live = |seeds: &[Env]| walk(seeds, false, 1000, 1000).map(|f| (f.dead.len(), f.held, f.live));
        assert_eq!(live(&both), Some((2, 33, 30)), "the text and the bytes are held here");
        drop(text);
        assert_eq!(live(&both), Some((2, 33, 20)), "the bytes are");
        assert_eq!(live(&both[..1]), Some((1, 30, 30)), "the other frame holds both");
        drop(bytes);
        assert_eq!(live(&both), Some((2, 33, 0)), "all garbage");
    }

    /// The module's frame, which a collection looks at first, can be one of those left: it is looked at once.
    #[test]
    fn a_module_that_was_left_is_collected() {
        let builtins = frame();
        let module = new_frame(&builtins.layout, Some(&builtins));
        let inner = new_frame(&builtins.layout, Some(&module));
        drop(closure_in(&module));
        drop(closure_in(&inner));
        let both = [inner, module];
        let dead = |seeds: &[Env]| walk(seeds, false, 100, 100).map(|f| f.dead);
        assert_eq!((dead(&both), dead(&both[..1])), (Some(vec![0, 1]), Some(vec![0])));
    }

    #[test]
    fn a_check_doesnt_go_into_an_older_frame() {
        let outer = frame();
        declare(&outer, "big".into(), Value::list(vec![Value::Int(0); 5]), false);
        leave(frame()); // (A frame's age is counted in frames left.)
        let inner = new_frame(&outer.layout, Some(&outer));
        declare(&inner, "me".into(), closure_over(&outer), false);
        drop(outer);
        let work = |lazy| walk(std::slice::from_ref(&inner), lazy, 100, 100).map(|f| f.work);
        // The frame, its closure and its parent, the closure and its frame; a collection goes on: the frame and its
        // list, the list and its five.
        assert_eq!((work(true), work(false)), (Some(5), Some(13)));
    }

    #[test]
    fn an_escaping_closure_keeps_its_frame() {
        let frame = frame();
        let weak = Rc::downgrade(&frame);
        let escaped = closure_in(&frame);
        leave(frame);
        let kept = weak.upgrade().expect("the closure still reaches its frame");
        assert!(lookup(&kept, "f").is_some(), "its slots were not cleared");
        drop(kept);
        drop(escaped);
    }

    #[test]
    fn an_empty_slot_means_an_outer_name() {
        let layout = Rc::new(["x".into()].into_iter().collect::<crate::syntax::ast::Names>());
        let outer = new_frame(&layout, None);
        let inner = new_frame(&layout, Some(&outer));
        declare_at(&outer, 0, Value::Int(1), false);
        assert!(read(&inner, 0, 0).is_none());
        assert!(matches!(lookup(&inner, "x"), Some(Value::Int(1))));
        assert!(matches!(write(&inner, 0, 0, Value::Int(2)), Err(WriteError::Empty(Value::Int(2)))));
        assert!(matches!(write(&inner, 1, 0, Value::Int(3)), Ok(())));
        assert!(matches!(read(&outer, 0, 0), Some(Value::Int(3))));
        let (own, root) = visible_names_split(&inner);
        assert_eq!((own.len(), root.len()), (0, 1), "only what is declared is visible, the root's apart");
    }
}
