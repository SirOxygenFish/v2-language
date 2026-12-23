//! Machine code by copy and patch (INTERNALS 5.13): the stencils `gen.py` cut out of
//! `stencils.c`, copied one after another into executable memory with their holes patched.
//! What each op becomes is `interp/machine.rs`'s; this module only assembles, and checks at start
//! that V2's values have the layout the stencils read.

#[rustfmt::skip]
#[allow(clippy::all, dead_code)]
pub mod stencils;

use crate::runtime::value::{Callable, Func, Value};
use std::cell::{Cell, UnsafeCell};

/// A stencil's machine code and the holes patched when it is copied.
pub struct Stencil {
    pub code: &'static [u8],
    pub holes: &'static [Hole],
    /// Its jump to the next op at its end was cut (it falls through): a copy placed elsewhere (a
    /// slow path) gets the jump back.
    pub fall: bool,
}

/// A relocation against a `_JIT_*` symbol: at byte `at`, `sym`'s value plus `addend`.
pub struct Hole {
    pub at: u32,
    pub kind: Kind,
    pub sym: Sym,
    pub addend: i64,
}

#[derive(Clone, Copy, Debug)]
pub enum Kind {
    /// A 32-bit value, zero-extended.
    Abs32,
    /// A 32-bit value, sign-extended.
    Abs32S,
    /// A 32-bit offset from the hole's own end (its addend says where that is).
    Rel32,
    /// A 64-bit value.
    Abs64,
}

/// What a hole takes (`_JIT_A` is `A`): see stencils.c.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sym {
    A,
    B,
    D,
    Imm,
    Pc,
    N,
    TNone,
    TBool,
    TInt,
    TFloat,
    TPlo,
    TPspan,
    TFunc,
    TList,
    TDict,
    DiFlag,
    DiPtr,
    DiLen,
    DiSize,
    DiKey,
    DiValue,
    DiNamed,
    LiFlag,
    LiPtr,
    LiLen,
    LiCap,
    TStr,
    GrPtr,
    GrLen,
    GrCap,
    GrChars,
    RcTags,
    K,
    Hint,
    Op,
    FrParent,
    FrKept,
    FrFlag,
    FrPtr,
    FrLen,
    SlotSize,
    SlotValue,
    SlotConst,
    Cache,
    Continue,
    Jump,
    Slow,
}

/// The tag bytes of V2's values and where the stencils find a frame's slots, as read at start
/// (`layout`).
#[derive(Clone, Copy, Debug)]
pub struct Tags {
    pub none: u8,
    pub bool: u8,
    pub int: u8,
    /// Null, bool, int and float: the tags `plain..=plain + 3`.
    pub plain: u8,
    /// A function's: its payload, at offset 8, is its `Rc`'s pointer.
    pub func: u8,
    /// The kinds a copy of is its words and one more on its `Rc`'s strong count: the payload at
    /// offset 8 is the `Rc`'s pointer, as for functions, or 0 and the pointer at 16 (a string that
    /// grew: both kinds of string have one tag); strings, bytes, lists, dicts, functions; bit `t`
    /// for tag `t`.
    pub rc: u64,
    pub vec: VecWords,
    pub frame: crate::runtime::env::FrameLayout,
    /// A list's tag: its payload, at offset 8, is its `Rc`'s pointer.
    pub list: u8,
    pub items: ListLayout,
    /// A string's: its payload an `Rc<str>`'s pointer and length, or 0 and a grown one's pointer.
    pub str: u8,
    pub grown: GrownLayout,
    /// A dict's, as a list's.
    pub dict: u8,
    pub entries: DictLayout,
}

/// Where a `Vec` keeps its pointer, length and capacity: byte offsets, the same for each `Vec`
/// the stencils read (checked for each).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VecWords {
    pub ptr: usize,
    pub len: usize,
    pub cap: usize,
}

/// Where a list keeps its borrow flag (negative: mutably borrowed) and its vector's pointer, length
/// and capacity: byte offsets from its `Rc`'s allocation.
#[derive(Clone, Copy, Debug)]
pub struct ListLayout {
    pub flag: usize,
    pub ptr: usize,
    pub len: usize,
    pub cap: usize,
}

