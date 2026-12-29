//! Built programs that carry this runtime (INTERNALS 23.6): `v2 build` of a program with blocks
//! writes a copy of the running `v2`, then a payload (the program's V2 code compiled into a
//! shared object, and its sources), then a trailer. `main` finds the trailer in its own
//! executable, and `run` loads the shared object and runs it. The compiled code does the V2
//! work; what blocks need (`engines/`) it asks of this runtime through `V2Host`, and this
//! runtime calls the V2 functions blocks were given through `V2Prog`. Values cross copied, as
//! tagged bytes; a handle stays here and a V2 function stays there, each under an id.
//!
//! The C side of all of it is `v2rt/host.c`, with the two structs in `v2rt/v2host.h`.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::ffi::{c_char, c_int, c_void, CString};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::rc::{Rc, Weak};

use indexmap::IndexMap;

use crate::ffi::mem::{Given, WRITTEN};
use crate::runtime::error::{flow, ErrorValue, Exec, Flow};
use crate::runtime::interp::Interp;
use crate::runtime::ops;
use crate::runtime::parallel::Reader;
use crate::runtime::value::{Callable, DictMap, Func, Value};
use crate::syntax::ast::{BinOp, EngineBlock, EngineImport};
use crate::syntax::span::{shown_path, FileId, SourceMap, Span};

// -- the file --------------------------------------------------------------------------------------

/// The trailer's last bytes.
const MAGIC: &[u8; 8] = b"V2CARRY1";
/// The trailer: the payload's offset, length and `sum` and the program's recursion limit (u64,
/// little-endian), then `MAGIC`.
const TRAILER: u64 = 40;

/// A payload's checksum, 64 bits: it catches a file cut or changed on its way, not one changed on
/// purpose.
pub fn sum(bytes: &[u8]) -> u64 {
    sum_on(SUM_START, bytes)
}

/// The sum of no bytes, and the sum `h` with `bytes` after what it holds: eight at a time, then
/// what is left one at a time, so the same bytes in other pieces have another sum. Each step has an
/// inverse, so a change in one place always shows. A highest bit spreads only by the shift and
/// the second multiplication: without them, changes in two or three words can cancel out.
pub const SUM_START: u64 = 0xcbf2_9ce4_8422_2325;
pub fn sum_on(h: u64, bytes: &[u8]) -> u64 {
    let step = |h: u64, w: u64| {
        const ODD: u64 = 0x9e37_79b9_7f4a_7c15;
        let h = (h ^ w).wrapping_mul(ODD);
        (h ^ (h >> 32)).wrapping_mul(ODD)
    };
    let (words, rest) = bytes.as_chunks::<8>();
    let h = words.iter().fold(h, |h, w| step(h, u64::from_le_bytes(*w)));
    rest.iter().fold(h, |h, &b| step(h, u64::from(b)))
}

/// A payload: each entry's name (its length as a u32 first) and data (its length as a u64 first).
pub fn pack(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(entries.iter().map(|(n, d)| n.len() + d.len() + 12).sum());
    for (name, data) in entries {
        out.extend_from_slice(&(name.len() as u32).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&(data.len() as u64).to_le_bytes());
        out.extend_from_slice(data);
    }
    out
}

/// A payload's entries, or `None` for bytes `pack` didn't write.
pub fn unpack(payload: &[u8]) -> Option<Vec<(&str, &[u8])>> {
    let mut entries = Vec::new();
    let mut rest = payload;
    while !rest.is_empty() {
        let n = u32::from_le_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        let name = std::str::from_utf8(rest.get(4..4 + n)?).ok()?;
        rest = &rest[4 + n..];
        let n = usize::try_from(u64::from_le_bytes(rest.get(..8)?.try_into().ok()?)).ok()?;
        let data = rest.get(8..8usize.checked_add(n)?)?;
        rest = &rest[8 + n..];
        entries.push((name, data));
    }
    Some(entries)
}

/// The trailer of `payload`, which starts at `offset`, in a program with this recursion limit.
pub fn trailer(offset: u64, payload: &[u8], max_calls: usize) -> [u8; TRAILER as usize] {
    let mut t = [0u8; TRAILER as usize];
    t[..8].copy_from_slice(&offset.to_le_bytes());
    t[8..16].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    t[16..24].copy_from_slice(&sum(payload).to_le_bytes());
    t[24..32].copy_from_slice(&(max_calls as u64).to_le_bytes());
    t[32..].copy_from_slice(MAGIC);
    t
}

/// Where the payload is in a file that ends with a trailer (its offset, length and sum), and the
/// recursion limit: one read of its last bytes. The trailer must account for the file's size, so
/// bytes that only look like one aren't one. `None`: a plain `v2`. `Some(None)`: a file with bytes
/// after its ELF image and no trailer for them: a program cut short or changed, which must not
/// start as `v2`.
pub fn locate(file: &std::fs::File) -> Option<Option<(u64, u64, u64, usize)>> {
    let size = file.metadata().ok()?.len();
    let mut t = [0u8; TRAILER as usize];
    if size.checked_sub(TRAILER).is_some_and(|at| file.read_exact_at(&mut t, at).is_ok()) && &t[32..] == MAGIC {
        let field = |i: usize| u64::from_le_bytes(t[i..i + 8].try_into().expect("8 bytes"));
        let (offset, len) = (field(0), field(8));
        if offset.checked_add(len).and_then(|end| end.checked_add(TRAILER)) == Some(size) {
            return Some(Some((offset, len, field(16), field(24) as usize)));
        }
    }
    (size > image_end(file)?).then_some(None)
}

/// Where an ELF file's own image ends: after its section headers, the last thing a linker
/// writes. `None` for a file that isn't a 64-bit little-endian ELF with section headers.
fn image_end(file: &std::fs::File) -> Option<u64> {
    let mut h = [0u8; 64];
    file.read_exact_at(&mut h, 0).ok()?;
    if &h[..4] != b"\x7fELF" || h[4] != 2 || h[5] != 1 {
        return None;
    }
    let shoff = u64::from_le_bytes(h[0x28..0x30].try_into().ok()?);
    let (size, count) = (u16::from_le_bytes([h[0x3a], h[0x3b]]), u16::from_le_bytes([h[0x3c], h[0x3d]]));
    (shoff != 0 && count != 0).then(|| shoff + u64::from(size) * u64::from(count))
}

/// This executable's payload, when `v2 build` gave it one.
#[derive(Debug)]
pub struct Found {
    file: std::fs::File,
    /// Offset, length, sum and recursion limit; `None` when the file is a program cut short or changed.
    at: Option<(u64, u64, u64, usize)>,
}

impl Found {
    /// The program's recursion limit, which its stack goes by (1.3).
    pub fn max_calls(&self) -> usize {
        self.at.map_or(0, |(.., max_calls)| max_calls)
    }
}

impl PartialEq for Found {
    fn eq(&self, other: &Found) -> bool {
        self.at == other.at
    }
}

pub fn find() -> Option<Found> {
    let file = std::fs::File::open("/proc/self/exe").ok()?;
    let at = locate(&file)?;
    Some(Found { file, at })
}

/// The program's folder: `script_dir()`, and where its `v2.toml` is looked for.
pub fn folder() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_default();
    match exe.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// A source file's entry: its path from the entry file's folder, its shown name, its text.
pub fn source_entry(rel: &str, display: &str, text: &str) -> Vec<u8> {
    [rel.as_bytes(), b"\0", display.as_bytes(), b"\0", text.as_bytes()].concat()
}

// -- the API (`v2rt/v2host.h` has the same two structs) --------------------------------------------

/// A value as bytes, allocated with libc's `malloc` by its sender and freed by its receiver.
#[repr(C)]
pub struct V2Buf {
    p: *mut u8,
    n: usize,
}

/// Where in the V2 code an operation is: the error's place when it fails.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct V2At {
    file: u32,
    line: u32,
    col: u32,
}

/// A value that crosses as it is (`host_plain`): a null, bool, int, float, str or host value.
#[repr(C)]
pub struct V2Plain {
    /// Its `X_*` node; `X_WROTE`: it is in the buffer.
    x: u64,
    word: PlainWord,
    /// A str's length.
    n: usize,
}

#[repr(C)]
union PlainWord {
    i: i64,
    f: f64,
    p: *const u8,
    id: u64,
}

/// What the compiled code calls. One with an `out` returns 0 with the value in `*out`, 1 with the error in
/// `*out`, or 2 when `exit()` ran in a V2 function called meanwhile (its code in `*out`).
#[repr(C)]
pub struct V2Host {
    block_begin: unsafe extern "C" fn(u32, u32, *mut V2Buf) -> c_int,
    block: unsafe extern "C" fn(u32, u32, *const u8, usize, c_int, *mut V2Buf) -> c_int,
    block_failed: unsafe extern "C" fn(u32, u32, *const u8, usize, *mut V2Buf) -> c_int,
    import: unsafe extern "C" fn(u32, u32, *mut V2Buf) -> c_int,
    follow: unsafe extern "C" fn(u64, *const c_char, usize, V2At, *mut V2Buf) -> c_int,
    call: unsafe extern "C" fn(u64, *const c_char, usize, *const u8, usize, V2At, *mut V2Buf) -> c_int,
    plain: unsafe extern "C" fn(u64, *const V2Plain, c_int, V2At, *mut V2Plain, *mut V2Buf) -> c_int,
    get: unsafe extern "C" fn(u64, c_int, *const u8, usize, V2At, *mut V2Buf) -> c_int,
    set: unsafe extern "C" fn(u64, c_int, *const u8, usize, V2At, *mut V2Buf) -> c_int,
    len: unsafe extern "C" fn(u64, V2At, *mut V2Buf) -> c_int,
    str: unsafe extern "C" fn(u64, V2At, *mut V2Buf) -> c_int,
    to_data: unsafe extern "C" fn(u64, V2At, *mut V2Buf) -> c_int,
    iter: unsafe extern "C" fn(u64, c_int, V2At, *mut V2Buf) -> c_int,
    next: unsafe extern "C" fn(u64, V2At, *mut V2Buf) -> c_int,
    eq: unsafe extern "C" fn(u64, u64) -> c_int,
    release: unsafe extern "C" fn(u64),
    /// End the process at once, as when the output's reader went away (6.5).
    stop: unsafe extern "C" fn(c_int),
    /// Before the compiled code writes to stdout: what native code buffered goes first (16.7).
    flush_native: unsafe extern "C" fn() -> c_int,
    /// Set by an interrupt; `stopped` is where the compiled code stops then (6.5).
    interrupted: *const u8,
    stopped: unsafe extern "C" fn(),
    /// `input(echo: false)`: 1 echo off (whether it went off), 0 back on (5.10).
    echo: unsafe extern "C" fn(c_int) -> c_int,
    /// The last byte written to stdout or stderr, and to stderr alone: one state for 2.4's line
    /// break, whichever side wrote.
    last_byte: *mut u8,
    last_err_byte: *mut u8,
    /// When either side last wrote stdout (`builtins::wrote_at`).
    wrote_at: *mut f64,
    /// A trial run's (23.7): the folder `script_dir()` gives, not the executable's; else null.
    dir: *const c_char,
}

