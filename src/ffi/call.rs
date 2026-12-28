//! The libffi call path (INTERNALS 16.5-16.7).

use std::cell::OnceCell;
use std::ffi::{c_int, c_void, CStr};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use libffi::middle::{arg, Arg, Cif, CodePtr, Ret, Type};

use super::crash::{during, Stage};
use super::lib::LoadedLib;
use super::mem::{c_bytes, c_string, int_range, knowable, not_const, Keep};
use super::types::{CTy, CType, Param, Sig};
use crate::engines::handles::HandleRef;
use crate::runtime::error::{fail, Exec, Flow};
use crate::runtime::value::{Str, Value};

/// A native function: an `extern` declaration bound to its symbol (16.1), or a compiled block's
/// export (15.8).
pub struct NativeFn {
    pub lib: &'static LoadedLib,
    pub sig: Sig,
    code: *mut c_void,
    /// Built at the first call (16.7).
    cif: OnceCell<Cif>,
    /// A compiled block's export: its library's own `free` and `fflush` (15.4, 15.8).
    pub compiled: Option<Compiled>,
    /// A struct, a typed pointer, a callback or `...` in the declaration: the call goes the way
    /// that converts them (16.8-16.10), not the plain one.
    rich: bool,
}

/// What a compiled block's library gives each of its exports (15.8).
#[derive(Clone)]
pub struct Compiled {
    /// The block's engine tag, as messages and `str()` name it: `c`.
    pub tag: &'static str,
    pub free: unsafe extern "C" fn(*mut std::ffi::c_char),
    /// Rust's `__v2_free_bytes(p, size, align)`, for a `Vec` result (15.4).
    pub free_bytes: Option<unsafe extern "C" fn(*mut u8, usize, usize)>,
    pub flush: &'static FlushTarget,
    /// Where the block is, for the frame of an error its code raised (15.4).
    pub origin: Rc<Origin>,
    /// Its unit's token: the host API's, for reverse calls (15.9).
    pub unit: usize,
    /// The body line of the export's definition: where an error with no line of its own (a C++
    /// exception, a panic outside the body) is reported (15.4).
    pub def_line: u32,
}

/// A compiled block's place in its `.v2` file.
pub struct Origin {
    pub file: crate::syntax::span::FileId,
    /// `@rust fast`, as frames name a block (2.5).
    pub desc: Rc<str>,
    /// `.v2` line of body line 1, and the body's lines.
    pub first_line: u32,
    pub line_count: u32,
}

impl std::fmt::Debug for NativeFn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<native {}>", self.sig.name)
    }
}

impl NativeFn {
    pub fn new(lib: &'static LoadedLib, sig: Sig, code: *mut c_void) -> NativeFn {
        let rich = sig.variadic || sig.params.iter().any(rich_param) || rich_result(&sig);
        NativeFn { lib, sig, code, cif: OnceCell::new(), compiled: None, rich }
    }

    /// A compiled block's export: its shim `__v2x_<name>` (15.4, 15.8).
    pub fn compiled(lib: &'static LoadedLib, sig: Sig, code: *mut c_void, compiled: Compiled) -> NativeFn {
        // A rich signature (15.3): a struct, a pointer, a slice.
        let rich = sig.ret_slice || matches!(sig.ret, CType::Ptr | CType::Struct) || sig.params.iter().any(|p| matches!(p.ty, CType::Ptr | CType::Struct));
        NativeFn { lib, sig, code, cif: OnceCell::new(), compiled: Some(compiled), rich }
    }

    /// A struct, a typed pointer, a callback or `...` (16.8-16.10): a call that may make a
    /// callback, wherever its arguments hold one (a struct's field, a list's item).
    pub fn is_rich(&self) -> bool {
        self.rich
    }

    /// `<func cos (extern)>`, `<func hypot3 (c)>` (5.10).
    pub fn label(&self) -> &str {
        self.compiled.as_ref().map_or("extern", |c| c.tag)
    }

    /// The function's address: the same for one library reached through two specs (5.2).
    pub fn address(&self) -> usize {
        self.code as usize
    }
}

/// The C runtime's stdout holds output of an `extern` call that hasn't been flushed (16.7).
static C_RUNTIME_DIRTY: AtomicBool = AtomicBool::new(false);

/// Flush what native code buffered, so its output keeps program order with V2's (DOCS 4.6): run
/// before every write to the host's stdout, before `input()` reads, before a child that inherits
/// stdout starts, and at the end of the run (16.7). Nothing to do, and nothing done, after no
/// native call. An error is stdout's (a reader that went away, a full disk), which the caller
/// treats as its own write's (6.5).
pub fn flush_native() -> std::io::Result<()> {
    flush_libraries(false)
}

/// `flush_native`, for the report of a crash too: Go, which may be ending the process itself, takes no call then.
pub fn flush_libraries(crashed: bool) -> std::io::Result<()> {
    // A library whose own stdout stream failed (a C++ `std::cout` unsynced from C's, Rust's
    // `stdout()`) says so through its `__v2_flush` (15.4).
    let mut failed = false;
    if ANY_DUE.load(Ordering::Acquire) || C_RUNTIME_DIRTY.load(Ordering::Relaxed) {
        note_c_stdout_end();
    }
    if ANY_DUE.swap(false, Ordering::AcqRel) {
        let targets: Vec<&'static FlushTarget> = TARGETS.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for t in targets {
            if t.due.swap(false, Ordering::AcqRel) && !(crashed && t.go) {
                // SAFETY: a loaded library's `__v2_flush`, which is never unloaded.
                failed |= unsafe { (t.flush)() } != 0;
            }
        }
    }
    if C_RUNTIME_DIRTY.swap(false, Ordering::Relaxed) {
        flush_c_runtime()?;
    }
    if failed {
        if crate::engines::process::stdout_gone() {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        }
        return Err(std::io::Error::other("a compiled block's write to stdout failed"));
    }
    Ok(())
}