/// Where a string that `+=` grew keeps its text's pointer, length and capacity and its count of chars
/// (`Grown`): byte offsets from its `Rc`'s allocation.
#[derive(Clone, Copy, Debug)]
pub struct GrownLayout {
    pub ptr: usize,
    pub len: usize,
    pub cap: usize,
    pub chars: usize,
}

/// Where a dict keeps its borrow flag and its entries' pointer and length, as `ListLayout`; an
/// entry's size, and in it the key's `Rc`'s pointer and the value (no value's tag: a removed entry).
#[derive(Clone, Copy, Debug)]
pub struct DictLayout {
    pub flag: usize,
    pub ptr: usize,
    pub len: usize,
    pub entry_size: usize,
    pub key: usize,
    pub value: usize,
    /// Its `DictMap::may_name`, a byte, from the allocation as well.
    pub named: usize,
}

/// The offsets of a `RefCell`'s borrow flag and of what is in it. The flag is the word that isn't
/// the value's: 0 unborrowed, 1 with one borrow, negative while mutably borrowed.
pub fn cell_words<T>(cell: std::cell::RefCell<T>) -> Option<(usize, usize)> {
    let at = &cell as *const std::cell::RefCell<T> as usize;
    let value = cell.as_ptr() as usize - at;
    let size = std::mem::size_of::<T>();
    let flag = match value {
        _ if std::mem::size_of::<std::cell::RefCell<T>>() != size + 8 || !size.is_multiple_of(8) => return None,
        8 => 0,
        0 => size,
        _ => return None,
    };
    // SAFETY: the flag's word inside the cell, read as it changes.
    let read = || unsafe { *((at + flag) as *const isize) };
    let unborrowed = read() == 0;
    let shared = {
        let _b = cell.borrow();
        read() == 1
    };
    let mutable = {
        let _b = cell.borrow_mut();
        read() < 0
    };
    (unborrowed && shared && mutable && read() == 0).then_some((flag, value))
}

/// `v`'s words, told apart by their values: `v` needs a length other than its capacity (and
/// neither can equal its pointer, which is past the first page).
pub fn vec_words<T>(v: &Vec<T>) -> Option<VecWords> {
    if std::mem::size_of::<Vec<T>>() != 24 || v.len() == v.capacity() || v.capacity() >= 4096 {
        return None;
    }
    // SAFETY: a `Vec` is three words (checked); they are read, not interpreted.
    let w: [usize; 3] = unsafe { std::mem::transmute_copy(v) };
    let find = |x: usize| {
        let mut at = (0..3).filter(|&i| w[i] == x);
        match (at.next(), at.next()) {
            (Some(i), None) => Some(i * 8),
            _ => None,
        }
    };
    Some(VecWords { ptr: find(v.as_ptr() as usize)?, len: find(v.len())?, cap: find(v.capacity())? })
}

/// An `Rc`'s allocation: its strong count first, then its weak one and one more, its value 16 bytes in
/// (stencils.c `RC_VALUE`).
fn rc_layout() -> bool {
    let rc = std::rc::Rc::new(7u64);
    let _other = rc.clone();
    let _weak = (std::rc::Rc::downgrade(&rc), std::rc::Rc::downgrade(&rc));
    // SAFETY: an `Rc` is its allocation's pointer; the count and value are read within it.
    let inner: usize = unsafe { std::mem::transmute_copy(&rc) };
    let [strong, weak] = unsafe { *(inner as *const [usize; 2]) };
    std::rc::Rc::as_ptr(&rc) as usize == inner + 16 && strong == 2 && weak == 3 && std::mem::align_of::<Callable>() <= 16
}

/// The stencils' layout of a register (stencils.c): an `Option<Value>` of 24 bytes, its tag a
/// word at offset 0, a byte with its sign, distinct for none and each plain kind, those of null, bool, int and
/// float consecutive and no other kind's among them; an int's, a float's and a bool's payload at
/// offset 8. `None` (machine code off) for any other layout: Rust promises none.
pub fn layout() -> Option<Tags> {
    static TAGS: std::sync::OnceLock<Option<Tags>> = std::sync::OnceLock::new();
    *TAGS.get_or_init(read_layout)
}