/// What this runtime calls, filled in by the compiled code's entry function.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct V2Prog {
    /// Call a V2 function with `[positional, [[name, value], …]]`, from a place: 0, 1 or 2 as
    /// above.
    call: Option<unsafe extern "C" fn(u64, *const u8, usize, V2At, *mut V2Buf) -> c_int>,
    /// This runtime no longer holds the function.
    release: Option<unsafe extern "C" fn(u64)>,
    /// The V2 calls in progress, and call `i` of them from the innermost: its function's name
    /// (null for a file's top level) and where it was called from.
    depth: Option<unsafe extern "C" fn() -> c_int>,
    frame: Option<unsafe extern "C" fn(c_int, *mut *const c_char, *mut usize, *mut *const c_char, *mut usize, *mut c_int)>,
    /// What a name is where the block being run is: a `Held` number, 0 for none.
    name: Option<unsafe extern "C" fn(*const c_char, usize) -> c_int>,
    /// A file's top-level name by now (13.6): 0 not declared (yet), 1 a variable, 2 a constant,
    /// its value in `*out`.
    top: Option<unsafe extern "C" fn(u32, *const c_char, usize, *mut V2Buf) -> c_int>,
    /// What `input()` has read of stdin and not given out (5.10): at most so many bytes of it, taken, and their place;
    /// bytes that come next, before what is left; and a file's position put back to it (`stdin::settle`).
    stdin_take: Option<unsafe extern "C" fn(usize, *mut *const u8) -> usize>,
    stdin_give: Option<unsafe extern "C" fn(*const u8, usize)>,
    stdin_settle: Option<unsafe extern "C" fn() -> c_int>,
}

/// `v2_carried(host, prog, argc, argv, stack, early)`: the program run on this thread, whose
/// stack is `stack` bytes; its exit code, and in `*early` whether `exit()` or an uncaught error
/// ended it (bit 0), and whether its end of output lost output it reported (bit 1) or found
/// stdout's reader gone (bit 2).
type Entry = unsafe extern "C" fn(*const V2Host, *mut V2Prog, c_int, *const *const c_char, usize, *mut c_int) -> c_int;

// -- this runtime's side of the ids ----------------------------------------------------------------

/// A function of the compiled program that a block was given (11.8): called through `V2Prog`.
/// `id` is the compiled code's own reference, given back when this goes.
pub struct CarriedFn {
    id: u64,
    pub name: Rc<str>,
    pub builtin: bool,
    /// Each parameter's name and whether it has a default.
    pub params: Vec<(Rc<str>, bool)>,
    pub rest: Option<Rc<str>>,
}

impl Drop for CarriedFn {
    fn drop(&mut self) {
        let release = STATE.try_with(|s| {
            let mut s = s.try_borrow_mut().ok()?;
            if s.fns.get(&self.id).is_some_and(|w| w.strong_count() == 0) {
                s.fns.remove(&self.id);
            }
            s.prog.release
        });
        if let Ok(Some(release)) = release {
            // SAFETY: the compiled code's own function, given the reference it counted for us.
            unsafe { release(self.id) };
        }
    }
}

#[derive(Default)]
struct State {
    /// The values the compiled code holds by id (`id - 1` is the index): handles, functions of
    /// blocks, and the errors that crossed.
    kept: Vec<Option<Value>>,
    free: Vec<usize>,
    /// The V2 functions this runtime holds, by the compiled code's id: one `Func` each while it
    /// lives, so a function passed twice is one function to a worker (11.8).
    fns: HashMap<u64, Weak<Callable>>,
    prog: V2Prog,
    sites: Sites,
    /// For each of `Interp.calls` (`run_for`'s records), the compiled code's calls in progress
    /// when it was pushed: the record is above those, below any made since.
    records: Vec<usize>,
    /// What `v2 build` compiled (`unit/FILE/OFFSET`, `go`), until a block needs it; then where
    /// it was put.
    artifacts: HashMap<String, Vec<u8>>,
    placed: HashMap<String, PathBuf>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
    /// The answer `serve` sends is a native call's (`X_WROTE`), with what its arguments were made
    /// from (`X_SAME`).
    static WROTE: Cell<bool> = const { Cell::new(false) };
    static SAME: RefCell<Same> = RefCell::default();
    /// The interpreter the compiled code's calls reach: `run`'s, or inside a call of a V2
    /// function the borrow that call was made with (as `build::ACTIVE`, 15.9).
    static HOST: Cell<*mut Interp> = const { Cell::new(std::ptr::null_mut()) };
}

fn keep(v: Value) -> u64 {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        match s.free.pop() {
            Some(i) => {
                s.kept[i] = Some(v);
                i as u64 + 1
            }
            None => {
                s.kept.push(Some(v));
                s.kept.len() as u64
            }
        }
    })
}

fn kept(id: u64) -> Value {
    STATE.with(|s| s.borrow().kept.get((id as usize).wrapping_sub(1)).cloned().flatten()).expect("a value the compiled code holds")
}

// -- values as bytes ---------------------------------------------------------------------------------

const X_NULL: u8 = 0;
const X_FALSE: u8 = 1;
const X_TRUE: u8 = 2;
const X_INT: u8 = 3;
const X_FLOAT: u8 = 4;
const X_STR: u8 = 5;
const X_BYTES: u8 = 6;
const X_LIST: u8 = 7;
const X_DICT: u8 = 8;
const X_ERROR: u8 = 9;
/// A V2 function: it stays in the compiled code.
const X_FN: u8 = 10;
/// A handle, a function of a block, or an error that came from here: it stays in this runtime.
const X_HOST: u8 = 11;
/// A list or dict that is open above this place: a value that holds itself.
const X_REF: u8 = 12;
/// The runtime's own error coming back with the place and frames a throw in the compiled code
/// gave it (it had none): its id, the place, the frames.
const X_PLACED: u8 = 13;
/// Before the answer of a call that reached an extern or compiled block's function: the answer
/// is `[result or error, each argument as the call left it, whether it raised]`, so the compiled
/// code copies C's values back into the lists and dicts it gave as the run does, also when the
/// call raised (12.2, 16.8).
const X_WROTE: u8 = 14;
/// Before a list or dict of a native call's answer that is still the one the compiled code
/// sent: its id there, then the items or fields that C's values gave it, which the compiled code
/// copies into that one (12.2); a null when they gave none (a `const` pointer, a call that failed).
const X_SAME: u8 = 15;
/// Among the items after an `X_SAME`: one that C left alone.
const X_KEPT: u8 = 16;

const HOST_FUNC: u8 = 1;
const HOST_CALLABLE: u8 = 2;
/// A handle that is a native pointer, whose messages are 16.6's.
const HOST_NATIVE: u8 = 4;

/// For a native call's answer (`X_SAME`): the lists and dicts the compiled code sent, by address
/// here, with its id for each (each held, so no other takes its address meanwhile; no hash table, as
/// `mem::Keep::made`), and what C's values gave those that they went back into.
#[derive(Default)]
struct Same {
    sent: BTreeMap<usize, (u64, Value)>,
    written: IndexMap<usize, Given>,
}

struct Enc<'a> {
    b: Vec<u8>,
    open: Vec<usize>,
    sm: &'a SourceMap,
    same: Same,
}

impl Enc<'_> {
    fn u32(&mut self, n: u32) {
        self.b.extend_from_slice(&n.to_le_bytes());
    }

    fn u64(&mut self, n: u64) {
        self.b.extend_from_slice(&n.to_le_bytes());
    }

    fn str(&mut self, s: &str) {
        self.u64(s.len() as u64);
        self.b.extend_from_slice(s.as_bytes());
    }

    fn opt(&mut self, s: Option<&str>) {
        self.b.push(s.is_some() as u8);
        if let Some(s) = s {
            self.str(s);
        }
    }

    /// The list or dict at `addr`, and whether the compiled code sent it: then `X_SAME` and what C's values gave it.
    fn same(&mut self, addr: usize) -> bool {
        let id = self.same.sent.get(&addr).map(|(id, _)| *id);
        if let Some(id) = id {
            self.b.push(X_SAME);
            self.u64(id);
            match self.same.written.swap_remove(&addr) {
                Some(Given::Items(items)) => {
                    self.b.push(X_LIST);
                    self.u64(0); // (nothing refers to it)
                    self.u64(items.len() as u64);
                    for v in &items {
                        match v {
                            Some(v) => self.value(v),
                            None => self.b.push(X_KEPT),
                        }
                    }
                }
                Some(Given::Fields(fields)) => self.value(&Value::dict(fields)),
                None => self.b.push(X_NULL),
            }
        }
        id.is_some()
    }

    fn value(&mut self, v: &Value) {
        match v {
            Value::Null => self.b.push(X_NULL),
            Value::Bool(b) => self.b.push(if *b { X_TRUE } else { X_FALSE }),
            Value::Int(n) => {
                self.b.push(X_INT);
                self.u64(*n as u64);
            }
            Value::Float(x) => {
                self.b.push(X_FLOAT);
                self.u64(x.to_bits());
            }
            Value::Str(s) => {
                self.b.push(X_STR);
                self.str(s);
            }
            Value::Bytes(b) => {
                self.b.push(X_BYTES);
                self.u64(b.len() as u64);
                self.b.extend_from_slice(b);
            }
            Value::List(l) => {
                if self.open.contains(&l.addr()) {
                    self.b.push(X_REF);
                    return self.u64(l.addr() as u64);
                }
                if self.same(l.addr()) {
                    return;
                }
                let items = l.borrow().clone();
                self.b.push(X_LIST);
                self.u64(l.addr() as u64);
                self.u64(items.len() as u64);
                self.open.push(l.addr());
                for item in &items {
                    self.value(item);
                }
                self.open.pop();
            }
            Value::Dict(d) => {
                if self.open.contains(&d.addr()) {
                    self.b.push(X_REF);
                    return self.u64(d.addr() as u64);
                }
                if self.same(d.addr()) {
                    return;
                }
                let entries: Vec<(Rc<str>, Value)> = d.borrow().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                self.b.push(X_DICT);
                self.u64(d.addr() as u64);
                self.u64(entries.len() as u64);
                self.open.push(d.addr());
                for (k, item) in &entries {
                    self.str(k);
                    self.value(item);
                }
                self.open.pop();
            }
            Value::Func(f) => match &**f {
                Callable::Carried(c) => {
                    self.b.push(X_FN);
                    self.u64(c.id);
                    self.b.push(c.builtin as u8);
                    self.str(&c.name);
                    self.u32(c.params.len() as u32);
                    for (name, has_default) in &c.params {
                        self.str(name);
                        self.b.push(*has_default as u8);
                    }
                    self.opt(c.rest.as_deref());
                }
                _ => self.host(v, HOST_FUNC | HOST_CALLABLE, "", "", None),
            },
            // A native pointer's messages are its own (16.6): `native` marks it there.
            Value::Handle(h) => self.host(v, if h.callable { HOST_CALLABLE } else { 0 } | if h.is_native() { HOST_NATIVE } else { 0 }, &h.tag, &h.type_name, h.plain_way()),
            Value::Error(e) => self.error(e),
        }
    }

    /// A value that stays here, under a new id, with what the compiled code's messages say of
    /// a handle (11.6): its language, its type there, and for one `to_data` can't convert the
    /// block that can (11.5).
    fn host(&mut self, v: &Value, flags: u8, tag: &str, type_name: &str, plain: Option<String>) {
        self.b.push(X_HOST);
        self.u64(keep(v.clone()));
        self.b.push(flags);
        self.str(tag);
        self.str(type_name);
        self.opt(plain.as_deref());
    }

    /// Every field the run's error has, with what its place shows when it is uncaught (2.4),
    /// and the id under which this runtime keeps it, so it comes back as itself.
    fn error(&mut self, e: &Rc<ErrorValue>) {
        self.b.push(X_ERROR);
        self.str(&e.kind);
        self.str(&e.message);
        self.value(&e.data);
        self.value(&e.cause);
        self.opt(e.hint.get().map(|h| &**h));
        self.opt(e.detail.get().map(|d| &**d));
        self.opt(e.lang.as_deref());
        self.opt(e.foreign_type.as_deref());
        match e.span.get() {
            Some(span) => {
                let (text, pad) = crate::runtime::error::excerpt_parts(self.sm, *span);
                self.b.push(1);
                self.u32(span.file.0);
                self.u32(span.line);
                self.u32(span.col);
                self.str(&self.sm.file(span.file).display.clone());
                self.str(&text);
                self.u32(pad as u32);
            }
            None => self.b.push(0),
        }
        match e.trace.get() {
            Some(trace) => {
                self.b.push(1);
                self.u32(trace.len() as u32);
                for frame in trace.iter() {
                    self.str(frame);
                }
            }
            None => self.b.push(0),
        }
        self.u64(keep(Value::Error(e.clone())));
    }
}

