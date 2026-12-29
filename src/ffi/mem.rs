//! Values in native memory, through their C type (INTERNALS 16.8): what a struct, a list for a
//! pointer and a typed pointer read and write. `extern` is trusted: an address C gave is read as
//! the declaration says, unchecked.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::ffi::{c_void, CStr, CString};
use std::rc::Rc;

use indexmap::IndexMap;

use super::types::{CTy, StructDef};
use crate::codec::vep::MAX_DEPTH;
use crate::engines::handles::HandleRef;
use crate::runtime::value::{DictMap, Value};

/// What a call keeps until it returns (16.5, 16.8): the strings and arrays it made, and what to
/// copy back into V2's lists and dicts after it.
#[derive(Default)]
pub(crate) struct Keep {
    pub strings: Vec<Vec<u8>>,
    buffers: Vec<Vec<u64>>,
    /// The copies to copy back, those that a pointer not to `const` leads to, by their address in `made`, outermost
    /// first, each with the index of its argument, for messages (`which_arg`).
    pub writeback: Vec<(usize, usize)>,
    /// The argument being converted.
    pub arg: usize,
    /// The lists and dicts copied in, and inside them the bytes and the texts that a pointer wouldn't give back, by the
    /// address of their copy: what a pointer to one reads back as (16.8). (No hash table: a write past the end of a copy,
    /// which is beside this in memory, could leave one where a search never ends.)
    made: BTreeMap<usize, Made>,
    /// The lists and dicts that are being copied in, by their address, outermost first.
    open: Vec<usize>,
}

/// What C's values gave a list (its first items, `None` for one that C left alone) or a dict (a dict of the fields).
pub(crate) enum Given {
    Items(Vec<Option<Value>>),
    Fields(DictMap),
}

thread_local! {
    /// What C's values gave each list and dict that they went back into, by address, in the order
    /// they did, while a built program's call asks (23.6).
    pub(crate) static WRITTEN: RefCell<Option<IndexMap<usize, Given>>> = const { RefCell::new(None) };
}

/// A list (`count` items of `elem`), a dict (`count` 1, `elem` its struct), or a str or bytes (no items) copied in.
struct Made {
    value: Value,
    elem: CTy,
    count: usize,
    /// The copy's bytes before the call, where only what C changed goes back.
    before: Vec<u8>,
}

impl Keep {
    /// Zeroed memory for `bytes` bytes, aligned for anything V2 lays out (8 bytes), alive until
    /// the call returns.
    pub fn alloc(&mut self, bytes: usize) -> *mut u8 {
        let mut b = vec![0u64; bytes.div_ceil(8).max(1)];
        let p = b.as_mut_ptr().cast::<u8>();
        self.buffers.push(b);
        p
    }

    /// A copy of `value` in memory of its own, for a pointer (16.8): `count` items of `elem`, each written by `write`.
    /// Unless it is to `const`, what C changed goes back after the call. 10.5's limits hold here too.
    fn copy_in(&mut self, value: &Value, elem: &CTy, count: usize, konst: bool, write: impl FnOnce(*mut u8, &mut Keep) -> Result<(), String>) -> Result<usize, String> {
        let (addr, kind, empty) = match value {
            Value::List(l) => (l.addr(), "list", false),
            // (`{}` has every field after the call, not only what C changed.)
            Value::Dict(d) => (d.addr(), "dict", d.borrow().is_empty()),
            _ => unreachable!("only these are copied in"),
        };
        if self.open.contains(&addr) {
            return Err(format!("cannot send a {kind} that contains itself"));
        }
        if self.open.len() >= MAX_DEPTH {
            return Err(format!("{TOO_DEEP} {MAX_DEPTH} levels"));
        }
        let size = elem.size_align().map_or(0, |(size, _)| size) * count;
        let p = self.alloc(size);
        if !konst {
            self.writeback.push((p as usize, self.arg));
        }
        self.open.push(addr);
        write(p, self)?;
        self.open.pop();
        // SAFETY: the memory just made and written.
        let before = if konst || empty { Vec::new() } else { unsafe { std::slice::from_raw_parts(p, size) }.to_vec() };
        self.made.insert(p as usize, Made { value: value.clone(), elem: elem.clone(), count, before });
        Ok(p as usize)
    }
}