fn read_layout() -> Option<Tags> {
    if std::mem::size_of::<Option<Value>>() != 24 {
        return None;
    }
    // Bytes of an initialized value: its tag's and the bytes `at` of its payload.
    fn byte(v: &Option<Value>, at: usize) -> u8 {
        // SAFETY: only bytes the layout under test says are initialized are read: a tag at 0..8,
        // a payload at 8 (a bool) or 8..16 (an int, a float), each checked against two values.
        unsafe { *(v as *const Option<Value> as *const u8).add(at) }
    }
    let tag = |v: &Option<Value>| byte(v, 0);
    let int_at = |v: &Option<Value>| i64::from_ne_bytes(std::array::from_fn(|i| byte(v, 8 + i)));
    let none = tag(&None);
    let null = tag(&Some(Value::Null));
    let (f, t) = (Some(Value::Bool(false)), Some(Value::Bool(true)));
    let (i1, i2) = (Some(Value::Int(0x0102_0304_0506_0708)), Some(Value::Int(-2)));
    let (x1, x2) = (Some(Value::Float(1.5)), Some(Value::Float(-0.25)));
    let ok = [&None, &f, &t, &i1, &x1].iter().all(|v| (1..8).all(|i| byte(v, i) == if tag(v) < 128 { 0 } else { 0xff }))
        && tag(&f) == tag(&t)
        && byte(&f, 8) == 0
        && byte(&t, 8) == 1
        && tag(&i1) == tag(&i2)
        && int_at(&i1) == 0x0102_0304_0506_0708
        && int_at(&i2) == -2
        && tag(&x1) == tag(&x2)
        && int_at(&x1) == 1.5f64.to_bits() as i64
        && int_at(&x2) == (-0.25f64).to_bits() as i64;
    let plain = [null, tag(&f), tag(&i1), tag(&x1)];
    if !ok || plain != [null, null.wrapping_add(1), null.wrapping_add(2), null.wrapping_add(3)] || null > 252 {
        return None;
    }
    let is_plain = |t: u8| (null..=null + 3).contains(&t);
    if is_plain(none) {
        return None;
    }
    // Other kinds made here without a side effect (`Value::list` and `Value::dict` would count
    // toward the next collection, 5.1, changing when it runs): outside the plain tags, and not
    // none's. The rest (functions, handles, errors) come after them in `Value`, so rustc's
    // ordering keeps them outside too.
    use crate::runtime::value::{Dict, List};
    let others = [
        Some(Value::str("x")),
        Some(Value::str("")),
        Some(Value::List(List::new(std::cell::RefCell::new(vec![])))),
        Some(Value::Dict(Dict::new(std::cell::RefCell::new(Default::default())))),
        Some(Value::Bytes(std::rc::Rc::from(&b"x"[..]))),
    ];
    if others.iter().any(|v| is_plain(tag(v)) || tag(v) == none) {
        return None;
    }
    // A function: a builtin's (made without a side effect), its payload its `Rc`'s pointer.
    let builtin = Func::new(Callable::Builtin(&crate::runtime::builtins::BUILTINS[0]));
    // SAFETY: a `Func` is an `Rc`, its allocation's pointer.
    let inner: usize = unsafe { std::mem::transmute_copy(&builtin) };
    let fv = Some(Value::Func(builtin));
    if is_plain(tag(&fv)) || tag(&fv) == none || int_at(&fv) as usize != inner || !rc_layout() {
        return None;
    }
    let vec = vec_words(&Vec::<Option<Value>>::with_capacity(7))?;
    let mut probe = Vec::<Option<Value>>::with_capacity(7);
    probe.extend([None, None]);
    if vec_words(&probe)? != vec {
        return None;
    }
    let frame = crate::runtime::env::frame_layout(vec, none)?;
    // Values copied by their words and one more on their count: each kind made here, its payload
    // the `Rc` whose value is at `addr` (16 bytes on), its count going up by one with a clone.
    let mut grown = crate::runtime::value::Str::from("x");
    grown.append("y");
    let rc_kinds: [(Option<Value>, usize); 6] = {
        let s = crate::runtime::value::Str::from("x");
        let (sa, ga) = (s.addr(), grown.addr());
        let b: std::rc::Rc<[u8]> = std::rc::Rc::from(&b"x"[..]);
        let ba = std::rc::Rc::as_ptr(&b) as *const u8 as usize;
        let l = List::new(std::cell::RefCell::new(vec![]));
        let la = l.addr();
        let d = Dict::new(std::cell::RefCell::new(Default::default()));
        let da = d.addr();
        // The builtin's function: its `Rc`'s pointer is `inner` (checked above).
        [(Some(Value::Str(s)), sa), (Some(Value::Str(grown)), ga), (Some(Value::Bytes(b)), ba), (Some(Value::List(l)), la), (Some(Value::Dict(d)), da), (fv.clone(), inner + 16)]
    };
    let mut rc = 0u64;
    for (v, addr) in &rc_kinds {
        let t = tag(v);
        // SAFETY: a value is three words (checked below); they are read, not interpreted.
        let words: [usize; 3] = unsafe { std::mem::transmute_copy(v) };
        // The `Rc`'s pointer: at offset 8, or at 16 where 8 holds 0 (a string that grew).
        let w = if words[1] != 0 { words[1] } else { words[2] };
        if t >= 64 || is_plain(t) || t == none || w + 16 != *addr {
            return None;
        }
        // SAFETY: `w` is the `Rc`'s allocation (checked above), its strong count first.
        let strong = || unsafe { *(w as *const usize) };
        let before = strong();
        let copy = v.clone();
        let after = strong();
        drop(copy);
        if after != before + 1 || strong() != before {
            return None;
        }
        rc |= 1 << t;
    }
    if std::mem::size_of::<Value>() != 24 {
        return None;
    }
    // A list's items: values, each laid out as a register that holds it.
    let mut items = Vec::<Value>::with_capacity(7);
    items.extend([Value::Int(3), Value::Bool(true)]);
    // SAFETY: a value is 24 bytes (checked) and its tag byte is initialized.
    let item_tag = |v: &Value| unsafe { *(v as *const Value as *const u8) };
    if vec_words(&items)? != vec || item_tag(&items[0]) != tag(&i1) || item_tag(&items[1]) != tag(&t) {
        return None;
    }
    // Its `RefCell` is 16 bytes into its `Rc`'s allocation (`rc_kinds` checked it).
    let (flag, value) = cell_words(std::cell::RefCell::new(items))?;
    let items = ListLayout { flag: 16 + flag, ptr: 16 + value + vec.ptr, len: 16 + value + vec.len, cap: 16 + value + vec.cap };
    let entries = crate::runtime::value::dict_layout(vec, none)?;
    let grown = crate::runtime::value::grown_layout(vec)?;
    Some(Tags { none, bool: tag(&f), int: tag(&i1), plain: null, func: tag(&fv), rc, vec, frame, list: tag(&others[2]), items, str: tag(&others[0]), grown, dict: tag(&others[3]), entries })
}