fn encode(sm: &SourceMap, v: &Value) -> Vec<u8> {
    encode_same(sm, v, Same::default())
}

fn encode_same(sm: &SourceMap, v: &Value, same: Same) -> Vec<u8> {
    let mut enc = Enc { b: Vec::new(), open: Vec::new(), sm, same };
    enc.value(v);
    enc.b
}

/// Reads what the compiled code (or `Enc`) wrote: this program's own bytes, so anything else is
/// a bug, and a panic (exit 101).
struct Dec<'a> {
    r: Reader<'a>,
    open: HashMap<u64, Value>,
    sm: &'a SourceMap,
    /// Each list and dict made here, by address, with the compiled code's id for it; held.
    made: BTreeMap<usize, (u64, Value)>,
}

impl Dec<'_> {
    fn value(&mut self) -> Value {
        match self.r.byte() {
            X_NULL => Value::Null,
            X_FALSE => Value::Bool(false),
            X_TRUE => Value::Bool(true),
            X_INT => Value::Int(self.r.u64() as i64),
            X_FLOAT => Value::Float(f64::from_bits(self.r.u64())),
            X_STR => Value::Str(self.r.str().into()),
            X_BYTES => {
                let n = self.r.u64() as usize;
                Value::Bytes(self.r.bytes(n).into())
            }
            X_LIST => {
                let (id, n) = (self.r.u64(), self.r.u64() as usize);
                let list = Value::list(Vec::with_capacity(n.min(1 << 16)));
                if let Value::List(l) = &list {
                    self.made.insert(l.addr(), (id, list.clone()));
                }
                self.open.insert(id, list.clone());
                for _ in 0..n {
                    let item = self.value();
                    if let Value::List(l) = &list {
                        l.borrow_mut().push(item);
                    }
                }
                self.open.remove(&id);
                list
            }
            X_DICT => {
                let (id, n) = (self.r.u64(), self.r.u64() as usize);
                let dict = Value::dict(DictMap::with_capacity(n.min(1 << 16)));
                if let Value::Dict(d) = &dict {
                    self.made.insert(d.addr(), (id, dict.clone()));
                }
                self.open.insert(id, dict.clone());
                for _ in 0..n {
                    let key = self.r.str();
                    let item = self.value();
                    if let Value::Dict(d) = &dict {
                        d.borrow_mut().insert(key, item);
                    }
                }
                self.open.remove(&id);
                dict
            }
            X_REF => {
                let id = self.r.u64();
                self.open.get(&id).cloned().expect("a list or dict open above")
            }
            X_ERROR => Value::Error(self.error()),
            X_PLACED => {
                let id = self.r.u64();
                let at = V2At { file: self.r.u32(), line: self.r.u32(), col: self.r.u32() };
                let trace: Vec<Rc<str>> = (0..self.r.u32()).map(|_| self.r.str()).collect();
                let v = kept(id);
                // As a throw in a run places an error once: what it has already stays.
                if let Value::Error(e) = &v {
                    let _ = e.span.set(span_at(self.sm, at));
                    let _ = e.trace.set(trace.into());
                }
                v
            }
            X_FN => self.function(),
            X_HOST => {
                let id = self.r.u64();
                self.r.byte();
                self.r.str();
                self.r.str();
                self.r.opt();
                kept(id)
            }
            other => panic!("a value of an unknown kind ({other}) crossed"),
        }
    }

    /// A V2 function, with the reference the compiled code counted for this node: a function
    /// this runtime holds already is that one again, and the reference goes back.
    fn function(&mut self) -> Value {
        let id = self.r.u64();
        let builtin = self.r.byte() != 0;
        let name = self.r.str();
        let params = (0..self.r.u32()).map(|_| (self.r.str(), self.r.byte() != 0)).collect();
        let rest = self.r.opt();
        let known = STATE.with(|s| s.borrow().fns.get(&id).and_then(Func::upgrade));
        if let Some(f) = known {
            let release = STATE.with(|s| s.borrow().prog.release);
            if let Some(release) = release {
                // SAFETY: as `CarriedFn::drop`; the function this runtime holds keeps it alive.
                unsafe { release(id) };
            }
            return Value::Func(f);
        }
        let f = Func::new(Callable::Carried(CarriedFn { id, name, builtin, params, rest }));
        STATE.with(|s| s.borrow_mut().fns.insert(id, f.downgrade()));
        Value::Func(f)
    }

    fn error(&mut self) -> Rc<ErrorValue> {
        let (kind, message) = (self.r.str(), self.r.str());
        let mut e = ErrorValue::with_data(kind, message.into(), Value::Null);
        e.data = self.value();
        e.cause = self.value();
        if let Some(hint) = self.r.opt() {
            let _ = e.hint.set(hint);
        }
        if let Some(detail) = self.r.opt() {
            let _ = e.detail.set(detail);
        }
        e.lang = self.r.opt();
        e.foreign_type = self.r.opt();
        if self.r.byte() != 0 {
            let (file, line, col) = (FileId(self.r.u32()), self.r.u32(), self.r.u32());
            self.r.str();
            self.r.str();
            self.r.u32();
            let _ = e.span.set(span_at(self.sm, V2At { file: file.0, line, col }));
        }
        if self.r.byte() != 0 {
            let trace: Vec<Rc<str>> = (0..self.r.u32()).map(|_| self.r.str()).collect();
            let _ = e.trace.set(trace.into());
        }
        // An error that came from here crosses back as X_HOST, so this one is the program's own.
        self.r.u64();
        Rc::new(e)
    }
}

fn decode(sm: &SourceMap, b: &[u8]) -> Value {
    decode_made(sm, b).0
}

/// A value, with the compiled code's id of each list and dict in it, by its address here.
fn decode_made(sm: &SourceMap, b: &[u8]) -> (Value, BTreeMap<usize, (u64, Value)>) {
    let mut dec = Dec { r: Reader(b), open: HashMap::new(), sm, made: BTreeMap::new() };
    let v = dec.value();
    (v, dec.made)
}

/// A place the compiled code names, as the span a run's error would have there.
fn span_at(sm: &SourceMap, at: V2At) -> Span {
    let file = FileId(at.file);
    sm.span_at(file, at.line, at.col).unwrap_or(Span { file, lo: 0, hi: 0, line: at.line, col: at.col })
}

// -- what the compiled code calls --------------------------------------------------------------------

/// `v` into a buffer the compiled code frees.
fn give(out: *mut V2Buf, bytes: &[u8]) {
    // SAFETY: `out` is the caller's; malloc'd memory of the size copied into.
    unsafe {
        let p = libc::malloc(bytes.len().max(1)) as *mut u8;
        assert!(!p.is_null(), "out of memory");
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        *out = V2Buf { p, n: bytes.len() };
    }
}

/// A buffer the compiled code gave, read and freed.
fn take(sm: &SourceMap, buf: V2Buf) -> Value {
    // SAFETY: the compiled code's malloc'd buffer of `n` bytes, ours to free.
    unsafe {
        let v = decode(sm, std::slice::from_raw_parts(buf.p, buf.n));
        libc::free(buf.p as *mut c_void);
        v
    }
}

/// One call from the compiled code: `f` on the interpreter, its outcome into `*out`. A panic
/// can't unwind into C: it ends the program as a panic does anywhere (6.5).
fn serve(out: *mut V2Buf, f: impl FnOnce(&mut Interp) -> Exec<Value>) -> c_int {
    serve_to(out, f, |it, v| {
        let bytes = if WROTE.take() {
            let mut b = vec![X_WROTE];
            b.extend(encode_same(&it.sm, &v, SAME.take()));
            b
        } else {
            encode(&it.sm, &v)
        };
        give(out, &bytes);
    })
}

/// As `serve`, with what gives the compiled code the result.
fn serve_to(out: *mut V2Buf, f: impl FnOnce(&mut Interp) -> Exec<Value>, done: impl FnOnce(&Interp, Value)) -> c_int {
    let status = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: set by `run`, or by `call` from the borrow it was called with; the compiled
        // code runs on this thread only, inside a call this runtime made of it, which holds no
        // other borrow across it.
        let it: &mut Interp = unsafe { &mut *HOST.get() };
        WROTE.set(false);
        match f(it) {
            Ok(v) => {
                done(it, v);
                0
            }
            Err(Flow::Error(e)) => {
                give(out, &encode(&it.sm, &Value::Error(e)));
                1
            }
            Err(Flow::Exit(code)) => {
                give(out, &encode(&it.sm, &Value::Int(code.into())));
                2
            }
            Err(Flow::Return(_) | Flow::Break | Flow::Continue) => unreachable!("only a V2 body returns, breaks or continues"),
        }
    }));
    status.unwrap_or_else(|_| crate::engines::process::exit_now(101))
}

/// The bytes of a call's argument, which stay as they are until that call returns.
unsafe fn bytes<'a>(p: *const u8, n: usize) -> &'a [u8] {
    if n == 0 {
        return &[];
    }
    // SAFETY: the caller's buffer, alive for the call.
    unsafe { std::slice::from_raw_parts(p, n) }
}

fn block_of(file: u32, offset: u32) -> Rc<EngineBlock> {
    STATE.with(|s| s.borrow().sites.blocks.get(&(file, offset)).cloned()).expect("a block of the program's sources")
}

/// What reaching a block with args does before they are evaluated (12.1): `true`, or `false`
/// when the reach is over (a definition block reached before), its args not evaluated.
unsafe extern "C" fn host_block_begin(file: u32, offset: u32, out: *mut V2Buf) -> c_int {
    serve(out, |it| it.block_begin(&block_of(file, offset)).map(Value::Bool))
}

/// A block is reached (12.1), its args evaluated: the rest of the reach that `host_block_begin`
/// began, or for a block without args all of it.
unsafe extern "C" fn host_block(file: u32, offset: u32, args: *const u8, n: usize, want_value: c_int, out: *mut V2Buf) -> c_int {
    serve(out, |it| {
        let b = block_of(file, offset);
        // SAFETY: `v2_block` frees them after this call.
        let Value::List(args) = decode(&it.sm, unsafe { bytes(args, n) }) else { unreachable!("a block's args are a list") };
        it.block_args = Some(args.borrow().clone());
        let frame = it.files[&b.unit_id.file].frame.clone();
        let r = if b.args.is_empty() { it.exec_block(&b, &frame, want_value != 0) } else { it.run_block(&b, &frame, want_value != 0) };
        it.block_args = None;
        r
    })
}

/// An arg of a definition block that `host_block_begin` began failed (12.1 step 4): the block
/// keeps the error, as in a run, and it is raised as the block's.
unsafe extern "C" fn host_block_failed(file: u32, offset: u32, err: *const u8, n: usize, out: *mut V2Buf) -> c_int {
    serve(out, |it| {
        let b = block_of(file, offset);
        // SAFETY: `v2_block_failed` frees them after this call.
        let Value::Error(e) = decode(&it.sm, unsafe { bytes(err, n) }) else { unreachable!("an arg's error") };
        let frame = it.files[&b.unit_id.file].frame.clone();
        it.unit_ran(&b, &frame, Err(Flow::Error(e)))
    })
}

/// `import … from` (13.4), `extern` (16.1) or `lang` (17.2) runs: what it binds, in the order
/// of its local names (`check::declarations`), which the compiled code declares.
unsafe extern "C" fn host_import(file: u32, offset: u32, out: *mut V2Buf) -> c_int {
    serve(out, |it| {
        let d = STATE.with(|s| s.borrow().sites.decls.get(&(file, offset)).cloned()).expect("a statement of the program's sources");
        let bound = match d {
            Decl::Import(imp) => it.import_values(&imp)?,
            Decl::Extern(x) => it.extern_values(&x)?,
            Decl::Lang { tag, entries, at } => {
                let values = entries.iter().map(|(k, v)| (&**k, v.clone())).collect();
                let r = crate::runtime::builtins::declare_lang(it, &tag, values, at);
                it.at(r, at)?;
                Vec::new()
            }
        };
        Ok(Value::list(bound.into_iter().map(|(_, v)| v).collect()))
    })
}