impl Keep {
    /// V2's own value for a pointer to `at`, where this call made a copy of it. Unless the pointer is to `const`, a list or
    /// dict is copied back first, and a str or bytes is what C made of it in place.
    fn own(&self, at: usize, konst: bool, done: &mut HashSet<usize>) -> Option<Result<Value, String>> {
        let m = self.made.get(&at)?;
        Some(match &m.value {
            Value::List(_) | Value::Dict(_) if !konst && !done.contains(&at) => copy_back(at, self, done).map(|()| m.value.clone()),
            Value::Str(_) if !konst && m.rewritten(at) => text_at(at as *const u8),
            // SAFETY: the copy, which is one byte longer.
            Value::Bytes(b) if !konst && m.rewritten(at) => Ok(Value::Bytes(unsafe { std::slice::from_raw_parts(at as *const u8, b.len()) }.into())),
            v => Ok(v.clone()),
        })
    }
}

const TOO_DEEP: &str = "value nested deeper than";

/// `why`, with the place it is about before it; a value that is nested too deeply has too many of those.
fn within(place: std::fmt::Arguments<'_>, why: String) -> String {
    if why.starts_with(TOO_DEEP) {
        return why;
    }
    format!("{place}: {why}")
}

/// A NUL-terminated copy of `text`, alive as long as `strings`: until the call returns.
pub(crate) fn c_string(text: &str, strings: &mut Vec<Vec<u8>>) -> Result<*const c_void, String> {
    let c = CString::new(text).map_err(|e| format!("string contains a NUL byte at index {}", text[..e.nul_position()].chars().count()))?;
    strings.push(c.into_bytes_with_nul());
    Ok(strings[strings.len() - 1].as_ptr().cast())
}

/// A copy of `bytes`, alive as long as `strings`, with a NUL after it: C may take it for a text.
pub(crate) fn c_bytes(bytes: &[u8], strings: &mut Vec<Vec<u8>>) -> *const c_void {
    strings.push([bytes, &[0]].concat());
    strings[strings.len() - 1].as_ptr().cast()
}

/// Why `v`, a str or bytes, can't go to a pointer to `to` through which C may write.
pub(crate) fn not_const(v: &Value, to: &CTy) -> Option<String> {
    let (got, constant) = match (v, to) {
        (Value::Str(_) | Value::Bytes(_), CTy::Void) => (v.type_name(), "const void*"),
        (Value::Str(_), CTy::Int { size: 1, .. }) => ("str", "const char*"),
        (Value::Bytes(_), CTy::Int { size: 1, .. }) => ("bytes", "const unsigned char*"),
        _ => return None,
    };
    let other = if matches!(to, CTy::Int { plain_char: false, .. }) { "takes a list" } else { "or frees it takes a native pointer" };
    Some(format!("got {got} — declare it {constant} if the function only reads it; one that writes to it {other}"))
}

/// A type whose values V2 reads and writes: what a typed pointer points at and a list's items
/// can be (16.8). `void`, opaque types and functions aren't.
pub(crate) fn knowable(t: &CTy) -> bool {
    !matches!(t.get(), CTy::Void | CTy::Opaque(_) | CTy::Func(_) | CTy::Later(_))
}

/// The value of a pointer of type `ty` at `addr` (16.8): `null` for NULL, a `str` for text, a V2
/// function for one of its callbacks (16.9), else a native pointer, typed when V2 knows what it
/// points at.
pub(crate) fn pointer_value(addr: usize, ty: &CTy) -> Result<Value, String> {
    if addr == 0 {
        return Ok(Value::Null);
    }
    if ty.is_text_pointer() {
        return text_at(addr as *const u8);
    }
    if let Some(f) = super::callback::function_at(addr).filter(|_| matches!(ty, CTy::Ptr { to, .. } if matches!(**to, CTy::Func(_)))) {
        return Ok(f);
    }
    let pointee = match ty {
        CTy::Ptr { to, .. } if knowable(to) || **to == CTy::Void => Some(to.clone()),
        _ => None,
    };
    Ok(native(addr, ty.spelling().into(), pointee))
}