/// The operands one op's stencil is patched with.
#[derive(Clone, Copy, Default)]
pub struct Vals {
    /// Registers, as byte offsets from the window's first.
    pub a: i64,
    pub b: i64,
    pub d: i64,
    pub imm: i64,
    pub pc: i64,
    pub n: i64,
    /// A jump's target: the index of the piece it goes to.
    pub jump: usize,
    /// Whether the op has a call site's cache (`_JIT_CACHE`).
    pub cache: bool,
    /// A constant's address, or a field name's `Rc`'s (`_JIT_K`).
    pub k: i64,
    /// The address of a field name's last slot (`Name::method`; `_JIT_HINT`).
    pub hint: i64,
    /// The address of the helper that does the op as the VM does it (`_JIT_OP`).
    pub op: i64,
}

/// A call site's cache (stencils.c `Cache`): the compiled function the site last saw, by its declaration's
/// `Rc`'s pointer, while `epoch` is current; what `Prep` counts for it (`made`), and what `Call` needs.
/// Machine code only reads it; the helpers fill it.
#[repr(C)]
pub struct Cache {
    pub decl: u64,
    pub epoch: u64,
    pub made: u64,
    pub entry: *const u8,
    pub code: *const u8,
    pub nregs: u64,
    pub runs: *const Cell<u64>,
}