/// A statement the compiled code has this runtime run (`host_import`).
#[derive(Clone)]
pub(crate) enum Decl {
    Import(Rc<EngineImport>),
    Extern(Rc<crate::syntax::ast::Extern>),
    /// Its values are literals (`literal`), so they are read here.
    Lang { tag: Rc<str>, entries: Vec<(Rc<str>, Value)>, at: Span },
}

/// A `lang` statement's value written as a literal (a string, a number, a list of those…),
/// which this runtime reads itself; `None` for an expression only V2 code computes.
pub(crate) fn literal(e: &crate::syntax::ast::Expr) -> Option<Value> {
    match &e.kind {
        crate::syntax::ast::ExprKind::List(items) => Some(Value::list(items.iter().map(literal).collect::<Option<_>>()?)),
        _ => crate::runtime::interp::vm::literal(e),
    }
}

/// A function of this runtime whose method `name` is called (`f.y(…)`): what the run's method
/// call reaches before the args (5.7): a waiting import settled (12.7), then for a Proxy or a
/// route the object it names (13.4); else a function's method is the run's TypeError.
unsafe extern "C" fn host_follow(id: u64, name: *const c_char, name_len: usize, at: V2At, out: *mut V2Buf) -> c_int {
    serve(out, |it| {
        let at = span_at(&it.sm, at);
        // SAFETY: a name in the program's own code, which is never unloaded.
        let name = member_name(unsafe { bytes(name as *const u8, name_len) }, at);
        let o = it.settled(kept(id), at)?;
        if let Some(target) = it.members_of(&o, at)? {
            return Ok(target);
        }
        it.check_method(&o, &name)?;
        Ok(o)
    })
}

/// A member's name at `at`, as the walker's `Name` has it.
fn member_name(text: &[u8], at: Span) -> crate::syntax::ast::Name {
    crate::syntax::ast::Name { text: String::from_utf8_lossy(text).into(), span: at, slot: 0, method: Default::default() }
}

/// `[positional, [[name, value], …]]` as a call's arguments.
fn call_args(v: Value) -> (Vec<Value>, Vec<(Rc<str>, Value)>) {
    let Value::List(both) = v else { unreachable!("a call's arguments are two lists") };
    let both = both.borrow();
    let (Value::List(pos), Value::List(named)) = (&both[0], &both[1]) else { unreachable!("a call's arguments are two lists") };
    let named = named
        .borrow()
        .iter()
        .map(|pair| match pair {
            Value::List(p) => match &p.borrow()[..] {
                [Value::Str(k), v] => (Rc::from(&**k), v.clone()),
                _ => unreachable!("a named argument is a name and a value"),
            },
            _ => unreachable!("a named argument is a name and a value"),
        })
        .collect();
    let pos = pos.borrow().clone();
    (pos, named)
}

/// `f(args)`, or with `method` `h.method(args)` in one round trip (5.7, 11.3).
unsafe extern "C" fn host_call(id: u64, method: *const c_char, method_len: usize, args: *const u8, n: usize, at: V2At, out: *mut V2Buf) -> c_int {
    serve(out, |it| {
        let at = span_at(&it.sm, at);
        // SAFETY: `v2_foreign_call` and `v2_carried_builtin` free them after this call.
        let (args, made) = decode_made(&it.sm, unsafe { bytes(args, n) });
        let (pos, named) = call_args(args);
        // Id 0: the builtin `method` names, which needs this runtime's state (`has_lang`; `exec`
        // and `parallel`, whose program and copies the watchdog stops and ends with the run, 6.5),
        // or an operator on a handle (11.7).
        if id == 0 {
            // SAFETY: a literal of `v2_carried_builtin`'s callers.
            let name = String::from_utf8_lossy(unsafe { bytes(method as *const u8, method_len) });
            let r = match (BinOp::of_text(&name), &pos[..]) {
                (Some(op), [a, b]) => ops::binop(op, a, b).or_else(|f| it.ask_operator(op, a, b, at, f)),
                (Some(_), [a]) => ops::neg(a).or_else(|f| it.ask_neg(a, at, f)),
                _ => {
                    let def = crate::runtime::builtins::BUILTINS.iter().find(|d| d.name == name).expect("a builtin of this runtime");
                    it.call_value(&Value::func(Callable::Builtin(def)), pos, named, at)
                }
            };
            return r.map_err(|f| it.raise(f, at));
        }
        let r = match (kept(id), method.is_null()) {
            (Value::Handle(h), false) => {
                // SAFETY: `v2_foreign_call`'s caller holds this str until that returns.
                let name = String::from_utf8_lossy(unsafe { bytes(method as *const u8, method_len) }).into_owned();
                it.handle_call(&h, Some(&name), pos, named, at)
            }
            (f, true) => {
                // The arguments as the call left them: an extern's or a compiled block's
                // function gives C's values back in the lists and dicts, also when it raised
                // (12.2, 16.8).
                let mut given: Vec<Value> = pos.iter().map(|v| if matches!(v, Value::List(_) | Value::Dict(_)) { v.clone() } else { Value::Null }).collect();
                let outer = WRITTEN.replace(Some(IndexMap::new()));
                let r = it.call_value(&f, pos, named, at).map_err(|f| it.raise(f, at));
                let written = WRITTEN.replace(outer).unwrap_or_default();
                if reached_native(&f).is_none() {
                    return r;
                }
                let (v, raised) = match r {
                    Ok(v) => (v, false),
                    Err(Flow::Error(e)) => (Value::Error(e), true),
                    Err(other) => return Err(other),
                };
                // And those inside them: what they are in may not go back itself, as it is `const` or as one of its new values
                // didn't fit.
                let an_argument = |addr: usize| given.iter().any(|v| matches!(v, Value::List(l) if l.addr() == addr) || matches!(v, Value::Dict(d) if d.addr() == addr));
                let inner: Vec<Value> = written.keys().filter(|addr| !an_argument(**addr)).filter_map(|addr| Some(made.get(addr)?.1.clone())).collect();
                given.extend(inner);
                WROTE.set(true);
                SAME.set(Same { sent: made, written });
                return Ok(Value::list(vec![v, Value::list(given), Value::Bool(raised)]));
            }
            (f, false) => it.call_value(&f, pos, named, at),
        };
        r.map_err(|f| it.raise(f, at))
    })
}

/// `f(args)` for an extern's or a compiled block's function, none of its arguments a value that needs bytes or that C
/// could change: called at once, as in a run. -1: `f` is another function.
unsafe extern "C" fn host_plain(id: u64, args: *const V2Plain, n: c_int, at: V2At, got: *mut V2Plain, out: *mut V2Buf) -> c_int {
    let f = kept(id);
    let Some(f) = reached_native(&f) else { return -1 };
    // SAFETY: `plain_call`'s own array, of which it filled `n`, up to 8.
    let args = unsafe { std::slice::from_raw_parts(args, n as usize) };
    let mut values: [Value; 8] = std::array::from_fn(|_| Value::Null);
    for (v, a) in values.iter_mut().zip(args) {
        // SAFETY: the word is what its node says, and a str is copied while its value, an argument, holds it.
        *v = unsafe {
            match a.x as u8 {
                X_NULL => Value::Null,
                X_INT => Value::Int(a.word.i),
                X_FLOAT => Value::Float(a.word.f),
                X_STR => Value::str(&String::from_utf8_lossy(bytes(a.word.p, a.n))),
                X_HOST => kept(a.word.id),
                x => Value::Bool(x == X_TRUE),
            }
        };
    }
    serve_to(
        out,
        |it| {
            let at = span_at(&it.sm, at);
            it.call_native(f, &values[..args.len()], false, at)
        },
        |it, v| {
            let (x, word) = match v {
                Value::Null => (X_NULL, PlainWord { i: 0 }),
                Value::Bool(b) => (if b { X_TRUE } else { X_FALSE }, PlainWord { i: 0 }),
                Value::Int(i) => (X_INT, PlainWord { i }),
                Value::Float(f) => (X_FLOAT, PlainWord { f }),
                v => {
                    give(out, &encode(&it.sm, &v));
                    (X_WROTE, PlainWord { i: 0 })
                }
            };
            // SAFETY: `plain_call`'s own variable, which it reads after this call.
            unsafe { got.write(V2Plain { x: x.into(), word, n: 0 }) };
        },
    )
}