/// A native pointer, typed when `pointee` says what it points at.
pub(crate) fn native(addr: usize, type_name: Rc<str>, pointee: Option<Rc<CTy>>) -> Value {
    let mut h = HandleRef::native(addr as u64, type_name);
    h.pointee = pointee;
    Value::Handle(Rc::new(h))
}

/// The NUL-terminated text at `p`, copied.
fn text_at(p: *const u8) -> Result<Value, String> {
    // SAFETY: a `char*` C gave, as the declaration says (16.8).
    let bytes = unsafe { CStr::from_ptr(p.cast()) }.to_bytes();
    match std::str::from_utf8(bytes) {
        Ok(s) => Ok(Value::str(s)),
        Err(e) => Err(format!("the text at {p:p} is not valid UTF-8 (at byte {})", e.valid_up_to())),
    }
}

/// The value of type `ty` at `p` (16.8).
pub(crate) fn read(p: *const u8, ty: &CTy) -> Result<Value, String> {
    read_in(p, ty, &mut None)
}

/// `read`; after a call also with its `keep`: a pointer to a list's or dict's copy then gives that
/// list or dict, itself copied back unless it points at `const`, never a pointer into memory that
/// goes with the call (16.8). `done`: the copies already copied back.
fn read_in(p: *const u8, ty: &CTy, call: &mut Option<(&Keep, &mut HashSet<usize>)>) -> Result<Value, String> {
    let ty = ty.get();
    // SAFETY: `p` points at a value of `ty`, as the declaration says (extern is trusted, 16.8).
    unsafe {
        Ok(match ty {
            CTy::Bool => Value::Bool(p.read() != 0),
            CTy::Int { size, signed, .. } => {
                let n: i128 = match (size, signed) {
                    (1, true) => i128::from(p.cast::<i8>().read_unaligned()),
                    (1, false) => i128::from(p.read()),
                    (2, true) => i128::from(p.cast::<i16>().read_unaligned()),
                    (2, false) => i128::from(p.cast::<u16>().read_unaligned()),
                    (4, true) => i128::from(p.cast::<i32>().read_unaligned()),
                    (4, false) => i128::from(p.cast::<u32>().read_unaligned()),
                    (_, true) => i128::from(p.cast::<i64>().read_unaligned()),
                    (_, false) => i128::from(p.cast::<u64>().read_unaligned()),
                };
                Value::Int(i64::try_from(n).map_err(|_| format!("{n} does not fit in a V2 int"))?)
            }
            CTy::F32 => Value::Float(f64::from(p.cast::<f32>().read_unaligned())),
            CTy::F64 => Value::Float(p.cast::<f64>().read_unaligned()),
            CTy::Ptr { konst, .. } => {
                let addr = p.cast::<usize>().read_unaligned();
                match call.as_mut().and_then(|(keep, done)| keep.own(addr, *konst, done)) {
                    Some(own) => own?,
                    None => pointer_value(addr, ty)?,
                }
            }
            CTy::Struct(def) => {
                let mut map = DictMap::new();
                for f in &def.fields {
                    let v = read_in(p.add(f.offset), &f.ty, call).map_err(|why| format!("field '{}': {why}", f.name))?;
                    map.insert(f.name.clone(), v);
                }
                Value::dict(map)
            }
            CTy::Array(t, n) if matches!(**t, CTy::Int { plain_char: true, .. }) => {
                let bytes = std::slice::from_raw_parts(p, *n);
                let end = bytes.iter().position(|b| *b == 0).unwrap_or(*n);
                match std::str::from_utf8(&bytes[..end]) {
                    Ok(s) => Value::str(s),
                    Err(e) => return Err(format!("the text is not valid UTF-8 (at byte {})", e.valid_up_to())),
                }
            }
            CTy::Array(t, n) => {
                let size = t.size_align().map_or(0, |(s, _)| s);
                let mut items = Vec::with_capacity(*n);
                for i in 0..*n {
                    items.push(read_in(p.add(i * size), t, call)?);
                }
                Value::list(items)
            }
            CTy::Void | CTy::Opaque(_) | CTy::Func(_) | CTy::Later(_) => return Err(format!("V2 can't read a value of type {}", ty.spelling())),
        })
    }
}