// stencils.c checks the same offsets of its `Cache`.
const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(offset_of!(Cache, made) == 16 && offset_of!(Cache, entry) == 24 && offset_of!(Cache, nregs) == 40 && size_of::<Cache>() == 56);
};

impl Default for Cache {
    fn default() -> Cache {
        Cache { decl: 0, epoch: 0, made: 0, entry: std::ptr::null(), code: std::ptr::null(), nregs: 0, runs: std::ptr::null() }
    }
}

thread_local! {
    /// Moves whenever a cache may have gone stale: compiled code freed (another function may be
    /// declared at its declaration's address) or machine code given up.
    static EPOCH: Cell<u64> = const { Cell::new(1) };
    /// Where each activation that machine code pushed goes on in its caller, by the activation's
    /// index (fewer than 5.9's 10,000 calls are ever in progress).
    static RETS: Cell<*mut *const u8> = const { Cell::new(std::ptr::null_mut()) };
}

/// The epoch the caches are checked against.
pub fn epoch() -> *const u64 {
    EPOCH.with(|e| e.as_ptr() as *const u64)
}

/// Every call site's cache stale.
#[inline]
pub fn forget_callees() {
    let _ = EPOCH.try_with(|e| e.set(e.get() + 1));
}

/// The activations' places to go on in their callers (`RETS`), made at first use for the thread.
pub fn rets(max: usize) -> *mut *const u8 {
    RETS.with(|r| {
        if r.get().is_null() {
            r.set(Box::leak(vec![std::ptr::null(); max + 1].into_boxed_slice()).as_mut_ptr());
        }
        r.get()
    })
}

/// One op's machine code to be: its stencil, its operands, and what its fast path gives up to
/// (`slow`): a copy of that stencil for the same op follows the code, its `_JIT_SLOW`.
#[derive(Clone, Copy)]
pub struct Piece {
    pub stencil: &'static Stencil,
    pub vals: Vals,
    pub slow: Option<&'static Stencil>,
}

/// A code's machine code, in memory kept executable for the run: where each piece starts. It
/// counts its runs and the runs it handed to the VM, and gives up (`off`) when its values keep
/// falling to the VM: code whose int ops meet strings, say, pays for entering machine code and
/// leaving it again on each run.
pub struct Machine {
    base: *const u8,
    at: Box<[u32]>,
    /// The call sites' caches, in their ops' order: kept here, read by address.
    #[allow(dead_code)]
    caches: Box<[UnsafeCell<Cache>]>,
    /// The ops from here on come after every loop: handing them to the VM costs a run nothing.
    tail: u32,
    /// Whether a run from Rust enters it (`entered`).
    enter: bool,
    runs: std::cell::Cell<u64>,
    steps: std::cell::Cell<u64>,
    off: std::cell::Cell<bool>,
}

/// Past its first `STEPS_MARGIN` runs handed to the VM, a code's machine code gives up when more
/// than a quarter of its runs were.
const STEPS_MARGIN: u64 = 64;

impl Machine {
    /// Whether to run it: it hasn't given up.
    #[inline(always)]
    pub fn on(&self) -> bool {
        !self.off.get()
    }

    /// Whether a run from Rust (a walker's call, a callback) runs it: it hasn't given up, and its
    /// code loops or makes calls, where machine code stays a while. Short code without either
    /// runs on the VM from Rust (entering machine code costs more than it saves) and as machine
    /// code when machine code calls it.
    #[inline(always)]
    pub fn entered(&self) -> bool {
        self.enter && !self.off.get()
    }

    /// One more run.
    #[inline(always)]
    pub fn ran(&self) {
        self.runs.set(self.runs.get() + 1);
    }

    /// One more run handed to the VM at op `pc`; too many, and it gives up. An op after the last
    /// loop (making a result, say) doesn't count: the loops ran as machine code.
    #[inline(always)]
    pub fn stepped(&self, pc: usize) {
        if pc >= self.tail as usize {
            return;
        }
        let n = self.steps.get() + 1;
        self.steps.set(n);
        if n > STEPS_MARGIN && n.saturating_mul(4) > self.runs.get() {
            self.off.set(true);
            // Calls into it from machine code stop too.
            forget_callees();
        }
    }