/// The extern's or compiled block's function that a call of `f` reaches: `f` is one, or a
/// waiting import (12.7) settled to one.
fn reached_native(f: &Value) -> Option<&crate::ffi::call::NativeFn> {
    let Value::Func(c) = f else { return None };
    match &**c {
        Callable::Native(f) => Some(f),
        Callable::Waiting { resolved, .. } => match resolved.get()? {
            Value::Func(c) => match &**c {
                Callable::Native(f) => Some(f),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

/// `h.name` (`attr` 1), `h[key]` (0, 11.3) or `h[a:b]` (2, the key a list of both).
unsafe extern "C" fn host_get(id: u64, attr: c_int, key: *const u8, n: usize, at: V2At, out: *mut V2Buf) -> c_int {
    serve(out, |it| {
        let at = span_at(&it.sm, at);
        // SAFETY: `get` in `host.c` frees them after this call.
        let key = decode(&it.sm, unsafe { bytes(key, n) });
        let r = match (kept(id), &key, attr != 0) {
            (h, Value::List(ends), true) => {
                let ends: Vec<Option<Value>> = ends.borrow().iter().map(|v| Some(v.clone()).filter(|v| !matches!(v, Value::Null))).collect();
                it.slice(&h, ends[0].as_ref(), ends[1].as_ref(), at)
            }
            (Value::Handle(h), Value::Str(name), true) => it.handle_getattr(&h, name, at),
            (Value::Handle(h), _, _) => it.handle_getitem(&h, &key, at),
            // A function's member, as the walker reads it: an imported class's is its object's,
            // anything else the TypeError with its hint (13.4).
            (f, Value::Str(name), true) => it.member_step(f, &member_name(name.as_bytes(), at)),
            _ => unreachable!("only a handle is indexed here"),
        };
        r.map_err(|f| it.raise(f, at))
    })
}

/// `h.name = v` (`attr`), or `h[key] = v`: `[key, v]` (11.3).
unsafe extern "C" fn host_set(id: u64, attr: c_int, pair: *const u8, n: usize, at: V2At, out: *mut V2Buf) -> c_int {
    serve(out, |it| {
        let at = span_at(&it.sm, at);
        // SAFETY: `set` in `host.c` frees them after this call.
        let Value::List(pair) = decode(&it.sm, unsafe { bytes(pair, n) }) else { unreachable!("a key and a value") };
        let (key, v) = (pair.borrow()[0].clone(), pair.borrow()[1].clone());
        let r = match (kept(id), &key, attr != 0) {
            (Value::Handle(h), Value::Str(name), true) => it.handle_setattr(&h, name, &v, at),
            (Value::Handle(h), _, _) => it.handle_setitem(&h, &key, &v, at),
            (f, Value::Str(name), true) => it.set_member(&f, &member_name(name.as_bytes(), at), v),
            _ => unreachable!("only a handle is indexed here"),
        };
        r.map(|()| Value::Null).map_err(|f| it.raise(f, at))
    })
}

/// One of a handle's own operations at `at`, its error placed there.
fn handle_op(id: u64, at: V2At, out: *mut V2Buf, op: impl FnOnce(&mut Interp, &Value, Span) -> Exec<Value>) -> c_int {
    serve(out, |it| {
        let at = span_at(&it.sm, at);
        op(it, &kept(id), at).map_err(|f| it.raise(f, at))
    })
}

/// `len(h)` (11.3).
unsafe extern "C" fn host_len(id: u64, at: V2At, out: *mut V2Buf) -> c_int {
    handle_op(id, at, out, |it, v, at| match v {
        Value::Handle(h) => it.handle_len(h, at).map(Value::Int),
        other => crate::runtime::error::type_error(format!("len() needs a str, bytes, list or dict, got {}", other.type_name())),
    })
}

/// `str(v)`: a handle's text is its language's (11.3), a function's the run's.
unsafe extern "C" fn host_str(id: u64, at: V2At, out: *mut V2Buf) -> c_int {
    handle_op(id, at, out, |it, v, at| it.str_of(v, at).map(|s| Value::str(&s)))
}

/// `to_data(h)` (11.5); anything else is itself.
unsafe extern "C" fn host_to_data(id: u64, at: V2At, out: *mut V2Buf) -> c_int {
    handle_op(id, at, out, |it, v, at| match v {
        Value::Handle(h) => it.handle_value(h, at),
        other => Ok(other.clone()),
    })
}

/// `for … in h` starts (11.4): `[iterator, whether h is a mapping]`.
unsafe extern "C" fn host_iter(id: u64, pairs: c_int, at: V2At, out: *mut V2Buf) -> c_int {
    handle_op(id, at, out, |it, v, at| {
        let Value::Handle(h) = v else { unreachable!("only a handle is iterated here") };
        let (iterator, mapping) = it.handle_iter(h, pairs != 0, at)?;
        Ok(Value::list(vec![Value::Handle(iterator), Value::Bool(mapping)]))
    })
}

/// An iterator's next items (11.4): `[items, whether it is done]`.
unsafe extern "C" fn host_next(id: u64, at: V2At, out: *mut V2Buf) -> c_int {
    handle_op(id, at, out, |it, v, at| {
        let Value::Handle(h) = v else { unreachable!("only a handle is iterated here") };
        let (items, done) = it.handle_next(h, at)?;
        Ok(Value::list(vec![Value::list(items), Value::Bool(done)]))
    })
}

/// `a == b` of two values that stay here (5.2).
extern "C" fn host_eq(a: u64, b: u64) -> c_int {
    let done = std::panic::catch_unwind(|| matches!(ops::eq(&kept(a), &kept(b)), Ok(true)) as c_int);
    done.unwrap_or_else(|_| crate::engines::process::exit_now(101))
}

/// The compiled code let go of a value this runtime kept for it.
extern "C" fn host_release(id: u64) {
    let v = STATE.try_with(|s| {
        let mut s = s.try_borrow_mut().ok()?;
        let i = (id as usize).wrapping_sub(1);
        let v = s.kept.get_mut(i)?.take();
        s.free.push(i);
        v
    });
    // Dropped outside the borrow: a handle only queues its release (11.2), a function gives
    // its reference back to the compiled code.
    drop(v);
}

/// The compiled code found its output's reader gone (6.5): the languages stop at once, no
/// `bye`, and the run folder goes.
extern "C" fn host_stop(code: c_int) {
    crate::engines::process::exit_now(code)
}

/// Where the compiled code would run a catch or finally, print a diagnostic or touch a file after
/// an interrupt: it stops, as the run's interpreter does (6.5).
extern "C" fn host_stopped() {
    crate::engines::process::stop_if_interrupted()
}

/// The compiled program's `input(echo: false)`: the run's own `EchoOff`, which Ctrl+C's and
/// Ctrl+Z's paths know about (6.5).
extern "C" fn host_echo(off: c_int) -> c_int {
    let done = std::panic::catch_unwind(|| crate::runtime::builtins::program_echo(off != 0) as c_int);
    done.unwrap_or_else(|_| crate::engines::process::exit_now(101))
}

/// Functions of the loaded program that this runtime calls from its own code, not the program's:
/// `v2_carried_held` (what it holds for stdout, written, from any thread) and `v2_carried_fork`
/// (its output lock around `parallel`'s fork, 5.15).
struct Hooks {
    held: unsafe extern "C" fn(),
    fork: unsafe extern "C" fn(c_int),
}

static HOOKS: std::sync::OnceLock<Hooks> = std::sync::OnceLock::new();

/// The interrupt path (6.5): what the compiled program holds for stdout goes out too, from the
/// thread `write_pending` starts (the program's thread may be inside a write, holding the lock).
pub(crate) fn write_held() {
    if let Some(h) = HOOKS.get() {
        // SAFETY: a function of the loaded program, which is never unloaded.
        unsafe { (h.held)() }
    }
}

/// `parallel`'s copies (5.15): the program's output lock is held while they are made, so its
/// helper thread doesn't hold it in a copy; a copy drops what the program held. Nothing to do
/// without a program.
pub(crate) struct ForkLock(Option<unsafe extern "C" fn(c_int)>);

pub(crate) fn fork_lock() -> ForkLock {
    let fork = HOOKS.get().map(|h| h.fork);
    if let Some(f) = fork {
        // SAFETY: as `write_held`'s.
        unsafe { f(1) }
    }
    ForkLock(fork)
}

impl ForkLock {
    /// In a copy: the lock let go of, what the program held dropped.
    pub(crate) fn in_copy(mut self) {
        if let Some(f) = self.0.take() {
            // SAFETY: as `write_held`'s.
            unsafe { f(2) }
        }
    }
}

impl Drop for ForkLock {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            // SAFETY: as `write_held`'s.
            unsafe { f(0) }
        }
    }
}

/// What a compiled block's library or the C runtime holds for stdout, written before the
/// compiled code's next write, as `Out` does before the run's (16.7): 0, `EPIPE` (the reader went
/// away), the errno, or -1 (a library's own stream failed: `flush_native`'s message).
extern "C" fn host_flush_native() -> c_int {
    let done = std::panic::catch_unwind(|| match crate::ffi::call::flush_native() {
        Ok(()) => 0,
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => libc::EPIPE,
        Err(e) => e.raw_os_error().unwrap_or(-1),
    });
    done.unwrap_or_else(|_| crate::engines::process::exit_now(101))
}

// -- what this runtime calls ---------------------------------------------------------------------------

fn prog() -> V2Prog {
    STATE.with(|s| s.borrow().prog)
}

/// Call a function of the compiled program (5.7): what `call_value` does for a `Carried`.
pub fn call(it: &mut Interp, f: &CarriedFn, pos: Vec<Value>, named: Vec<(Rc<str>, Value)>, at: Span) -> Exec<Value> {
    let named: Vec<Value> = named.into_iter().map(|(k, v)| Value::list(vec![Value::Str(k.into()), v])).collect();
    let args = encode(&it.sm, &Value::list(vec![Value::list(pos), Value::list(named)]));
    let call = prog().call.expect("a carried program");
    let mut out = V2Buf { p: std::ptr::null_mut(), n: 0 };
    let outer = HOST.replace(it as *mut Interp);
    let at = V2At { file: at.file.0, line: at.line, col: at.col };
    // SAFETY: the compiled code's function, with a buffer that lives across the call; it reads
    // `it` only through HOST, which is this borrow until the call returns.
    let status = unsafe { call(f.id, args.as_ptr(), args.len(), at, &mut out) };
    HOST.set(outer);
    let v = take(&it.sm, out);
    match (status, v) {
        (0, v) => Ok(v),
        (1, Value::Error(e)) => Err(Flow::Error(e)),
        (2, Value::Int(code)) => Err(Flow::Exit(code as i32)),
        _ => unreachable!("a call's status and what came with it"),
    }
}

/// The V2 calls in progress (5.8), which only the compiled code knows.
pub fn depth() -> usize {
    // SAFETY: the compiled code's function; it reads its own state.
    prog().depth.map_or(0, |d| unsafe { d() } as usize)
}

/// What the compiled code's `input()` holds of stdin (`stdin::take`), at most `most` bytes; `None`: not a built program.
pub fn stdin_take(most: usize) -> Option<Vec<u8>> {
    let take = prog().stdin_take?;
    let mut at = std::ptr::null();
    // SAFETY: the compiled code's function, which says where the bytes are; they stay until it reads on.
    Some(unsafe {
        let n = take(most, &mut at);
        bytes(at, n).to_vec()
    })
}

/// `back` comes next of the compiled code's stdin (`stdin::give`): whether this is a built program.
pub fn stdin_give(back: &[u8]) -> bool {
    let Some(give) = prog().stdin_give else { return false };
    // SAFETY: the compiled code's function, which copies them.
    unsafe { give(back.as_ptr(), back.len()) };
    true
}

/// `stdin::settle` for what the compiled code holds; `None`: not a built program.
pub fn stdin_settle() -> Option<bool> {
    // SAFETY: the compiled code's function, which takes nothing.
    prog().stdin_settle.map(|settle| unsafe { settle() } != 0)
}

/// `f` run with one more of this runtime's records (`Interp::run_for`), pushed when the compiled
/// code had `depth` calls in progress (`None`: not a built program).
pub fn with_record<T>(depth: Option<usize>, f: impl FnOnce() -> T) -> T {
    let Some(depth) = depth else { return f() };
    STATE.with(|s| s.borrow_mut().records.push(depth));
    let r = f();
    STATE.with(|s| s.borrow_mut().records.pop());
    r
}

/// What `Interp::trace_at` gives in a run (5.9, 2.5): the frames of the V2 calls in progress,
/// innermost first, from `span`. `records`, outermost first, are this runtime's own (`run_for`'s:
/// what a waiting import does at the use that needs its language, 12.7), each above the compiled
/// code's calls that were in progress when it was pushed.
pub fn trace_at(sm: &SourceMap, span: Span, records: &[(Option<&str>, Span)]) -> Rc<[Rc<str>]> {
    let p = prog();
    let n = depth();
    let depths = STATE.with(|s| s.borrow().records.clone());
    debug_assert_eq!(depths.len(), records.len(), "a depth for each record");
    let mut out: Vec<Rc<str>> = Vec::with_capacity(n + records.len() + 1);
    let mut loc = (sm.file(span.file).display.to_string(), span.line as i64);
    let mut k = records.len();
    for level in (0..=n).rev() {
        while k > 0 && depths.get(k - 1).is_some_and(|&d| d >= level) {
            k -= 1;
            let (name, site) = records[k];
            out.push(match name {
                Some(name) => format!("{name} ({}:{})", loc.0, loc.1).into(),
                None => format!("{}:{}", loc.0, loc.1).into(),
            });
            loc = (sm.file(site.file).display.to_string(), site.line as i64);
        }
        if level == 0 {
            break;
        }
        let i = n - level;
        let (mut name, mut name_len, mut file, mut file_len, mut line) = (std::ptr::null(), 0usize, std::ptr::null(), 0usize, 0 as c_int);
        // SAFETY: what the call below gives: a function's name or a file's, in the program's tables, which live for the
        // run.
        let text = |p: *const c_char, n: usize| String::from_utf8_lossy(unsafe { bytes(p as *const u8, n) }).into_owned();
        // SAFETY: the compiled code's function, which fills the five; more than `i` calls are in progress (`depth`).
        unsafe { p.frame.expect("a carried program")(i as c_int, &mut name, &mut name_len, &mut file, &mut file_len, &mut line) };
        out.push(match name.is_null() {
            false => format!("{} ({}:{})", text(name, name_len), loc.0, loc.1).into(),
            true => format!("{}:{}", loc.0, loc.1).into(),
        });
        loc = (text(file, file_len), line.into());
    }
    out.push(format!("{}:{}", loc.0, loc.1).into());
    out.into()
}

/// File `file`'s top-level `name` by now, as the compiled code's frame of it has it: its value
/// and whether it is a constant (13.6's `v2` routes).
pub fn top(sm: &SourceMap, file: FileId, name: &str) -> Option<(Value, bool)> {
    let top = prog().top?;
    let mut out = V2Buf { p: std::ptr::null_mut(), n: 0 };
    // SAFETY: the compiled code's function, with a name and a buffer that live across the call;
    // it reads its frames only.
    let kind = unsafe { top(file.0, name.as_ptr() as *const c_char, name.len(), &mut out) };
    if kind == 0 {
        return None;
    }
    Some((take(sm, out), kind == 2))
}

/// What `name` is where the block being run is, as the compiled code's scopes have it (DOCS
/// 4.4's hint for a block that names a V2 variable).
pub fn held(name: &str) -> Option<crate::engines::units::Held> {
    use crate::engines::units::Held;
    // SAFETY: the compiled code's function, with a name that lives across the call.
    match unsafe { prog().name?(name.as_ptr() as *const c_char, name.len()) } {
        1 => Some(Held::Builtin),
        2 => Some(Held::Func),
        3 => Some(Held::Imported),
        4 => Some(Held::Variable),
        5 => Some(Held::Native),
        _ => None,
    }
}

/// The payload's name of what `v2 build` compiled for a block (23.6).
pub(crate) fn unit_entry(unit: crate::syntax::ast::UnitId) -> String {
    format!("unit/{}/{}", unit.file.0, unit.offset)
}

/// A program's bytes as `prog` in the build cache's entry named by their sha256, written there
/// first if that entry doesn't hold them; `None` when it can't be.
fn cached_program(root: &std::path::Path, bytes: &[u8]) -> Option<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let k = super::cache::sha256_hex(bytes);
    let prog = root.join(&k).join("prog");
    match std::fs::metadata(&prog) {
        Ok(m) if m.len() == bytes.len() as u64 && super::cache::elf_complete(&prog) => return Some(prog),
        // Damaged: written again.
        Ok(_) => {
            let _ = std::fs::remove_dir_all(root.join(&k));
        }
        Err(_) => {}
    }
    let tmp = super::cache::temp_dir(root, &k).ok()?;
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o700).open(tmp.join("prog")).and_then(|mut f| f.write_all(bytes)).ok()?;
    super::cache::commit(root, &tmp, &k, &["prog"]).ok().map(|entry| entry.join("prog"))
}