/// Before a native call (16.7): when it calls into another flush target than the last native
/// call did (another library, or the C runtime for `extern`), what is due goes out first, so
/// two libraries' buffered output keeps program order; a loop that calls one library pays
/// nothing. `true`: a flush is due now.
pub fn switching_to(target: Option<&FlushTarget>) -> bool {
    let me = target.map_or(0, |t| t as *const FlushTarget as usize);
    LAST_TARGET.with(|last| last.replace(me) != me) && (ANY_DUE.load(Ordering::Acquire) || C_RUNTIME_DIRTY.load(Ordering::Relaxed))
}

/// After a reverse call returns into a library (15.9): it is the last target again.
pub fn back_in(target: &FlushTarget) {
    LAST_TARGET.with(|last| last.set(target as *const FlushTarget as usize));
}

/// Native code is about to run (again): the C runtime's stdout, and the compiled library's own
/// `__v2_flush` when there is one, are due before V2's next write (16.7). Atomic stores only:
/// it runs on every native call.
pub fn mark_due(target: Option<&FlushTarget>) {
    C_RUNTIME_DIRTY.store(true, Ordering::Relaxed);
    if let Some(t) = target {
        t.due.store(true, Ordering::Release);
        ANY_DUE.store(true, Ordering::Release);
    }
}

/// A compiled library's `__v2_flush` and whether it is due (16.7's `NATIVE_DIRTY`, one flag per
/// library): atomics, as the interrupt path flushes from another thread.
pub struct FlushTarget {
    /// `int __v2_flush(void)`: non-zero when the library's own stdout stream failed.
    flush: unsafe extern "C" fn() -> i32,
    due: AtomicBool,
    /// Go's has nothing to flush: it says whether the output's reader is gone.
    go: bool,
}

/// Every loaded library's flush target, in load order.
static TARGETS: std::sync::Mutex<Vec<&'static FlushTarget>> = std::sync::Mutex::new(Vec::new());

/// Some target is due: `flush_native` looks at `TARGETS` only then.
static ANY_DUE: AtomicBool = AtomicBool::new(false);

/// A loaded library's flush target, for the rest of the process (libraries are never unloaded).
pub fn flush_target(flush: unsafe extern "C" fn() -> i32, go: bool) -> &'static FlushTarget {
    let t: &'static FlushTarget = Box::leak(Box::new(FlushTarget { flush, due: AtomicBool::new(false), go }));
    TARGETS.lock().unwrap_or_else(|e| e.into_inner()).push(t);
    t
}