    /// Its run count, for a call site's cache.
    pub fn runs(&self) -> *const Cell<u64> {
        &self.runs
    }

    /// Where the machine code of piece (op) `i` starts.
    #[inline(always)]
    pub fn entry(&self, i: usize) -> *const u8 {
        // SAFETY: each offset is inside the mapping `assemble` made, kept for the run.
        unsafe { self.base.add(self.at[i] as usize) }
    }
}

/// The pieces' stencils copied one after another, each slow path's stencil after them, all holes
/// patched; `None` when there is no executable memory or a value doesn't fit its hole.
pub fn assemble(pieces: &[Piece], tail: usize, enter: bool) -> Option<Machine> {
    let tags = layout()?;
    let mut at = Vec::with_capacity(pieces.len() + 1);
    let mut size = 0usize;
    for p in pieces {
        at.push(size as u32);
        size += p.stencil.code.len();
    }
    let end = size;
    let mut slow_at = vec![usize::MAX; pieces.len()];
    // A slow path's copy that fell through gets its jump to the next op back (5 bytes).
    let slow_len = |s: &Stencil| s.code.len() + if s.fall { 5 } else { 0 };
    for (i, p) in pieces.iter().enumerate() {
        if let Some(slow) = p.slow {
            slow_at[i] = size;
            size += slow_len(slow);
        }
    }
    let mem = Memory::new(size)?;
    let base = mem.ptr as usize;
    let buf = unsafe { std::slice::from_raw_parts_mut(mem.ptr, size) };
    let patch = |buf: &mut [u8], start: usize, s: &Stencil, value: &dyn Fn(Sym) -> Option<i64>| -> Option<()> {
        buf[start..start + s.code.len()].copy_from_slice(s.code);
        for h in s.holes {
            let place = start + h.at as usize;
            let Some(x) = value(h.sym) else {
                // A mistake in `piece` or a stencil, else seen only as a slow program.
                debug_assert!(false, "a stencil's hole without a value: {:?}", h.sym);
                return None;
            };
            let x = x.checked_add(h.addend)?;
            if let Kind::Abs64 = h.kind {
                buf[place..place + 8].copy_from_slice(&x.to_le_bytes());
                continue;
            }
            let word: [u8; 4] = match h.kind {
                // An immediate may be negative: stencils read it as a 32-bit signed value.
                Kind::Abs32 if matches!(h.sym, Sym::Imm | Sym::TNone) => (i32::try_from(x).ok()? as u32).to_le_bytes(),
                Kind::Abs32 => u32::try_from(x).ok()?.to_le_bytes(),
                Kind::Abs32S => i32::try_from(x).ok()?.to_le_bytes(),
                Kind::Rel32 => i32::try_from(x - (base + place) as i64).ok()?.to_le_bytes(),
                Kind::Abs64 => unreachable!("written above"),
            };
            buf[place..place + 4].copy_from_slice(&word);
        }
        Some(())
    };
    let fr = tags.frame;
    let tag = |sym: Sym| match sym {
        // With its sign: a stencil stores the whole word (`EMPTY`).
        Sym::TNone => Some(i64::from(tags.none as i8)),
        Sym::TBool => Some(i64::from(tags.bool)),
        Sym::TInt => Some(i64::from(tags.int)),
        // Null, bool, int, float (`plain`).
        Sym::TFloat => Some(i64::from(tags.plain) + 3),
        Sym::TPlo => Some(i64::from(tags.plain)),
        Sym::TPspan => Some(3),
        Sym::TFunc => Some(i64::from(tags.func)),
        Sym::TList => Some(i64::from(tags.list)),
        Sym::TDict => Some(i64::from(tags.dict)),
        Sym::DiFlag => Some(tags.entries.flag as i64),
        Sym::DiPtr => Some(tags.entries.ptr as i64),
        Sym::DiLen => Some(tags.entries.len as i64),
        Sym::DiSize => Some(tags.entries.entry_size as i64),
        Sym::DiKey => Some(tags.entries.key as i64),
        Sym::DiValue => Some(tags.entries.value as i64),
        Sym::DiNamed => Some(tags.entries.named as i64),
        Sym::LiFlag => Some(tags.items.flag as i64),
        Sym::LiPtr => Some(tags.items.ptr as i64),
        Sym::LiLen => Some(tags.items.len as i64),
        Sym::LiCap => Some(tags.items.cap as i64),
        Sym::TStr => Some(i64::from(tags.str)),
        Sym::GrPtr => Some(tags.grown.ptr as i64),
        Sym::GrLen => Some(tags.grown.len as i64),
        Sym::GrCap => Some(tags.grown.cap as i64),
        Sym::GrChars => Some(tags.grown.chars as i64),
        Sym::RcTags => Some(tags.rc as i64),
        Sym::FrParent => Some(fr.parent as i64),
        Sym::FrKept => Some(fr.remembered as i64),
        Sym::FrFlag => Some(fr.flag as i64),
        Sym::FrPtr => Some(fr.ptr as i64),
        Sym::FrLen => Some(fr.len as i64),
        Sym::SlotSize => Some(fr.slot_size as i64),
        Sym::SlotValue => Some(fr.slot_value as i64),
        Sym::SlotConst => Some(fr.slot_const as i64),
        _ => None,
    };
    // A cache for each op that has one, in their order.
    let caches: Box<[UnsafeCell<Cache>]> = pieces.iter().filter(|p| p.vals.cache).map(|_| UnsafeCell::new(Cache::default())).collect();
    let mut cache_of = vec![usize::MAX; pieces.len()];
    for (k, i) in (0..pieces.len()).filter(|&i| pieces[i].vals.cache).enumerate() {
        cache_of[i] = k;
    }
    for (i, p) in pieces.iter().enumerate() {
        let v = p.vals;
        let next = if i + 1 < pieces.len() { at[i + 1] as usize } else { end };
        // Its own holes; its slow path's next op and jump target are the same.
        let resolve = |sym| match sym {
            Sym::A => Some(v.a),
            Sym::B => Some(v.b),
            Sym::D => Some(v.d),
            Sym::Imm => Some(v.imm),
            Sym::Pc => Some(v.pc),
            Sym::N => Some(v.n),
            // The last op never goes on (it returns): a continue there is a mistake.
            Sym::Continue => (i + 1 < pieces.len()).then(|| (base + next) as i64),
            Sym::Jump => at.get(v.jump).map(|&t| (base + t as usize) as i64),
            Sym::Cache => caches.get(cache_of[i]).map(|c| c.get() as i64),
            Sym::K => (v.k != 0).then_some(v.k),
            Sym::Hint => (v.hint != 0).then_some(v.hint),
            Sym::Op => Some(v.op),
            other => tag(other),
        };
        patch(buf, at[i] as usize, p.stencil, &|sym| match sym {
            Sym::Slow => (slow_at[i] != usize::MAX).then(|| (base + slow_at[i]) as i64),
            other => resolve(other),
        })?;
        if let Some(slow) = p.slow {
            patch(buf, slow_at[i], slow, &resolve)?;
            if slow.fall {
                let place = slow_at[i] + slow.code.len();
                let to = resolve(Sym::Continue)?;
                buf[place] = 0xE9;
                buf[place + 1..place + 5].copy_from_slice(&i32::try_from(to - (base + place + 5) as i64).ok()?.to_le_bytes());
            }
        }
    }
    let base = mem.seal()?;
    Some(Machine { base, at: at.into_boxed_slice(), caches, tail: tail as u32, enter, runs: Default::default(), steps: Default::default(), off: Default::default() })
}