/// The payload's name of the headers `v2 build` read for an `extern` with `#include` (23.6).
fn header_entry(x: &crate::syntax::ast::Extern) -> String {
    format!("extern/{}/{}", x.body_span.file.0, x.body_span.lo)
}

/// The headers of an `extern` with `#include` as `v2 build` read them (16.11, 23.6).
pub(crate) fn header(x: &crate::syntax::ast::Extern) -> String {
    let text = STATE.with(|s| s.borrow().artifacts.get(&header_entry(x)).cloned()).unwrap_or_default();
    String::from_utf8(text).unwrap_or_default()
}

/// What `v2 build` compiled (`name`, as `unit_entry` or `go`), put where it can be used: a
/// library in a memfd, which stays open for the run, and a program where a run keeps the
/// programs it builds (the build cache, by the sha256 of its bytes: a temp folder may forbid
/// running programs), each in a file of the run folder when that can't be. `Err` is why not.
pub(crate) fn artifact(name: &str, library: bool) -> Exec<PathBuf> {
    use std::io::Write;
    use std::os::fd::IntoRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(p) = STATE.with(|s| s.borrow().placed.get(name).cloned()) {
        return Ok(p);
    }
    let Some(bytes) = STATE.with(|s| s.borrow_mut().artifacts.remove(name)) else {
        return Err(flow("BuildError", "v2 build didn't compile this block (a language's settings changed after the build?): build the program again"));
    };
    let kept = if library {
        in_memory(c"v2-block", &bytes).map(|(f, path)| {
            let _ = f.into_raw_fd();
            path
        })
    } else {
        super::cache::root().and_then(|root| cached_program(&root, &bytes))
    };
    let path = match kept {
        Some(p) => p,
        None => {
            // (A copy of the program (5.15) has the same folder.)
            let p = crate::config::rundir::run_dir().map_err(|m| flow("IOError", m))?.join(format!("{}-{}", name.replace('/', "-"), std::process::id()));
            let written = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o700).open(&p).and_then(|mut f| f.write_all(&bytes));
            written.map_err(|e| flow("IOError", format!("cannot write {}: {}", p.display(), crate::syntax::span::os_message(&e))))?;
            p
        }
    };
    STATE.with(|s| s.borrow_mut().placed.insert(name.to_string(), path.clone()));
    Ok(path)
}

/// Where a compiled block's library looks for those that it links (15.7): in a built program the folder that
/// `beside_libraries` puts beside it, then the .v2 file's.
pub(crate) fn run_path(dir: &str) -> String {
    format!("$ORIGIN/beside:{dir}")
}

/// `lib` by a link that stands beside one to `dir`, where that has libraries: `run_path` finds those that `lib` links
/// there, and they find by their own place what stands beside them. `file`: the .v2 file, whose folder `dir` is.
pub(crate) fn beside_libraries(lib: PathBuf, dir: &std::path::Path, file: FileId) -> PathBuf {
    use std::os::unix::fs::symlink;
    let any = std::fs::read_dir(dir).is_ok_and(|all| all.flatten().any(|e| super::trial::is_library(&e.path())));
    // A trial run finds them in the folder of the sources, and packs them from there.
    if !any || super::packed::on_trial() {
        return lib;
    }
    let Ok(run) = crate::config::rundir::run_dir() else { return lib };
    let to = run.join(format!("libraries-{}{}", file.0, lib.display().to_string().replace('/', "-")));
    // Copies of the program (5.15) have the same folder: what another one made serves this one too, as the name says all that is
    // in it, and /proc/self is the process that asks.
    let there = |made: std::io::Result<()>| made.or_else(|e| if e.kind() == std::io::ErrorKind::AlreadyExists { Ok(()) } else { Err(e) });
    let made = there(std::fs::create_dir(&to)).and_then(|()| there(symlink(dir, to.join("beside")))).and_then(|()| there(symlink(&lib, to.join("block"))));
    made.map_or(lib, |()| to.join("block"))
}

// -- the run -----------------------------------------------------------------------------------------

/// `bytes` in a memfd, and the path a library in it loads from; `None` when that can't be. Once loaded it stays open
/// for the run (`into_raw_fd`): dlopen knows a library by its path, so one in a memfd that got this number again would be
/// taken for this one.
fn in_memory(name: &std::ffi::CStr, bytes: &[u8]) -> Option<(std::fs::File, PathBuf)> {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    let mut f = crate::sys::memory_file(name).ok()?;
    f.write_all(bytes).ok()?;
    let path = format!("/proc/self/fd/{}", f.as_raw_fd()).into();
    Some((f, path))
}

/// The shared object in memory, loaded: from a memfd, else from a file in the run
/// folder.
fn load(so: &[u8]) -> Result<&'static crate::ffi::lib::LoadedLib, String> {
    use std::os::fd::IntoRawFd;
    if let Some((f, path)) = in_memory(c"v2-program", so) {
        if let Ok(lib) = crate::ffi::lib::load_path(&path) {
            let _ = f.into_raw_fd();
            return Ok(lib);
        }
    }
    let path = crate::config::rundir::run_dir()?.join("program.so");
    std::fs::write(&path, so).map_err(|e| format!("cannot write {}: {}", path.display(), crate::syntax::span::os_message(&e)))?;
    crate::ffi::lib::load_path(&path).map_err(|why| format!("cannot load the program's code: {why}"))
}

/// The interpreter of a carried program: its files added in the build's order, so
/// their ids, the blocks' unit ids and every span are the build's, read by the run's own lexer
/// and parser. It never runs V2 code: each file's scope is there for its blocks alone.
fn host(sources: Vec<(PathBuf, Rc<str>, &str)>, entry: &std::path::Path, cfg: Rc<crate::config::Config>) -> (Interp, Sites) {
    let mut sm = SourceMap::new();
    for (path, display, text) in sources {
        sm.add(path, display, text);
    }
    let registry = crate::engines::registry::Registry::real(cfg, crate::engines::resolve::CacheMode::ReadWrite);
    let mut it = Interp::new(sm, HashMap::new(), crate::interp_stack_bytes(), registry);
    it.carried = true;
    // The compiled code writes what it holds before each call here, so nothing is held here.
    it.out.unbuffered();
    let mut sites = Sites::default();
    for id in 0..it.sm.files().len() as u32 {
        let file = FileId(id);
        let Ok(program) = crate::runtime::module::parse(&it.sm, file) else { continue };
        let frame = crate::runtime::env::new_frame(&crate::syntax::resolve::module_layout(&program), None);
        let scope = crate::engines::imports::FileScope::new(&program, frame, it.sm.file(file).path == entry);
        for b in &scope.bodies {
            sites.blocks.insert((id, b.unit_id.offset), b.clone());
        }
        let decls = &mut sites.decls;
        let mut each = |s: &crate::syntax::ast::Stmt| {
            use crate::syntax::ast::StmtKind;
            match &s.kind {
                StmtKind::EngineImport(imp) => {
                    decls.insert((id, imp.span.lo), Decl::Import(imp.clone()));
                }
                StmtKind::Extern(x) => {
                    decls.insert((id, s.span.lo), Decl::Extern(x.clone()));
                }
                StmtKind::Lang { name, entries } => {
                    let values: Option<Vec<(Rc<str>, Value)>> = entries.iter().map(|(k, e)| Some((k.text.clone(), literal(e)?))).collect();
                    if let Some(entries) = values {
                        decls.insert((id, s.span.lo), Decl::Lang { tag: name.text.clone(), entries, at: s.span });
                    }
                }
                _ => {}
            }
        };
        crate::syntax::ast::walk_stmts(&program, &mut each, &mut |_| {});
        it.files.insert(file, scope);
    }
    (it, sites)
}

/// What `compile_blocks` makes: the payload's entries, and (tag, language) of what needs a program.
#[derive(Default)]
pub(crate) struct Compiled {
    pub entries: Vec<(String, Vec<u8>)>,
    pub needs: Vec<(String, String)>,
    /// Whether the program loads libraries, by `extern` or with a compiled block: the project's own among them, maybe.
    pub loads: bool,
}