/// The C range of an integer type, for checks and messages.
pub(crate) fn int_range(size: u8, signed: bool) -> (i128, i128) {
    let bits = 8 * u32::from(size);
    if signed {
        (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
    } else {
        (0, (1i128 << bits) - 1)
    }
}

/// What an integer `ty` gets for `v`: an int, and for a plain `char` also a text of one ASCII character (`","`).
pub(super) fn int_for(v: &Value, ty: &CTy) -> Result<i64, String> {
    let char_too = matches!(ty, CTy::Int { plain_char: true, .. });
    match v {
        Value::Int(n) => Ok(*n),
        Value::Str(s) if char_too && s.len() == 1 => Ok(s.as_bytes()[0].into()),
        _ => Err(format!("expected an int{}, got {}", if char_too { " or a str of one ASCII character" } else { "" }, v.type_name())),
    }
}

/// Write `v` as a `ty` at `p` (16.8). `keep` is the call's when the memory is the call's own (an
/// argument): only then can a `str` or a list go in a pointer, as copies alive until it returns.
pub(crate) fn write(p: *mut u8, ty: &CTy, v: &Value, keep: Option<&mut Keep>) -> Result<(), String> {
    let ty = ty.get();
    // SAFETY: `p` points at room for a `ty`, as the declaration says (extern is trusted, 16.8).
    unsafe {
        match ty {
            CTy::Bool => match v {
                Value::Bool(b) => p.write(u8::from(*b)),
                other => return Err(format!("expected a bool, got {}", other.type_name())),
            },
            CTy::Int { size, signed, .. } => {
                let n = int_for(v, ty)?;
                let (lo, hi) = int_range(*size, *signed);
                if i128::from(n) < lo || i128::from(n) > hi {
                    return Err(format!("{n} does not fit in {} ({lo}..{hi})", ty.spelling()));
                }
                match size {
                    1 => p.write(n as u8),
                    2 => p.cast::<u16>().write_unaligned(n as u16),
                    4 => p.cast::<u32>().write_unaligned(n as u32),
                    _ => p.cast::<u64>().write_unaligned(n as u64),
                }
            }
            CTy::F32 | CTy::F64 => {
                let x = match *v {
                    Value::Float(x) => x,
                    Value::Int(n) => n as f64,
                    _ => return Err(format!("expected a number, got {}", v.type_name())),
                };
                if *ty == CTy::F64 {
                    p.cast::<f64>().write_unaligned(x);
                } else if x.is_finite() && x.abs() > f64::from(f32::MAX) {
                    return Err(format!("{} does not fit in float", crate::runtime::value::float_str(x)));
                } else {
                    p.cast::<f32>().write_unaligned(x as f32);
                }
            }
            CTy::Ptr { to, .. } => {
                let addr = pointer_arg(ty, to, v, keep)?;
                p.cast::<usize>().write_unaligned(addr);
            }
            CTy::Struct(def) => write_struct(p, def, v, keep)?,
            CTy::Array(t, n) if matches!(**t, CTy::Int { plain_char: true, .. }) => {
                let Value::Str(s) = v else { return Err(format!("expected a str, got {}", v.type_name())) };
                let bytes = s.as_bytes();
                if bytes.len() >= *n {
                    return Err(format!("a str of {} bytes doesn't fit in {} (at most {})", bytes.len(), ty.spelling(), n - 1));
                }
                if bytes.contains(&0) {
                    return Err("the str contains a NUL byte".into());
                }
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
                std::ptr::write_bytes(p.add(bytes.len()), 0, n - bytes.len());
            }
            CTy::Array(t, n) => {
                let Value::List(l) = v else { return Err(format!("expected a list of {n}, got {}", v.type_name())) };
                let items: Vec<Value> = l.borrow().clone();
                if items.len() != *n {
                    return Err(format!("expected a list of {n} items, got {}", items.len()));
                }
                let size = t.size_align().map_or(0, |(s, _)| s);
                let mut keep = keep;
                for (i, item) in items.iter().enumerate() {
                    write(p.add(i * size), t, item, keep.as_deref_mut()).map_err(|why| within(format_args!("item {i}"), why))?;
                }
            }
            CTy::Void | CTy::Opaque(_) | CTy::Func(_) | CTy::Later(_) => return Err(format!("V2 can't write a value of type {}", ty.spelling())),
        }
    }
    Ok(())
}

fn write_struct(p: *mut u8, def: &StructDef, v: &Value, keep: Option<&mut Keep>) -> Result<(), String> {
    let Value::Dict(d) = v else { return Err(format!("expected a dict for {}, got {}", def.name, v.type_name())) };
    let entries: Vec<(Rc<str>, Value)> = d.borrow().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    if entries.is_empty() {
        // SAFETY: the struct `p` points at.
        unsafe { std::ptr::write_bytes(p, 0, def.size) };
        return Ok(());
    }
    if let Some(f) = def.fields.iter().find(|f| !entries.iter().any(|(k, _)| *k == f.name)) {
        return Err(format!("the dict has no '{}', a field of {}", f.name, def.name));
    }
    if let Some((k, _)) = entries.iter().find(|(k, _)| !def.fields.iter().any(|f| f.name == *k)) {
        return Err(format!("{} has no field '{k}'", def.name));
    }
    let mut keep = keep;
    for f in &def.fields {
        let value = &entries.iter().find(|(k, _)| *k == f.name).expect("checked above").1;
        // SAFETY: inside the struct `p` points at.
        write(unsafe { p.add(f.offset) }, &f.ty, value, keep.as_deref_mut()).map_err(|why| within(format_args!("field '{}'", f.name), why))?;
    }
    Ok(())
}

/// How `pointer_arg` begins to refuse what it copies for a call, outside one.
pub(crate) const NO_COPY: &str = "V2 can't store";

/// The address a V2 value gives a pointer of type `ty` (to `to`), in memory or as an argument
/// (16.8): NULL, a native pointer's address, a callback for a function pointer, and with the
/// call's `keep` a copy of a `str`, a list or a dict.
pub(crate) fn pointer_arg(ty: &CTy, to: &CTy, v: &Value, keep: Option<&mut Keep>) -> Result<usize, String> {
    let to = to.get();
    let konst = matches!(ty, CTy::Ptr { konst: true, .. });
    match v {
        Value::Null => Ok(0),
        Value::Handle(h) if h.is_native() => Ok(h.id as usize),
        Value::Func(_) | Value::Handle(_) if matches!(to, CTy::Func(_)) => {
            let CTy::Func(f) = to else { unreachable!("matched above") };
            super::callback::make(v, f).map(|p| p as usize)
        }
        Value::Str(_) | Value::Bytes(_) if ty.is_text_pointer() || ty.reads_bytes() => {
            let (p, k) = match (v, keep) {
                (Value::Str(s), Some(k)) => (c_string(s, &mut k.strings)?, k),
                (Value::Bytes(b), Some(k)) => (c_bytes(b, &mut k.strings), k),
                _ => return Err(format!("{NO_COPY} {} through a pointer: its copy would outlive the call; store a native pointer", if let Value::Str(_) = v { "a str" } else { "bytes" })),
            };
            // (Read back as text, a str behind a `const char*` is the same one.)
            if !k.open.is_empty() && !(konst && ty.is_text_pointer() && matches!(v, Value::Str(_))) {
                k.made.insert(p as usize, Made { value: v.clone(), elem: CTy::Void, count: 0, before: Vec::new() });
            }
            Ok(p as usize)
        }
        Value::List(l) if knowable(to) => {
            let Some(keep) = keep else { return Err(format!("{NO_COPY} a list through a pointer: its copy would outlive the call")) };
            let items: Vec<Value> = l.borrow().clone();
            let size = to.size_align().map_or(0, |(s, _)| s);
            keep.copy_in(v, to, items.len(), konst, |p, keep| {
                let mut each = items.iter().enumerate();
                // SAFETY: inside the array just allocated.
                each.try_for_each(|(i, item)| write(unsafe { p.add(i * size) }, to, item, Some(&mut *keep)).map_err(|why| within(format_args!("item {i}"), why)))
            })
        }
        Value::Dict(_) if matches!(to, CTy::Struct(_)) => {
            let Some(keep) = keep else { return Err(format!("{NO_COPY} a dict through a pointer: its copy would outlive the call")) };
            keep.copy_in(v, to, 1, konst, |p, keep| write(p, to, v, Some(keep)))
        }
        // Outside a call it takes none of what it copies for one.
        _ if keep.is_none() && !matches!(to, CTy::Func(_)) => Err(format!("expected a native pointer or null, got {}", v.type_name())),
        Value::Str(_) | Value::Bytes(_) if not_const(v, to).is_some() => Err(not_const(v, to).expect("just asked")),
        other => {
            let mut what = vec!["a native pointer", "null"];
            if ty.is_text_pointer() {
                what.push("a str");
            } else if knowable(to) && !matches!(to, CTy::Int { size: 1, plain_char: true, .. }) {
                what.push("a list");
                if matches!(to, CTy::Struct(_)) {
                    what.push("a dict");
                }
            } else if matches!(to, CTy::Func(_)) {
                what.push("a function");
            }
            let last = what.pop().expect("two at least");
            Err(format!("expected {} or {last}, got {}", what.join(", "), given(other, to)))
        }
    }
}

/// What `v` is, for a pointer to `to` that doesn't take it; for a list or a dict also why not.
pub(crate) fn given(v: &Value, to: &CTy) -> String {
    let why = match (to, v) {
        (CTy::Opaque(_) | CTy::Later(_), Value::Dict(_) | Value::List(_)) => format!(" (V2 can't tell what is in {})", to.spelling()),
        (CTy::Void, Value::List(_)) => " — declare the parameter as a pointer to what the items are, as in unsigned char*".into(),
        _ => String::new(),
    };
    v.type_name().to_string() + &why
}

/// After the call (16.8): what C changed, from the copy at `at`, back into its list or dict. `done`: the
/// copies already copied back during this call's write-back.
pub(crate) fn copy_back(at: usize, keep: &Keep, done: &mut HashSet<usize>) -> Result<(), String> {
    // (It has every copy, but the call may have written over V2's memory: that is told as the C library's own finds are, 16.7.)
    let Some(m) = keep.made.get(&at) else { std::process::abort() };
    done.insert(at);
    let noted = WRITTEN.with_borrow(|w| w.is_some());
    let note = |addr: usize, given: Given| WRITTEN.with_borrow_mut(|w| drop(w.as_mut().map(|w| w.insert(addr, given))));
    match (&m.value, m.elem.get()) {
        (Value::List(l), _) => {
            let size = m.elem.size_align().map_or(0, |(s, _)| s);
            let mut given = Vec::new();
            let r = (0..m.count).try_for_each(|i| {
                let old = l.borrow().get(i).cloned();
                let v = m.changed(at, i * size, &m.elem, old.as_ref(), keep, done).map_err(|why| format!("item {i}: {why}"))?;
                if noted {
                    given.push(v.clone());
                }
                if let (Some(v), Some(item)) = (v, l.borrow_mut().get_mut(i)) {
                    *item = v;
                }
                Ok(())
            });
            note(l.addr(), Given::Items(given));
            r
        }
        (Value::Dict(d), CTy::Struct(def)) => {
            let fields = m.changed_fields(at, 0, def, d, keep, done)?;
            let mut map = d.borrow_mut();
            fields.iter().for_each(|(k, v)| drop(map.insert(k.clone(), v.clone())));
            note(d.addr(), Given::Fields(fields));
            Ok(())
        }
        _ => Ok(()),
    }
}

impl Made {
    /// Whether C changed this str or bytes, whose copy is at `at`, in place.
    fn rewritten(&self, at: usize) -> bool {
        let bytes: &[u8] = match &self.value {
            Value::Str(s) => s.as_bytes(),
            Value::Bytes(b) => b,
            _ => return false,
        };
        // SAFETY: the copy, which is one byte longer.
        bytes != unsafe { std::slice::from_raw_parts(at as *const u8, bytes.len()) }
    }

    /// What goes back from the `ty` that is `offset` bytes into this copy, at `at`, in place of `old`, which V2 has there
    /// by now: `None` where C left it alone, so 0.1 given for a `float` is still 0.1, and what a callback or another copy
    /// of the same list put there stays. An int in the place of a C float is one after the call, whatever C did: `[0]`
    /// for a `double*` never comes back as an int. What a pointer leads to goes back on its own.
    fn changed(&self, at: usize, offset: usize, ty: &CTy, old: Option<&Value>, keep: &Keep, done: &mut HashSet<usize>) -> Result<Option<Value>, String> {
        let ty = ty.get();
        let p = (at + offset) as *const u8;
        let size = ty.size_align().map_or(0, |(size, _)| size);
        // SAFETY: inside the copy, which is as long as `before` (or that is empty: all of it goes back).
        let same = self.before.get(offset..offset + size).is_some_and(|b| b == unsafe { std::slice::from_raw_parts(p, size) });
        // (`{}` has every field after the call.)
        let empty = matches!(old, Some(Value::Dict(d)) if d.borrow().is_empty());
        match (ty, old) {
            (CTy::Struct(def), Some(Value::Dict(d))) if !self.before.is_empty() && !empty => {
                let fields = self.changed_fields(at, offset, def, d, keep, done)?;
                if fields.is_empty() {
                    return Ok(None);
                }
                let mut map = d.borrow().clone();
                fields.iter().for_each(|(k, v)| drop(map.insert(k.clone(), v.clone())));
                return Ok(Some(Value::dict(map)));
            }
            (CTy::Array(t, n), Some(Value::List(l))) if !self.before.is_empty() => {
                let size = t.size_align().map_or(0, |(s, _)| s);
                let mut items: Option<Vec<Value>> = None;
                for i in 0..*n {
                    let old = l.borrow().get(i).cloned();
                    if let Some(v) = self.changed(at, offset + i * size, t, old.as_ref(), keep, done)? {
                        let items = items.get_or_insert_with(|| l.borrow().clone());
                        items.resize(items.len().max(i + 1), Value::Null);
                        items[i] = v;
                    }
                }
                return Ok(items.map(Value::list));
            }
            (CTy::F32 | CTy::F64, Some(Value::Int(n))) if same => return Ok(Some(Value::Float(*n as f64))),
            (CTy::Ptr { konst: false, .. }, _) if same => {
                // SAFETY: a pointer inside the copy.
                let to = unsafe { p.cast::<usize>().read_unaligned() };
                let rewritten = keep.made.get(&to).is_some_and(|m| m.rewritten(to));
                let own = keep.own(to, false, done).transpose()?;
                return Ok(own.filter(|_| rewritten));
            }
            _ => {}
        }
        if same && !empty {
            return Ok(None);
        }
        read_in(p, ty, &mut Some((keep, done))).map(Some)
    }

    /// `changed` for each field of the struct `def` that is `offset` bytes into this copy, V2's dict for it `d`.
    fn changed_fields(&self, at: usize, offset: usize, def: &StructDef, d: &crate::runtime::value::Dict, keep: &Keep, done: &mut HashSet<usize>) -> Result<DictMap, String> {
        let mut fields = DictMap::new();
        for f in &def.fields {
            let old = d.borrow().get(&f.name).cloned();
            if let Some(v) = self.changed(at, offset + f.offset, &f.ty, old.as_ref(), keep, done).map_err(|why| format!("field '{}': {why}", f.name))? {
                fields.insert(f.name.clone(), v);
            }
        }
        Ok(fields)
    }
}

/// `p.name` on a typed pointer to a struct (16.8).
pub(crate) fn get_field(h: &HandleRef, to: &CTy, name: &str) -> Result<Value, (&'static str, String)> {
    let f = field(h, to, name)?;
    read((h.id as usize + f.0) as *const u8, &f.1).map_err(|why| ("ConvertError", format!("{}.{name}: {why}", h.type_name)))
}

/// `p.name = v` on a typed pointer to a struct.
pub(crate) fn set_field(h: &HandleRef, to: &CTy, name: &str, v: &Value) -> Result<(), (&'static str, String)> {
    let f = field(h, to, name)?;
    write((h.id as usize + f.0) as *mut u8, &f.1, v, None).map_err(|why| ("ConvertError", format!("{}.{name}: {why}", h.type_name)))
}

/// A field's offset and type, or the TypeError.
fn field(h: &HandleRef, to: &CTy, name: &str) -> Result<(usize, CTy), (&'static str, String)> {
    let to = to.get();
    let CTy::Struct(def) = to else { return Err(("TypeError", format!("{} points at {}, which has no fields: read it with p[0]", h.type_name, to.spelling()))) };
    match def.fields.iter().find(|f| &*f.name == name) {
        Some(f) => Ok((f.offset, f.ty.clone())),
        None => {
            let names = def.fields.iter().map(|f| &*f.name);
            let msg = format!("{} has no field '{name}'", def.name);
            Err(("TypeError", match crate::runtime::error::did_you_mean(name, names) {
                Some(n) => format!("{msg} — did you mean '{n}'?"),
                None => msg,
            }))
        }
    }
}

/// The address of item `k` of a typed pointer, and `k`.
fn item(h: &HandleRef, to: &CTy, k: &Value) -> Result<(usize, i64), (&'static str, String)> {
    let Value::Int(i) = *k else { return Err(("TypeError", format!("a pointer's index must be an int, got {}", k.type_name()))) };
    let size = to.size_align().map_or(0, |(s, _)| s) as i64;
    let offset = i.checked_mul(size).ok_or(("IndexError", format!("index {i} is too far from the pointer")))?;
    Ok(((h.id as i64).wrapping_add(offset) as usize, i))
}

/// `p[a:b]`: the items from `p[a]` to before `p[b]`, unchecked as `p[i]` is; `bytes` for a pointer to bytes (`is_byte`) or
/// to `void`, else a list.
pub(crate) fn get_items(h: &HandleRef, a: Option<i64>, b: Option<i64>) -> Result<Value, (&'static str, String)> {
    let Some(to) = h.pointee.as_deref().map(CTy::get) else { return Err(("TypeError", format!("cannot slice {}: V2 can't tell what it points at", h.type_name))) };
    let a = a.unwrap_or(0);
    let Some(b) = b.filter(|b| a >= 0 && *b >= 0) else { return Err(("TypeError", "a pointer has no end to count from: give both places from its start, as in p[0:n]".into())) };
    if *to != CTy::Void && !to.is_byte() {
        return (a..b).map(|i| get_item(h, to, &Value::Int(i))).collect::<Result<_, _>>().map(Value::list);
    }
    // SAFETY: the script says how much there is (extern is trusted, 16.8).
    let bytes = if b > a { unsafe { std::slice::from_raw_parts((h.id as usize).wrapping_add(a as usize) as *const u8, (b - a) as usize) } } else { &[] };
    Ok(Value::Bytes(bytes.into()))
}

/// `p[i]` on a typed pointer: the item `i` places past what it points at.
pub(crate) fn get_item(h: &HandleRef, to: &CTy, k: &Value) -> Result<Value, (&'static str, String)> {
    let (at, i) = item(h, to, k)?;
    read(at as *const u8, to).map_err(|why| ("ConvertError", format!("{}[{i}]: {why}", h.type_name)))
}

/// `p[i] = v` on a typed pointer.
pub(crate) fn set_item(h: &HandleRef, to: &CTy, k: &Value, v: &Value) -> Result<(), (&'static str, String)> {
    let (at, i) = item(h, to, k)?;
    write(at as *mut u8, to, v, None).map_err(|why| ("ConvertError", format!("{}[{i}]: {why}", h.type_name)))
}