/// Pages for one code's machine code: writable while it is copied in, then executable, never
/// both. Kept for the run, as the code they belong to is (a function's code lives as long as its
/// declaration, which the program holds).
struct Memory {
    ptr: *mut u8,
    len: usize,
}

impl Memory {
    fn new(size: usize) -> Option<Memory> {
        let len = size.max(1).div_ceil(4096) * 4096;
        // SAFETY: a fresh private anonymous mapping.
        let ptr = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0) };
        (ptr != libc::MAP_FAILED).then(|| Memory { ptr: ptr.cast(), len })
    }

    /// Made executable, no longer writable: its address, for the run. A mapping that can't be
    /// made executable (a system that forbids it) is given back.
    fn seal(self) -> Option<*const u8> {
        // SAFETY: the mapping `new` made, whole.
        if unsafe { libc::mprotect(self.ptr.cast(), self.len, libc::PROT_READ | libc::PROT_EXEC) } != 0 {
            return None;
        }
        let ptr = self.ptr;
        std::mem::forget(self);
        Some(ptr as *const u8)
    }
}

impl Drop for Memory {
    // Only a mapping that never got sealed (an error while it was filled) is given back.
    fn drop(&mut self) {
        // SAFETY: the mapping `new` made, unused by anyone.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

/// The way in from Rust (`jit_enter`, the C calling convention), copied once: it calls a code's
/// first op with `st` and returns what the last op returns.
pub fn enter() -> Option<unsafe extern "C" fn(*mut u8, *const u8) -> i64> {
    static ENTER: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    let at = (*ENTER.get_or_init(|| {
        layout()?;
        let s = &stencils::JIT_ENTER;
        let mem = Memory::new(s.code.len())?;
        // SAFETY: the mapping holds the stencil's bytes; it has no holes.
        unsafe { std::ptr::copy_nonoverlapping(s.code.as_ptr(), mem.ptr, s.code.len()) };
        debug_assert!(s.holes.is_empty());
        mem.seal().map(|p| p as usize)
    }))?;
    // SAFETY: the copied `jit_enter`, whose signature this is.
    Some(unsafe { std::mem::transmute::<usize, unsafe extern "C" fn(*mut u8, *const u8) -> i64>(at) })
}

/// Debug builds: `V2_TEST_JIT_ALL` makes machine code for every code and enters it from Rust,
/// whatever its ops weigh (`machine::make_on`), so tests run every op through machine code (22.2).
pub fn all() -> bool {
    #[cfg(debug_assertions)]
    {
        static ALL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ALL.get_or_init(|| std::env::var_os("V2_TEST_JIT_ALL").is_some())
    }
    #[cfg(not(debug_assertions))]
    false
}

/// Debug builds: `V2_TEST_NO_JIT` makes no machine code, so one binary runs a program both ways
/// (22.2).
pub fn off() -> bool {
    #[cfg(debug_assertions)]
    {
        static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *OFF.get_or_init(|| std::env::var_os("V2_TEST_NO_JIT").is_some())
    }
    #[cfg(not(debug_assertions))]
    false
}

#[cfg(test)]
mod tests {
    use sha2::Digest;

    #[test]
    fn the_stencils_are_those_of_stencils_c() {
        let digest = sha2::Sha256::digest(include_bytes!("stencils.c"));
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, super::stencils::SOURCE_SHA256, "stencils.c changed: run python3 src/runtime/jit/gen.py");
    }

    #[test]
    fn falling_back_after_the_loops_costs_nothing() {
        // A code whose loops are machine code gives up only for runs handed to the VM before
        // its last loop's end (`tail`), when more than a quarter of its runs are (past 64).
        let piece = || super::Piece { stencil: &super::stencils::OP_RET, vals: super::Vals { a: 0xffff, ..Default::default() }, slow: Some(&super::stencils::OP_STEP) };
        let m = super::assemble(&[piece()], 1, true).expect("machine code");
        for _ in 0..1000 {
            m.ran();
            m.stepped(1);
        }
        assert!(m.on(), "after the last loop: nothing counts");
        for _ in 0..200 {
            m.ran();
            m.stepped(0);
        }
        assert!(m.on(), "200 of 1,200 runs: under a quarter");
        for _ in 0..200 {
            m.ran();
            m.stepped(0);
        }
        assert!(!m.on(), "400 of 1,400 runs: over a quarter");
    }

    #[test]
    fn machine_code_is_on_for_this_build() {
        // A layout the stencils can't read turns machine code off without a word: this says so.
        assert!(super::layout().is_some(), "V2's value layout changed: the stencils can't read it");
        assert!(super::enter().is_some());
    }
}