/// `v2 build`'s part of a program that carries the runtime (23.6): each compiled block and each
/// block of a `build:` language (`build:` beside `run:` too) of its files compiled as a run
/// compiles one it reaches (the build cache, 15.6), and the headers of each `extern` with
/// `#include` read, as the payload's entries; else the exit code, after the first that fails,
/// its error printed as the run prints it. A language whose toolchain isn't found is no failure:
/// `lang/<id>` says so, and the program raises the run's `LangNotFoundError` where it reaches one
/// of its blocks, and `has_lang` is false for it (an empty `lang/<id>`: built, `has_lang` true).
/// `path` is the script as `v2 build` was given it, for 23.1's message. With them, the languages
/// that aren't compiled, by each tag the files name one with: what the program runs them on must be
/// on its machine, or packed (23.7).
pub(crate) fn compile_blocks(sm: &SourceMap, entry: &std::path::Path, cfg: Rc<crate::config::Config>, path: &str) -> Result<Compiled, i32> {
    use crate::engines::spec::{built_view, custom_spec, CustomKind, EngineKind};
    let sources = sm.files().iter().map(|f| (f.path.clone(), f.display.clone(), &*f.text)).collect();
    let (mut it, sites) = host(sources, entry, cfg);
    // This one compiles.
    it.carried = false;
    it.compiled.moves = true;
    // The languages `lang` statements declare, declared first; one the run refuses is left for
    // the run to refuse when the statement runs. Two for one tag are left so too, unless one of
    // them has `build:`: which one the program reaches decides how its blocks compile (23.1).
    let mut decls: Vec<_> = sites.decls.into_iter().collect();
    decls.sort_by_key(|(k, _)| *k);
    let mut loads = decls.iter().any(|(_, d)| matches!(d, Decl::Extern(_)));
    let mut out = Vec::new();
    let failed = |it: &Interp, f: Flow| match f {
        Flow::Error(e) => {
            stderr!("{}", crate::runtime::error::render_error(&it.sm, &e));
            if &*e.kind == "LangNotFoundError" { 3 } else { 1 }
        }
        _ => 1,
    };
    let mut declared: HashMap<Rc<str>, bool> = HashMap::new();
    let mut tags: Vec<Rc<str>> = Vec::new();
    for (_, d) in decls {
        match d {
            Decl::Import(imp) => {
                if let crate::syntax::ast::Selector::Module { lang, .. } = &imp.selector {
                    tags.push(lang.text.clone());
                }
            }
            Decl::Lang { tag, entries, at } => {
                let build = entries.iter().any(|(k, _)| &**k == "build");
                if let Some(before) = declared.insert(tag.clone(), build) {
                    if before || build {
                        let f = it.sm.file(at.file);
                        stderrln!("{}:{}:{}: v2 build can't build a second lang statement for '{tag}', a build: language: run the script with v2 {}", f.display, at.line, at.col, shown_path(path));
                        return Err(1);
                    }
                }
                let values = entries.iter().map(|(k, v)| (&**k, v.clone())).collect();
                let _ = crate::runtime::builtins::declare_lang(&mut it, &tag, values, at);
            }
            // The headers an `extern` reads, read now: the C compiler reads them (16.11).
            Decl::Extern(x) if !x.preproc.is_empty() => match it.header_text(&x) {
                Ok(text) => out.push((header_entry(&x), text.into_bytes())),
                Err(f) => return Err(failed(&it, f)),
            },
            _ => {}
        }
    }
    let mut blocks: Vec<Rc<EngineBlock>> = sites.blocks.into_values().collect();
    blocks.sort_by_key(|b| (b.unit_id.file.0, b.unit_id.offset));
    for b in blocks {
        // `@import { mean } from py.statistics` in it starts that language, whatever its own.
        tags.extend(b.directives.imports.iter().filter_map(|i| match &i.selector {
            crate::syntax::ast::Selector::Module { lang, .. } => Some(lang.text.clone()),
            _ => None,
        }));
        let Some(spec) = it.registry.canonical(&b.tag.text).cloned() else { continue };
        let lang = format!("lang/{}", spec.id);
        if out.iter().any(|(n, data): &(String, Vec<u8>)| *n == lang && !data.is_empty()) {
            continue;
        }
        let at = b.tag.span;
        let built: Exec<Option<(String, PathBuf)>> = if spec.kind == EngineKind::Compiled {
            loads |= b.directives.exports.is_some();
            let tag = super::compiled_tag(&spec.id);
            if tag == "go" && b.directives.exports.is_some() {
                // The run's Go library: one, from every Go block with `@export` (15.4).
                it.go_group(&b).and_then(|g| it.go_unit(&g, &b)).map(|(_, art)| (!out.iter().any(|(n, _)| n == "go")).then(|| ("go".to_string(), art.path.clone())))
            } else {
                it.artifact(&b, tag, &Interp::import_names(&b)).map(|art| Some((unit_entry(b.unit_id), art.path.clone())))
            }
        } else {
            let view = match spec.custom.as_ref().map(|c| (c.kind, c)) {
                Some((CustomKind::Build, _)) => Some(spec.clone()),
                Some((CustomKind::Run, c)) => match built_view(c) {
                    Some(Ok(v)) => Some(Rc::new(custom_spec(&spec.id, v))),
                    // Its `build:` paths: an error of the configuration (18.5).
                    Some(Err(text)) => {
                        stderrln!("{text}");
                        return Err(2);
                    }
                    None => None,
                },
                _ => None,
            };
            match view {
                Some(view) => match it.registry.resolve_custom(&view) {
                    Ok(engine) => it.built_custom(&b, &engine).map(|p| Some((unit_entry(b.unit_id), p))),
                    Err(nf) => it.fail_at("LangNotFoundError", nf.message, at),
                },
                None => {
                    tags.push(b.tag.text.clone());
                    continue;
                }
            }
        };
        match built {
            Ok(Some((name, path))) => match std::fs::read(&path) {
                Ok(bytes) => out.push((name, bytes)),
                Err(e) => {
                    stderrln!("v2: cannot read {}: {}", shown_path(&path.display().to_string()), crate::syntax::span::os_message(&e));
                    return Err(1);
                }
            },
            Ok(None) => {}
            Err(Flow::Error(e)) if &*e.kind == "LangNotFoundError" => {
                let fields = [Some(&*e.message), e.hint.get().map(|t| &**t), e.detail.get().map(|t| &**t)].map(Option::unwrap_or_default);
                out.retain(|(n, _)| *n != lang);
                out.push((lang, fields.join("\0").into_bytes()));
                continue;
            }
            Err(f) => return Err(failed(&it, f)),
        }
        if !out.iter().any(|(n, _)| *n == lang) {
            out.push((lang, Vec::new()));
        }
    }
    let needs = tags.iter().filter_map(|t| {
        let spec = it.registry.canonical(t)?;
        Some((t.to_string(), spec.session_of.as_ref().unwrap_or(&spec.id).to_string()))
    });
    Ok(Compiled { needs: needs.collect(), entries: out, loads })
}

/// Whether `v2 build` built the blocks of language `id` (23.6): `None` when the program has
/// none, else whether its toolchain was found.
pub(crate) fn lang_built(id: &str) -> Option<bool> {
    STATE.with(|s| s.borrow().artifacts.get(&format!("lang/{id}")).map(Vec::is_empty))
}

/// The `LangNotFoundError` the build got for language `id`, to raise where a block of it is
/// reached, as the run raises it there.
pub(crate) fn lang_missing(id: &str) -> Option<Flow> {
    let data = STATE.with(|s| s.borrow().artifacts.get(&format!("lang/{id}")).cloned()).filter(|d| !d.is_empty())?;
    let text = String::from_utf8_lossy(&data).into_owned();
    let mut fields = text.split('\0');
    let e = ErrorValue::new("LangNotFoundError", fields.next().unwrap_or_default());
    for (cell, t) in [(&e.hint, fields.next()), (&e.detail, fields.next())] {
        if let Some(t) = t.filter(|t| !t.is_empty()) {
            let _ = cell.set(t.into());
        }
    }
    Some(Flow::Error(Rc::new(e)))
}

/// The blocks and the `import … from`, `extern` and `lang` statements of a carried program's
/// sources, by (file, offset), as the compiled code names them.
#[derive(Default)]
pub(crate) struct Sites {
    blocks: HashMap<(u32, u32), Rc<EngineBlock>>,
    decls: HashMap<(u32, u32), Decl>,
}

/// A program `v2 build` made, run: the exit code (6.5).
pub fn run(found: Found) -> i32 {
    let damaged = |why: &str| {
        stderrln!("v2: this program can't start: {}", shown_path(why));
        1
    };
    const CHANGED: &str = "its file was cut short or changed: copy or build it again";
    let Some((offset, len, sum_then, _)) = found.at else { return damaged(CHANGED) };
    let mut payload = vec![0u8; len as usize];
    if let Err(e) = found.file.read_exact_at(&mut payload, offset) {
        return damaged(&format!("cannot read it: {}", crate::syntax::span::os_message(&e)));
    }
    if sum(&payload) != sum_then {
        return damaged(CHANGED);
    }
    let Some(entries) = unpack(&payload) else { return damaged("what v2 build added to it is damaged") };
    // The script's folder: where the program is, and `v2.toml` is read from there. A trial run is
    // the script's own, and a packed program's is the copy it carries (23.7).
    let mut dir = folder();
    let mut trial = None;
    for (name, data) in &entries {
        if *name == "trial" {
            dir = PathBuf::from(String::from_utf8_lossy(data).as_ref());
            trial = CString::new(*data).ok();
            super::packed::is_trial();
        } else if *name == "packed" {
            dir = match super::packed::open(data, &found.file, offset) {
                Ok(dir) => dir,
                Err(why) => return damaged(&why),
            };
        }
    }
    drop(found);
    let cfg = match crate::load_config(&dir) {
        Ok(cfg) => Rc::new(cfg),
        Err(code) => return code,
    };
    let mut sources = Vec::new();
    let mut artifacts = HashMap::new();
    let (mut so, mut entry) = (None, PathBuf::new());
    let placed = |rel: &[u8]| crate::syntax::span::absolute_clean(&dir.join(String::from_utf8_lossy(rel).as_ref()));
    for (name, data) in entries {
        if name == "prog.so" {
            so = Some(data);
        } else if name == "entry" {
            entry = placed(data);
        } else if name.starts_with("src/") {
            let mut parts = data.splitn(3, |&b| b == 0);
            let (rel, display, text) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
            sources.push((placed(rel), Rc::from(String::from_utf8_lossy(display).as_ref()), std::str::from_utf8(text).unwrap_or_default()));
        } else if ["unit/", "extern/", "lang/"].iter().any(|p| name.starts_with(p)) || name == "go" {
            artifacts.insert(name.to_string(), data.to_vec());
        }
    }
    let Some(so) = so else { return damaged("what v2 build added to it is damaged") };
    let (mut it, sites) = host(sources, &entry, cfg);
    let lib = match load(so) {
        Ok(lib) => lib,
        Err(why) => return damaged(&why),
    };
    let (Some(entry), Some(held), Some(fork)) = (lib.symbol("v2_carried"), lib.symbol("v2_carried_held"), lib.symbol("v2_carried_fork")) else {
        return damaged("its code has no entry");
    };
    // SAFETY: the functions `v2rt/host.c` defines, the entry of the type `v2host.h` gives it.
    let entry = unsafe {
        let _ = HOOKS.set(Hooks { held: std::mem::transmute::<*mut c_void, unsafe extern "C" fn()>(held), fork: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(c_int)>(fork) });
        std::mem::transmute::<*mut c_void, Entry>(entry)
    };
    drop(payload);
    let (last_byte, last_err_byte) = crate::runtime::builtins::last_bytes();
    let api = V2Host {
        block_begin: host_block_begin,
        block: host_block,
        block_failed: host_block_failed,
        import: host_import,
        follow: host_follow,
        call: host_call,
        plain: host_plain,
        get: host_get,
        set: host_set,
        len: host_len,
        str: host_str,
        to_data: host_to_data,
        iter: host_iter,
        next: host_next,
        eq: host_eq,
        release: host_release,
        stop: host_stop,
        flush_native: host_flush_native,
        interrupted: crate::sys::INTERRUPTED.as_ptr() as *const u8,
        stopped: host_stopped,
        echo: host_echo,
        last_byte,
        last_err_byte,
        wrote_at: crate::runtime::builtins::wrote_at(),
        dir: trial.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
    };
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.sites = sites;
        s.artifacts = artifacts;
    });
    // Every argument is the program's, as the system gave them.
    let args: Vec<CString> = std::env::args_os().map(|a| CString::new(std::os::unix::ffi::OsStringExt::into_vec(a)).unwrap_or_default()).collect();
    let argv: Vec<*const c_char> = args.iter().map(|a| a.as_ptr()).chain(std::iter::once(std::ptr::null())).collect();
    HOST.set(&mut it);
    let prog: *mut V2Prog = STATE.with(|s| &mut s.borrow_mut().prog as *mut V2Prog);
    let mut early: c_int = 0;
    // SAFETY: the entry fills `*prog` (a thread-local's field, which stays where it is) before
    // it calls anything here, runs the program on this thread, and returns its exit code.
    let code = unsafe { entry(&api, prog, args.len() as c_int, argv.as_ptr(), crate::interp_stack_bytes(), &mut early) };
    HOST.set(std::ptr::null_mut());
    // The compiled code ended its own output and printed its uncaught error; the languages end
    // as at a run's end (8.7).
    // Its end of output reported what it lost, or found stdout's reader gone: the run's end
    // doesn't report again (6.5).
    let lost = (early & 2 != 0).then(String::new);
    let code = crate::runtime::end_run(&mut it, code, early & 1 != 0, lost, early & 4 != 0);
    // What the compiled code still held goes now, while this thread's other state is there to
    // drop it with, and with no call back into code that has ended.
    drop(STATE.take());
    code
}