thread_local! {
    /// Native calls on this thread, for `flush_due`: the interpreter thread's only.
    static CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// The flush target of the last native call (its address; 0: the C runtime), for
    /// `switching_to`.
    static LAST_TARGET: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Every 256th native call: a program that prints only from native code still finds out that
/// stdout's reader went away, as a `print` would (6.5). Cheap: one fflush per 256 calls.
pub fn flush_due() -> bool {
    CALLS.with(|c| {
        let n = c.get().wrapping_add(1);
        c.set(n);
        n % 256 == 0
    })
}

/// What native code left in C's stdout buffer ends the line V2's next report goes on (2.4): its
/// last byte, read before anything flushes it, from glibc's FILE (`_IO_write_base` and
/// `_IO_write_ptr`, at 32 and 40: its public layout). A library's own stream (Rust's `stdout()`)
/// isn't C's.
fn note_c_stdout_end() {
    // SAFETY: C's stdout is a live FILE; the two pointers bound what it holds.
    unsafe {
        extern "C" {
            #[link_name = "stdout"]
            static C_STDOUT: *mut libc::FILE;
        }
        let f = C_STDOUT as *const u8;
        let (base, ptr) = (*(f.add(32) as *const *const u8), *(f.add(40) as *const *const u8));
        if !base.is_null() && ptr > base {
            crate::runtime::builtins::wrote_stdout(std::slice::from_ref(&*ptr.sub(1)));
        }
    }
}

fn flush_c_runtime() -> std::io::Result<()> {
    extern "C" {
        #[link_name = "stdout"]
        static C_STDOUT: *mut libc::FILE;
    }
    // SAFETY: fflush(NULL) flushes every output stream of the C runtime. Only stdout's error
    // counts (its error flag; glibc drops what it couldn't write), so a library's own file that
    // fails isn't taken for stdout. The flag is cleared once reported.
    unsafe {
        let failed = libc::fflush(std::ptr::null_mut()) != 0;
        let e = std::io::Error::last_os_error();
        // A compiled library's own `__v2_flush` may have met the error first (the same C
        // runtime), leaving fflush(NULL) nothing to write: stdout's error flag says so.
        if libc::ferror(C_STDOUT) != 0 {
            libc::clearerr(C_STDOUT);
            if !failed && crate::engines::process::stdout_gone() {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            return Err(e);
        }
    }
    Ok(())
}

/// One converted argument, kept until the call returns (16.5).
#[derive(Clone, Copy)]
enum Slot {
    /// An integer that fits its type, or a bool: libffi reads as many low bytes as the type has, a
    /// shim all eight.
    I64(i64),
    F32(f32),
    F64(f64),
    Ptr(*const c_void),
    /// A struct by value: the argument is the memory it is in (16.8).
    Mem(*const u8),
}

impl Slot {
    fn arg(&self) -> Arg<'_> {
        match self {
            // SAFETY: the struct's memory lives in the call's `Keep` until the call returns.
            Slot::Mem(p) => arg(unsafe { &**p }),
            Slot::I64(x) => arg(x),
            Slot::F32(x) => arg(x),
            Slot::F64(x) => arg(x),
            Slot::Ptr(x) => arg(x),
        }
    }
}

/// The libffi type of a C type (16.8): a struct's fields in order, an array field as that many
/// items.
pub(crate) fn ffi_type_c(c: &CTy) -> Type {
    match c.get() {
        CTy::Void => Type::void(),
        CTy::Bool => Type::u8(),
        CTy::Int { size, signed, .. } => match (size, signed) {
            (1, true) => Type::i8(),
            (1, false) => Type::u8(),
            (2, true) => Type::i16(),
            (2, false) => Type::u16(),
            (4, true) => Type::i32(),
            (4, false) => Type::u32(),
            (_, true) => Type::i64(),
            (_, false) => Type::u64(),
        },
        CTy::F32 => Type::f32(),
        CTy::F64 => Type::f64(),
        CTy::Struct(def) => Type::structure(
            def.fields
                .iter()
                .flat_map(|f| match &f.ty {
                    CTy::Array(t, n) => std::iter::repeat_n(ffi_type_c(t), *n).collect::<Vec<_>>(),
                    t => vec![ffi_type_c(t)],
                })
                .collect::<Vec<_>>(),
        ),
        CTy::Array(t, n) => Type::structure(std::iter::repeat_n(ffi_type_c(t), *n)),
        CTy::Ptr { .. } | CTy::Opaque(_) | CTy::Func(_) | CTy::Later(_) => Type::pointer(),
    }
}

/// A parameter whose conversion goes beyond 16.5's: a struct by value, a pointer to what V2
/// knows (a list or a dict for it, 16.8), a function pointer (16.9).
fn rich_param(p: &Param) -> bool {
    match &p.c {
        CTy::Struct(_) => true,
        CTy::Ptr { to, .. } => p.ty == CType::Ptr && (knowable(to) || matches!(**to, CTy::Func(_))),
        _ => false,
    }
}

/// A result that is a struct, or a pointer to what V2 knows (a typed pointer, 16.8).
fn rich_result(sig: &Sig) -> bool {
    match &sig.ret_c {
        CTy::Struct(_) => true,
        CTy::Ptr { to, .. } => sig.ret == CType::Ptr && knowable(to),
        _ => false,
    }
}

/// V2 → C for one parameter, or the reason it doesn't fit (16.5).
fn convert(p: &Param, v: &Value, strings: &mut Vec<Vec<u8>>) -> Result<Slot, String> {
    match p.ty {
        CType::Int { size, signed } => {
            let n = match *v {
                Value::Int(n) => n,
                _ => super::mem::int_for(v, p.c.get())?,
            };
            let (lo, hi) = int_range(size, signed);
            if i128::from(n) < lo || i128::from(n) > hi {
                return Err(format!("{n} does not fit in {} ({lo}..{hi})", p.spelling));
            }
            Ok(Slot::I64(n))
        }
        CType::F32 | CType::F64 => {
            let x = match *v {
                Value::Float(x) => x,
                Value::Int(n) => n as f64,
                _ => return Err(format!("expected a number, got {}", v.type_name())),
            };
            if p.ty == CType::F64 {
                return Ok(Slot::F64(x));
            }
            // NaN and the infinities pass; a finite value past float's range doesn't fit.
            if x.is_finite() && x.abs() > f64::from(f32::MAX) {
                return Err(format!("{} does not fit in {}", crate::runtime::value::float_str(x), p.spelling));
            }
            Ok(Slot::F32(x as f32))
        }
        CType::Bool => match *v {
            Value::Bool(b) => Ok(Slot::I64(i64::from(b))),
            _ => Err(format!("expected a bool, got {}", v.type_name())),
        },
        CType::Str | CType::OwnedStr => match v {
            Value::Str(s) => Ok(Slot::Ptr(c_string(s, strings)?)),
            Value::Null if !p.non_null => Ok(Slot::Ptr(std::ptr::null())),
            Value::Null => Err("null is not a string".into()),
            // For C's `const char*`: a `char*` that a function gave, and bytes with a length beside them.
            Value::Handle(h) if h.is_native() && !p.non_null => Ok(Slot::Ptr(h.id as usize as *const c_void)),
            Value::Bytes(b) if !p.non_null => Ok(Slot::Ptr(c_bytes(b, strings))),
            other => Err(format!("expected a str{}, got {}", if p.non_null { "" } else { " or null" }, other.type_name())),
        },
        CType::Ptr => match v {
            Value::Null => Ok(Slot::Ptr(std::ptr::null())),
            Value::Handle(h) if h.is_native() => Ok(Slot::Ptr(h.id as usize as *const c_void)),
            Value::Str(s) if p.c.reads_bytes() => Ok(Slot::Ptr(c_string(s, strings)?)),
            Value::Bytes(b) if p.c.reads_bytes() => Ok(Slot::Ptr(c_bytes(b, strings))),
            other => {
                let to = if let CTy::Ptr { to, .. } = &p.c { to.get() } else { &p.c };
                Err(not_const(other, to).unwrap_or_else(|| format!("expected a native pointer or null, got {}", super::mem::given(other, to))))
            }
        },
        CType::Void => unreachable!("cdecl never gives a void parameter"),
        CType::Struct => unreachable!("a struct goes through convert_rich"),
    }
}

/// V2 → C for a parameter `rich_param` names (16.8, 16.9): a struct copied into the call's
/// memory, a list or a dict copied in for a pointer (and back after the call unless it points at
/// `const`), a V2 function as a callback, or what 16.5 takes for a pointer.
fn convert_rich(p: &Param, v: &Value, keep: &mut Keep) -> Result<Slot, String> {
    match &p.c {
        CTy::Struct(def) => {
            let buf = keep.alloc(def.size);
            super::mem::write(buf, &p.c, v, Some(keep))?;
            Ok(Slot::Mem(buf))
        }
        // A buffer the function may write isn't a str's copy (16.5).
        CTy::Ptr { .. } if p.char_buffer && (matches!(v, Value::Str(_) | Value::Bytes(_)) || p.c.is_text_pointer() && !matches!(v, Value::List(_))) => convert(p, v, &mut keep.strings),
        CTy::Ptr { to, .. } => super::mem::pointer_arg(&p.c, to, v, Some(keep)).map(|addr| Slot::Ptr(addr as *const c_void)),
        _ => convert(p, v, &mut keep.strings),
    }
}

/// An argument past a variadic function's parameters (16.10), by its V2 type: an int as a
/// `long long`, a float as a `double`, a bool as an `int`, a str as a `const char*`, bytes, null
/// and native pointers as pointers.
fn variadic_arg(v: &Value, keep: &mut Keep) -> Result<(Slot, Type), String> {
    Ok(match v {
        Value::Int(n) => (Slot::I64(*n), Type::i64()),
        Value::Float(x) => (Slot::F64(*x), Type::f64()),
        Value::Bool(b) => (Slot::I64(i64::from(*b)), Type::i32()),
        Value::Str(s) => (Slot::Ptr(c_string(s, &mut keep.strings)?), Type::pointer()),
        Value::Bytes(b) => (Slot::Ptr(c_bytes(b, &mut keep.strings)), Type::pointer()),
        Value::Null => (Slot::Ptr(std::ptr::null()), Type::pointer()),
        Value::Handle(h) if h.is_native() => (Slot::Ptr(h.id as usize as *const c_void), Type::pointer()),
        other => return Err(format!("expected an int, a float, a bool, a str, bytes, null or a native pointer, got {} — declare the function in an extern of its own with this parameter written out", other.type_name())),
    })
}

/// `cos() takes 1 argument (2 given)`.
fn arity_message(name: &str, n: usize, given: usize) -> String {
    format!("{name}() takes {n} argument{} ({given} given)", if n == 1 { "" } else { "s" })
}

/// A failed native call: the error, and for an error the library's code raised through its slot,
/// the body line it gave (0: none), for its frame (15.4).
pub type NativeFail = (Flow, Option<u32>);

impl From<Flow> for NativeFail {
    fn from(f: Flow) -> NativeFail {
        (f, None)
    }
}

fn fail_i(kind: &str, message: impl Into<Str>) -> Result<Value, NativeFail> {
    Ok(fail(kind, message)?)
}

/// Arguments a native call keeps on the stack; more go to the heap.
const STACK: usize = 8;

/// Call `f` with V2 values (16.5-16.7). The caller has flushed the host's stdout and entered
/// the depth level; errors are placed at the call site by the caller.
pub fn call_native(f: &NativeFn, args: &[Value], named: bool) -> Result<Value, NativeFail> {
    let sig = &f.sig;
    if named {
        return fail_i("ArityError", format!("{}() takes positional arguments only", sig.name));
    }
    if sig.variadic && args.len() < sig.params.len() {
        let n = sig.params.len();
        return fail_i("ArityError", format!("{}() takes at least {n} argument{} ({} given)", sig.name, if n == 1 { "" } else { "s" }, args.len()));
    }
    if !sig.variadic && args.len() != sig.params.len() {
        return fail_i("ArityError", arity_message(&sig.name, sig.params.len(), args.len()));
    }
    // An engine's handle anywhere in the arguments (11.7).
    if let Some(h) = args.iter().find_map(|v| match v {
        Value::Handle(h) if !h.is_native() => Some(h),
        _ => None,
    }) {
        return fail_i("ConvertError", format!("cannot pass a {} handle ({}) to native code; convert it with to_data(h) first", h.tag, h.type_name));
    }
    if f.rich {
        return call_rich(f, args);
    }
    let mut strings = Vec::new();
    // Up to STACK arguments live on the stack: a call allocates nothing for them (16.7).
    let n = args.len();
    let mut stack_slots = [Slot::I64(0); STACK];
    let mut heap_slots = Vec::new();
    let slots: &mut [Slot] = if n <= STACK {
        &mut stack_slots[..n]
    } else {
        heap_slots.resize(n, Slot::I64(0));
        &mut heap_slots
    };
    for (i, (p, v)) in sig.params.iter().zip(args).enumerate() {
        match convert(p, v, &mut strings) {
            Ok(s) => slots[i] = s,
            Err(why) => return fail_i("ConvertError", format!("{}: {why}", which_arg(sig, i))),
        }
    }
    match &f.compiled {
        Some(c) => call_compiled(f, c, slots),
        None => call_ffi(f, slots),
    }
}

/// One argument or the result of a compiled export's shim: `v2.h`'s `v2_slot` (15.4).
#[repr(C)]
#[derive(Clone, Copy)]
union Word {
    i: i64,
    u: u64,
    d: f64,
    p: *const c_void,
}

fn word(s: &Slot) -> Word {
    match *s {
        Slot::I64(x) => Word { i: x },
        Slot::F32(x) => Word { d: f64::from(x) },
        Slot::F64(x) => Word { d: x },
        Slot::Ptr(p) => Word { p },
        Slot::Mem(p) => Word { p: p.cast() },
    }
}

/// Every compiled export's shim (15.4): `void __v2x_f(const v2_slot*, v2_slot*, char**)`.
type Entry = unsafe extern "C" fn(*const Word, *mut Word, *mut *mut std::ffi::c_char);

/// A compiled export, called directly through its shim's one signature: no libffi (16.7).
fn call_compiled(f: &NativeFn, c: &Compiled, slots: &[Slot]) -> Result<Value, NativeFail> {
    let mut stack = [Word { u: 0 }; STACK];
    let heap: Vec<Word>;
    let words: &[Word] = if slots.len() <= STACK {
        for (w, s) in stack.iter_mut().zip(slots) {
            *w = word(s);
        }
        &stack[..slots.len()]
    } else {
        heap = slots.iter().map(word).collect();
        &heap
    };
    let mut ret = Word { u: 0 };
    let mut err: *mut std::ffi::c_char = std::ptr::null_mut();
    mark_due(Some(c.flush));
    // SAFETY: V2 generated this shim with exactly this signature (15.4), in a library that is
    // never unloaded.
    let entry = unsafe { std::mem::transmute::<*mut c_void, Entry>(f.code) };
    // SAFETY: the arguments live in `words` and the caller's strings until it returns.
    during(Stage::Native, || unsafe { entry(words.as_ptr(), &mut ret, &mut err) });
    if !err.is_null() {
        return Err(error_slot(err, c));
    }
    // SAFETY: the shim wrote the result its type names (15.4).
    Ok(unsafe { word_result(ret, c, &f.sig)? })
}

/// The error a compiled export's shim left in its slot (15.4).
fn error_slot(err: *mut std::ffi::c_char, c: &Compiled) -> NativeFail {
    // SAFETY: a NUL-terminated string the library made (15.4).
    let text = unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned();
    // SAFETY: given back to the library's own `free`, once.
    unsafe { (c.free)(err) };
    slot_error(&text, c.tag)
}

/// The result in a compiled export's slot, but for the ones with room of their own (a struct, a
/// `Vec`). Inline: every plain call ends in it.
///
/// # Safety
/// The shim wrote the field its result type names (15.4).
#[inline(always)]
unsafe fn word_result(ret: Word, c: &Compiled, sig: &Sig) -> Exec<Value> {
    Ok(match sig.ret {
        CType::Void => Value::Null,
        CType::Bool => Value::Bool(ret.i != 0),
        // (Whole: the shim widened it from the type that the compiler has, which a macro can make another than V2 reads.)
        CType::Int { signed, .. } => int_result(ret.u, 8, signed, &sig.name)?,
        CType::F32 | CType::F64 => Value::Float(ret.d),
        CType::Str => str_result(ret.p as *mut c_void, &sig.name)?,
        // Copied, then given back to the library's own `free`, also when it isn't UTF-8; but not a literal or a static
        // buffer, which C functions return as `char*` too.
        CType::OwnedStr => {
            let p = ret.p as *mut c_void;
            let r = str_result(p, &sig.name);
            if !p.is_null() && !in_a_library(p) {
                during(Stage::Frees, || (c.free)(p.cast()));
            }
            r?
        }
        CType::Ptr | CType::Struct => pointer_result(ret.p as usize, sig),
    })
}

/// Whether `p` stands in a loaded library: in its text or data, or in what it has for this thread (`_Thread_local`, as
/// `inet_ntoa`'s buffer).
fn in_a_library(p: *mut c_void) -> bool {
    unsafe extern "C" fn threads_own(info: *mut libc::dl_phdr_info, _: usize, p: *mut c_void) -> c_int {
        // SAFETY: the loader's description of a library, for this call.
        let (info, headers) = unsafe { (&*info, std::slice::from_raw_parts((*info).dlpi_phdr, (*info).dlpi_phnum.into())) };
        let size = headers.iter().find(|h| h.p_type == libc::PT_TLS).map_or(0, |h| h.p_memsz as usize);
        c_int::from(!info.dlpi_tls_data.is_null() && (p as usize).wrapping_sub(info.dlpi_tls_data as usize) < size)
    }
    // SAFETY: `threads_own` is called for each library before this returns, and only compares `p`.
    crate::sys::object_at(p as usize).is_some() || unsafe { libc::dl_iterate_phdr(Some(threads_own), p) } != 0
}

/// An `extern` function, through libffi with the `Cif` its declaration gives (16.7).
fn call_ffi(f: &NativeFn, slots: &[Slot]) -> Result<Value, NativeFail> {
    let sig = &f.sig;
    let cif = f.cif.get_or_init(|| Cif::new(sig.params.iter().map(|p| ffi_type_c(&p.c)), ffi_type_c(&sig.ret_c)));
    let unused = 0u8;
    let n = slots.len();
    let mut stack_args: [Arg<'_>; STACK] = std::array::from_fn(|_| arg(&unused));
    let heap_args: Vec<Arg<'_>>;
    let ffi_args: &[Arg<'_>] = if n <= STACK {
        for (a, s) in stack_args.iter_mut().zip(slots) {
            *a = s.arg();
        }
        &stack_args[..n]
    } else {
        heap_args = slots.iter().map(Slot::arg).collect();
        &heap_args
    };
    mark_due(None);
    let code = CodePtr(f.code);
    // SAFETY: the declaration says how to call the function, and `extern` is trusted (DOCS 16):
    // a wrong declaration is the author's to fix. The arguments live in `slots` and the caller's
    // strings until the call returns.
    Ok(unsafe { plain_result(cif, code, ffi_args, sig)? })
}

/// `argument 2 ('db', sqlite3**) of 'sqlite3_open'`, for messages (16.5).
pub(crate) fn which_arg(sig: &Sig, i: usize) -> String {
    match sig.params.get(i) {
        Some(p) => match &p.name {
            Some(n) => format!("argument {} ('{n}', {}) of '{}'", i + 1, p.spelling, sig.name),
            None => format!("argument {} ({}) of '{}'", i + 1, p.spelling, sig.name),
        },
        None => format!("argument {} (...) of '{}'", i + 1, sig.name),
    }
}

/// An `extern` function with a struct, a typed pointer, a callback or `...` (16.8-16.10): the
/// arguments converted with the call's own memory, the call, then C's values copied back into
/// the lists and dicts passed, before that memory goes.
fn call_rich(f: &NativeFn, args: &[Value]) -> Result<Value, NativeFail> {
    if let Some(c) = &f.compiled {
        return call_compiled_rich(f, c, args);
    }
    let sig = &f.sig;
    let mut keep = Keep::default();
    let mut slots = Vec::with_capacity(args.len());
    let mut extra = Vec::new();
    for (i, v) in args.iter().enumerate() {
        keep.arg = i;
        let slot = match sig.params.get(i) {
            Some(p) if rich_param(p) => convert_rich(p, v, &mut keep),
            Some(p) => convert(p, v, &mut keep.strings),
            None => variadic_arg(v, &mut keep).map(|(slot, t)| {
                extra.push(t);
                slot
            }),
        };
        match slot {
            Ok(s) => slots.push(s),
            Err(why) => return fail_i("ConvertError", format!("{}: {why}", which_arg(sig, i))),
        }
    }
    let owned;
    let cif: &Cif = if sig.variadic {
        let types: Vec<Type> = sig.params.iter().map(|p| ffi_type_c(&p.c)).chain(extra).collect();
        owned = Cif::new_variadic(types, sig.params.len(), ffi_type_c(&sig.ret_c));
        &owned
    } else {
        f.cif.get_or_init(|| Cif::new(sig.params.iter().map(|p| ffi_type_c(&p.c)), ffi_type_c(&sig.ret_c)))
    };
    let ffi_args: Vec<Arg<'_>> = slots.iter().map(Slot::arg).collect();
    let code = CodePtr(f.code);
    mark_due(None);
    // SAFETY: as call_ffi's: the declaration says how to call the function (extern is trusted,
    // DOCS 16); the arguments live in `slots` and `keep` until the call returns.
    let result = unsafe {
        match &sig.ret_c {
            CTy::Struct(def) => {
                let mut buf = vec![0u64; def.size.div_ceil(8).max(1)];
                during(Stage::Native, || cif.call_return_into(code, &ffi_args, Ret::new(&mut buf[..])));
                super::mem::read(buf.as_ptr().cast::<u8>(), &sig.ret_c).map_err(|why| format!("the result of '{}': {why}", sig.name))
            }
            _ => Ok(plain_result(cif, code, &ffi_args, sig)?),
        }
    };
    finish(sig, keep, result)
}

/// The end of a rich call: its result, once C's values are copied back into the lists and dicts
/// passed, before the call's memory goes.
fn finish(sig: &Sig, keep: Keep, result: Result<Value, String>) -> Result<Value, NativeFail> {
    let result = match result {
        Ok(v) => v,
        Err(why) => return fail_i("ConvertError", why),
    };
    let mut done = std::collections::HashSet::new();
    for &(at, i) in &keep.writeback {
        if done.contains(&at) {
            continue;
        }
        if let Err(why) = super::mem::copy_back(at, &keep, &mut done) {
            return fail_i("ConvertError", format!("{}: after the call, {why}", which_arg(sig, i)));
        }
    }
    Ok(result)
}

/// A pointer a function returned (16.8): `null`, a typed pointer to what V2 knows (named by the
/// declared spelling), a V2 function for one of its callbacks, else a native pointer.
fn pointer_result(p: usize, sig: &Sig) -> Value {
    match &sig.ret_c {
        _ if p == 0 => Value::Null,
        CTy::Ptr { to, .. } if knowable(to) || **to == CTy::Void => super::mem::native(p, sig.ret_spelling.clone(), Some(to.clone())),
        CTy::Ptr { to, .. } if matches!(**to, CTy::Func(_)) && super::callback::function_at(p).is_some() => super::callback::function_at(p).expect("checked"),
        _ => Value::Handle(Rc::new(HandleRef::native(p as u64, sig.ret_spelling.clone()))),
    }
}

/// A compiled export with a rich signature (15.3, 16.7): the arguments converted with the call's
/// own memory (a Rust slice as its two words `{data, len}`), a struct's or a `Vec`'s room in the
/// result slot, the shim called, its error slot read, then the result, then the lists and dicts
/// copied back.
fn call_compiled_rich(f: &NativeFn, c: &Compiled, args: &[Value]) -> Result<Value, NativeFail> {
    let sig = &f.sig;
    let mut keep = Keep::default();
    let mut words = Vec::with_capacity(args.len());
    for (i, (p, v)) in sig.params.iter().zip(args).enumerate() {
        keep.arg = i;
        let slot = if p.slice {
            slice_arg(p, v, &mut keep)
        } else if let (true, CType::Ptr, CTy::Ptr { to, .. }) = (p.non_null, p.ty, &p.c) {
            // A Rust reference takes one dict, a callback a function, a C++ reference what a pointer takes; never null (15.3).
            match (to.get(), v) {
                (CTy::Struct(_), Value::Dict(_)) => convert_rich(p, v, &mut keep),
                (CTy::Struct(def), _) if p.decl.is_none() || matches!(v, Value::Null) => Err(format!("expected a dict for {}, got {}", def.name, v.type_name())),
                (CTy::Func(_), Value::Null) => Err("expected a function, got null".into()),
                (_, Value::Null) => Err("a reference can't be null".into()),
                _ => convert_rich(p, v, &mut keep).map_err(|why| match why.strip_prefix("expected a native pointer") {
                    Some(rest) => format!("expected a native pointer{}", rest.replacen(", null", "", 1).replacen(" or null", "", 1)),
                    None => why,
                }),
            }
        } else if matches!(p.ty, CType::Ptr | CType::Struct) {
            convert_rich(p, v, &mut keep)
        } else {
            convert(p, v, &mut keep.strings)
        };
        match slot {
            Ok(s) => words.push(word(&s)),
            Err(why) => return fail_i("ConvertError", format!("{}: {why}", which_arg(sig, i))),
        }
    }
    // A struct result goes into V2's buffer, a `Vec` result's pointer and length into two words.
    let room = match &sig.ret_c {
        _ if sig.ret_slice => Some(keep.alloc(16)),
        CTy::Struct(def) if sig.ret == CType::Struct => Some(keep.alloc(def.size)),
        _ => None,
    };
    let mut ret = Word { p: room.map_or(std::ptr::null(), |p| p.cast_const().cast()) };
    let mut err: *mut std::ffi::c_char = std::ptr::null_mut();
    mark_due(Some(c.flush));
    // SAFETY: as in `call_compiled`.
    let entry = unsafe { std::mem::transmute::<*mut c_void, Entry>(f.code) };
    // SAFETY: the arguments and the result's room live in `words` and `keep` until it returns.
    during(Stage::Native, || unsafe { entry(words.as_ptr(), &mut ret, &mut err) });
    if !err.is_null() {
        return Err(error_slot(err, c));
    }
    // SAFETY: the shim wrote the result its type names (15.4).
    let result = unsafe {
        match (&sig.ret_c, room) {
            (CTy::Ptr { to, konst }, Some(room)) if sig.ret_slice => {
                let words = room.cast::<usize>();
                let (p, n) = (words.read(), words.add(1).read());
                let (size, align) = to.size_align().unwrap_or((0, 1));
                let item = |i: usize| super::mem::read((p as *const u8).add(i * size), to).map_err(|why| format!("the result of '{}': item {i}: {why}", sig.name));
                let read = match n {
                    0 if *konst && to.is_byte() => Ok(Value::Bytes([].into())),
                    _ if *konst && to.is_byte() => Ok(Value::Bytes(std::slice::from_raw_parts(p as *const u8, n).into())),
                    _ => (0..n).map(item).collect::<Result<_, _>>().map(Value::list),
                };
                if let (Some(free), true) = (c.free_bytes, n * size > 0) {
                    free(p as *mut u8, n * size, align);
                }
                read
            }
            (_, Some(room)) => super::mem::read(room, &sig.ret_c).map_err(|why| format!("the result of '{}': {why}", sig.name)),
            _ => Ok(word_result(ret, c, sig)?),
        }
    };
    finish(sig, keep, result)
}

/// A Rust slice or `Vec` (15.4): a list copied into the call's memory (and back after it for
/// `&mut`), passed as two words `{data, len}`.
fn slice_arg(p: &Param, v: &Value, keep: &mut Keep) -> Result<Slot, String> {
    let CTy::Ptr { to, konst } = &p.c else { unreachable!("a slice is a pointer to its items (15.3)") };
    // Go's `[]byte` too, which has no way to say that a function only reads it.
    let bytes = to.is_byte() && (*konst || matches!(&*p.spelling, "[]byte" | "[]uint8"));
    let (data, n) = match v {
        Value::List(l) => {
            // A list of texts (`&[&str]`, `std::vector<std::string>`): never null, nor a pointer or a list of a text's bytes.
            if to.is_text_pointer() && !super::cdecl::vector_type(&p.spelling).ends_with("*>") {
                if let Some((i, item)) = l.borrow().iter().enumerate().find(|(_, item)| !matches!(item, Value::Str(_))) {
                    return Err(format!("item {i}: expected a str, got {}", item.type_name()));
                }
            }
            (super::mem::pointer_arg(&p.c, to, v, Some(keep))?, l.borrow().len())
        }
        Value::Bytes(b) if bytes => (c_bytes(b, &mut keep.strings) as usize, b.len()),
        other => return Err(format!("expected a list{}, got {}", if bytes { " or bytes" } else { "" }, other.type_name())),
    };
    let head = keep.alloc(16).cast::<usize>();
    // SAFETY: two words, just allocated.
    unsafe {
        head.write(data);
        head.add(1).write(n);
    }
    Ok(Slot::Mem(head.cast()))
}

/// A result 16.6 converts, from a call through `cif`.
///
/// # Safety
/// As `Cif::call`: the declaration matches the function.
unsafe fn plain_result(cif: &Cif, code: CodePtr, args: &[Arg<'_>], sig: &Sig) -> Exec<Value> {
    unsafe fn call<R>(cif: &Cif, code: CodePtr, args: &[Arg<'_>]) -> R {
        during(Stage::Native, || cif.call(code, args))
    }
    Ok(match sig.ret {
        CType::Void => {
            call::<()>(cif, code, args);
            Value::Null
        }
        // libffi widens small integer results to a full ffi_arg (16.7).
        CType::Bool => Value::Bool(call::<u64>(cif, code, args) as u8 != 0),
        CType::Int { size, signed } => int_result(call::<u64>(cif, code, args), size, signed, &sig.name)?,
        CType::F32 => Value::Float(f64::from(call::<f32>(cif, code, args))),
        CType::F64 => Value::Float(call::<f64>(cif, code, args)),
        CType::Str | CType::OwnedStr => str_result(call::<*mut c_void>(cif, code, args), &sig.name)?,
        CType::Ptr => pointer_result(call::<*mut c_void>(cif, code, args) as usize, sig),
        CType::Struct => unreachable!("a struct result goes through call_rich"),
    })
}

/// The error slot's `TYPE "\n" LINE "\n" MESSAGE` as a V2 error (15.4): `V2:Kind` names a V2
/// kind; anything else is a ForeignError of the block's language, with its body line (0: none).
fn slot_error(text: &str, lang: &str) -> NativeFail {
    let mut parts = text.splitn(3, '\n');
    let ty = parts.next().unwrap_or_default();
    let line = parts.next().and_then(|l| l.parse().ok()).unwrap_or(0);
    let message = parts.next().unwrap_or_default();
    if let Some(kind) = ty.strip_prefix("V2:") {
        return (crate::runtime::error::flow(kind, message), None);
    }
    let mut e = crate::runtime::error::ErrorValue::new("ForeignError", message);
    e.lang = Some(lang.into());
    e.foreign_type = Some(ty.into());
    (Flow::Error(Rc::new(e)), Some(line))
}

/// An integer result, truncated or sign-extended to its declared size (16.7).
fn int_result(raw: u64, size: u8, signed: bool, name: &str) -> Exec<Value> {
    Ok(Value::Int(match (size, signed) {
        (1, true) => i64::from(raw as u8 as i8),
        (1, false) => i64::from(raw as u8),
        (2, true) => i64::from(raw as u16 as i16),
        (2, false) => i64::from(raw as u16),
        (4, true) => i64::from(raw as u32 as i32),
        (4, false) => i64::from(raw as u32),
        (_, true) => raw as i64,
        (_, false) => match i64::try_from(raw) {
            Ok(n) => n,
            Err(_) => return fail("ConvertError", format!("return value {raw} of '{name}' does not fit in a V2 int — declare the result as a signed 64-bit integer to get it as a negative number")),
        },
    }))
}

/// A returned `const char*`: copied, never freed; NULL is `null` (16.6).
///
/// # Safety
/// `p` is NULL or points at a NUL-terminated string, as the declaration says.
unsafe fn str_result(p: *mut c_void, name: &str) -> Exec<Value> {
    if p.is_null() {
        return Ok(Value::Null);
    }
    let bytes = CStr::from_ptr(p.cast()).to_bytes();
    match std::str::from_utf8(bytes) {
        Ok(s) => Ok(Value::str(s)),
        Err(e) => fail("ConvertError", format!("the string '{name}' returned is not valid UTF-8 (at byte {})", e.valid_up_to())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libffi::middle::{arg, Cif, CodePtr, Type};

    extern "C" fn mixed(a: i64, b: f64, c: i32) -> f64 {
        a as f64 + b + c as f64
    }

    /// The vendored libffi builds and links on this toolchain, and a mixed int/float
    /// signature crosses the platform ABI correctly.
    #[test]
    fn libffi_links_and_calls() {
        let cif = Cif::new([Type::i64(), Type::f64(), Type::i32()], Type::f64());
        let (a, b, c) = (2i64, 0.5f64, 40i32);
        // SAFETY: `cif` has the types of `mixed`, and the arguments are there until it returns.
        let r: f64 = unsafe { cif.call(CodePtr(mixed as *mut _), &[arg(&a), arg(&b), arg(&c)]) };
        assert_eq!(r, 42.5);
    }

    #[test]
    fn integer_results_keep_their_declared_size() {
        // A function returning int -1 leaves garbage above 32 bits in a widened register.
        assert!(matches!(int_result(0xdead_beef_ffff_ffff, 4, true, "f"), Ok(Value::Int(-1))));
        assert!(matches!(int_result(0x1234_00ff, 1, false, "f"), Ok(Value::Int(255))));
        assert!(matches!(int_result(0x1234_8000, 2, true, "f"), Ok(Value::Int(-32768))));
        assert!(matches!(int_result(u64::MAX, 8, true, "f"), Ok(Value::Int(-1))));
        let Err(crate::runtime::error::Flow::Error(e)) = int_result(u64::MAX, 8, false, "f") else { panic!() };
        assert_eq!(&*e.message, "return value 18446744073709551615 of 'f' does not fit in a V2 int — declare the result as a signed 64-bit integer to get it as a negative number");
    }

    #[test]
    fn ranges_and_char_pointers() {
        assert_eq!(int_range(1, false), (0, 255));
        assert_eq!(int_range(4, true), (-2147483648, 2147483647));
        assert_eq!(int_range(8, false), (0, 18446744073709551615));
        let buffers = |decl: &str| super::super::cdecl::parse_extern(decl).unwrap().sigs[0].0.params.iter().map(|p| p.char_buffer).collect::<Vec<_>>();
        assert_eq!(buffers("void f(char* a, unsigned char* b, uint8_t* g);"), [true; 3]);
        assert_eq!(buffers("void f(const char* a, char** b, void* c, int* g);"), [false; 4]);
    }
}