/// A carried program's interpreter for one file's text, for tests.
#[cfg(test)]
pub(crate) fn test_host(text: &str) -> (Interp, Sites) {
    let cfg = Rc::new(crate::config::Config::default());
    host(vec![(PathBuf::from("/x/main.v2"), "main.v2".into(), text)], std::path::Path::new("/x/main.v2"), cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_payload_is_found_at_the_end_of_a_file_and_nowhere_else() {
        let path = crate::testing::temp("carried").join("program");
        let entries = vec![("prog.so".to_string(), vec![1u8, 2, 3]), ("src/0".to_string(), source_entry("app.v2", "sub/app.v2", "print(1)\n")), ("empty".to_string(), Vec::new())];
        let payload = pack(&entries);
        let runtime = b"the runtime's own bytes".to_vec();
        let mut whole = runtime.clone();
        whole.extend_from_slice(&payload);
        whole.extend_from_slice(&trailer(runtime.len() as u64, &payload, 50));
        std::fs::write(&path, &whole).unwrap();
        let (offset, len, sum_then, max_calls) = locate(&std::fs::File::open(&path).unwrap()).flatten().expect("a trailer");
        assert_eq!((offset, len, sum_then, max_calls), (runtime.len() as u64, payload.len() as u64, sum(&payload), 50));
        assert_ne!(sum(&payload), sum(&payload[1..]));
        // Every bit counts, and two changes don't cancel out.
        let changed = |bits: &[usize]| {
            let mut p = payload.clone();
            bits.iter().for_each(|b| p[b / 8] ^= 1 << (b % 8));
            sum(&p)
        };
        let mut sums: Vec<u64> = (0..payload.len() * 8).map(|b| changed(&[b])).collect();
        sums.extend((0..payload.len() * 8 - 64).map(|b| changed(&[b, b + 64])));
        sums.push(sum(&payload));
        let all = sums.len();
        sums.sort_unstable();
        sums.dedup();
        assert_eq!(sums.len(), all);
        let read = &whole[offset as usize..(offset + len) as usize];
        let got = unpack(read).expect("entries");
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], ("prog.so", &[1u8, 2, 3][..]));
        assert_eq!(got[1].1, b"app.v2\0sub/app.v2\0print(1)\n");
        assert_eq!(got[2], ("empty", &[][..]));
        // No trailer: a plain `v2`, a file shorter than one, and the magic alone.
        for plain in [&runtime[..], &b"short"[..], &[&runtime[..], &MAGIC[..]].concat()[..]] {
            std::fs::write(&path, plain).unwrap();
            assert!(locate(&std::fs::File::open(&path).unwrap()).is_none());
        }
        // A trailer that doesn't account for the file's size is not one: a byte more before it.
        let mut longer = b"x".to_vec();
        longer.extend_from_slice(&whole);
        std::fs::write(&path, &longer).unwrap();
        assert!(locate(&std::fs::File::open(&path).unwrap()).is_none());
        // A file with bytes after its ELF image and no trailer for them is a program cut short
        // or changed, not a plain `v2`: the image alone is plain, one byte less of the whole
        // file isn't, nor is the whole file with a byte of its trailer changed.
        let mut image = vec![0u8; 64 + 2 * 64];
        image[..6].copy_from_slice(b"\x7fELF\x02\x01");
        image[0x28..0x30].copy_from_slice(&64u64.to_le_bytes());
        image[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes());
        image[0x3c..0x3e].copy_from_slice(&2u16.to_le_bytes());
        let mut program = image.clone();
        program.extend_from_slice(&payload);
        program.extend_from_slice(&trailer(image.len() as u64, &payload, 1_000_000));
        let at = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            locate(&std::fs::File::open(&path).unwrap())
        };
        assert_eq!(at(&image), None);
        assert_eq!(at(&program), Some(Some((image.len() as u64, payload.len() as u64, sum(&payload), 1_000_000))));
        assert_eq!(at(&program[..program.len() - 1]), Some(None));
        assert_eq!(at(&program[..image.len() + 1]), Some(None));
        let mut changed = program.clone();
        *changed.last_mut().unwrap() ^= 1;
        assert_eq!(at(&changed), Some(None));
        // A payload cut short has no entries.
        assert!(unpack(&payload[..payload.len() - 1]).is_none());
        assert!(unpack(&payload[..5]).is_none());
    }

    fn round(sm: &SourceMap, v: &Value) -> Value {
        decode(sm, &encode(sm, v))
    }

    fn text(v: &Value) -> String {
        let (mut it, _) = test_host("");
        it.str_of(v, Span { file: FileId(0), lo: 0, hi: 0, line: 1, col: 1 }).unwrap_or_else(|_| "?".into())
    }

    #[test]
    fn values_cross_as_they_are() {
        let sm = SourceMap::new();
        let mut d = DictMap::new();
        d.insert("b".into(), Value::Bytes(Rc::from(&b"\0\xff"[..])));
        d.insert("a".into(), Value::list(vec![Value::Null, Value::Bool(true), Value::Bool(false)]));
        let v = Value::list(vec![Value::Int(i64::MIN), Value::Int(-1), Value::Float(-0.0), Value::Float(f64::INFINITY), Value::str("zażółć\0x"), Value::str(""), Value::dict(d)]);
        assert_eq!(text(&round(&sm, &v)), text(&v));
        assert_eq!(text(&v), "[-9223372036854775808, -1, -0.0, inf, \"zażółć\\u{0}x\", \"\", {\"b\": b\"\\x00\\xff\", \"a\": [null, true, false]}]");
        let Value::Float(nan) = round(&sm, &Value::Float(f64::NAN)) else { panic!("a float") };
        assert!(nan.is_nan());
    }

    #[test]
    fn a_value_that_holds_itself_crosses_as_one_that_holds_itself() {
        let sm = SourceMap::new();
        let list = Value::list(vec![Value::Int(1)]);
        let mut d = DictMap::new();
        d.insert("up".into(), list.clone());
        let Value::List(l) = &list else { unreachable!() };
        l.borrow_mut().push(Value::dict(d));
        let got = round(&sm, &list);
        assert_eq!(text(&got), "[1, {\"up\": [...]}]");
        let Value::List(g) = &got else { panic!("a list") };
        let Value::Dict(inner) = g.borrow()[1].clone() else { panic!("a dict") };
        let Value::List(up) = inner.borrow().get("up").cloned().unwrap() else { panic!("a list") };
        assert!(crate::runtime::value::List::ptr_eq(g, &up), "the copy holds itself, not a second copy");
        // The same list twice, not inside itself, is two copies: values cross by copy.
        let twice = Value::list(vec![Value::list(vec![]), Value::Null]);
        let Value::List(t) = &twice else { unreachable!() };
        let first = t.borrow()[0].clone();
        t.borrow_mut()[1] = first;
        assert_eq!(text(&round(&sm, &twice)), "[[], []]");
        // Unhook the cycles: the test's own values.
        l.borrow_mut().clear();
        g.borrow_mut().clear();
    }

    #[test]
    fn an_error_crosses_with_every_field_and_comes_back_as_itself() {
        let (it, _) = test_host("let x = 1\n  throw error(\"E\", \"m\")\n");
        let sm = &it.sm;
        let mut cause = ErrorValue::new("ForeignError", "inner\nsecond line");
        cause.foreign_type = Some("ZeroDivisionError".into());
        cause.lang = Some("py".into());
        let mut e = ErrorValue::with_data("E".into(), "m".into(), Value::list(vec![Value::Int(7)]));
        e.cause = Value::Error(Rc::new(cause));
        let _ = e.hint.set("do this".into());
        let _ = e.detail.set("  in x:\n".into());
        let _ = e.span.set(sm.span_at(FileId(0), 2, 3).unwrap());
        let _ = e.trace.set(vec![Rc::from("f (main.v2:2)"), Rc::from("main.v2:9")].into());
        let e = Rc::new(e);
        let bytes = encode(sm, &Value::Error(e.clone()));
        // What the compiled code reads of it: the place's shown name, its line's text and the
        // columns before the caret are in the bytes.
        let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
        assert!(has(b"main.v2") && has(b"throw error(\"E\", \"m\")") && has(b"ZeroDivisionError") && has(b"do this"));
        let Value::Error(got) = decode(sm, &bytes) else { panic!("an error") };
        assert_eq!((&*got.kind, &*got.message), ("E", "m"));
        assert_eq!(text(&got.data), "[7]");
        assert_eq!(got.hint.get().map(|h| &**h), Some("do this"));
        assert_eq!(got.detail.get().map(|h| &**h), Some("  in x:\n"));
        let span = got.span.get().expect("a place");
        assert_eq!((span.file, span.line, span.col), (FileId(0), 2, 3));
        assert_eq!(got.trace.get().map(|t| t.to_vec()), e.trace.get().map(|t| t.to_vec()));
        let Value::Error(c) = &got.cause else { panic!("a cause") };
        assert_eq!((c.foreign_type.as_deref(), c.lang.as_deref(), &*c.message), (Some("ZeroDivisionError"), Some("py"), "inner\nsecond line"));
        assert_eq!(crate::runtime::error::render_error(sm, &got), crate::runtime::error::render_error(sm, &e));
        // The id it was kept under is the last thing written: the compiled code sends that back,
        // and it is the same error, not a copy.
        let id = u64::from_le_bytes(bytes[bytes.len() - 8..].try_into().unwrap());
        let mut back = vec![X_HOST];
        back.extend_from_slice(&id.to_le_bytes());
        back.push(0);
        back.extend_from_slice(&[0u8; 17]);
        let Value::Error(same) = decode(sm, &back) else { panic!("an error") };
        assert!(Rc::ptr_eq(&same, &e));
        // Released, the id is free for the next value kept.
        host_release(id);
        assert_eq!(keep(Value::Int(1)), id);
        host_release(id);
    }

    static RELEASED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    unsafe extern "C" fn count_release(id: u64) {
        RELEASED.fetch_add(id, std::sync::atomic::Ordering::SeqCst);
    }

    #[test]
    fn a_v2_function_is_one_function_here_while_it_lives() {
        let sm = SourceMap::new();
        STATE.with(|s| s.borrow_mut().prog.release = Some(count_release));
        // What the compiled code writes for `func add(a, b = 1, ...rest)` at 0x1000.
        let mut b = vec![X_FN];
        b.extend_from_slice(&0x1000u64.to_le_bytes());
        b.push(0);
        let put = |b: &mut Vec<u8>, s: &str| {
            b.extend_from_slice(&(s.len() as u64).to_le_bytes());
            b.extend_from_slice(s.as_bytes());
        };
        put(&mut b, "add");
        b.extend_from_slice(&2u32.to_le_bytes());
        put(&mut b, "a");
        b.push(0);
        put(&mut b, "b");
        b.push(1);
        b.push(1);
        put(&mut b, "rest");
        let released = || RELEASED.load(std::sync::atomic::Ordering::SeqCst);
        let before = released();
        let (first, second) = (decode(&sm, &b), decode(&sm, &b));
        let (Value::Func(f), Value::Func(g)) = (&first, &second) else { panic!("functions") };
        assert!(Func::ptr_eq(f, g), "the same function both times");
        assert_eq!(released() - before, 0x1000, "the second node's reference went back");
        let sig = f.sig().expect("a V2 function's parameters");
        assert_eq!((f.name(), sig.params.len(), sig.params[1], sig.rest), ("add", 2, ("b", true), Some("rest")));
        // It crosses back as the compiled code's own function.
        assert_eq!(encode(&sm, &first), b);
        drop((first, second));
        assert_eq!(released() - before, 0x2000, "and the first one's when the function went");
        assert!(STATE.with(|s| s.borrow().fns.is_empty()));
        STATE.with(|s| s.borrow_mut().prog.release = None);
    }
}
