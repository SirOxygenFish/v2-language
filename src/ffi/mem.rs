//! Values in native memory, through their C type (INTERNALS 16.8): what a struct, a list for a
//! pointer and a typed pointer read and write. `extern` is trusted: an address C gave is read as
//! the declaration says, unchecked.

use std::collections::{HashMap, HashSet};
use std::ffi::{c_void, CStr, CString};
use std::rc::Rc;

use super::types::{CTy, StructDef};
use crate::engines::handles::HandleRef;
use crate::runtime::value::{DictMap, Value};

/// What a call keeps until it returns (16.5, 16.8): the strings and arrays it made, and what to
/// copy back into V2's lists and dicts after it.
#[derive(Default)]
pub(crate) struct Keep {
    pub strings: Vec<CString>,
    buffers: Vec<Vec<u64>>,
    pub writeback: Vec<WriteBack>,
    /// The lists and dicts copied in, by the address of their copy: what a pointer C leaves at
    /// one reads back as (16.8).
    made: HashMap<usize, Made>,
}

/// A list (`count` items of `elem`) or a dict (`count` 1, `elem` its struct) copied in.
struct Made {
    value: Value,
    elem: CTy,
    count: usize,
}

/// A list (`count` items of `elem`) or a dict (one struct) whose C copy is at `ptr`.
pub(crate) struct WriteBack {
    pub ptr: *mut u8,
    pub elem: CTy,
    pub target: Value,
    pub count: usize,
    /// The argument, for messages: `argument 2 ('db', sqlite3**) of 'sqlite3_open'`.
    pub which: String,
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

    /// A NUL-terminated copy of `text`, alive until the call returns.
    pub fn string(&mut self, text: &str) -> Result<*const c_void, String> {
        if let Some(at) = text.find('\0') {
            return Err(format!("string contains a NUL byte at index {}", text[..at].chars().count()));
        }
        let c = CString::new(text).expect("checked for NUL above");
        let p = c.as_ptr().cast::<c_void>();
        self.strings.push(c);
        Ok(p)
    }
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
        CTy::Ptr { to, .. } if knowable(to) => Some(to.clone()),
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
            CTy::Ptr { .. } => pointer_value(p.cast::<usize>().read_unaligned(), ty)?,
            CTy::Struct(def) => read_struct(p, def)?,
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
                    items.push(read(p.add(i * size), t)?);
                }
                Value::list(items)
            }
            CTy::Void | CTy::Opaque(_) | CTy::Func(_) | CTy::Later(_) => return Err(format!("V2 can't read a value of type {}", ty.spelling())),
        })
    }
}

fn read_struct(p: *const u8, def: &StructDef) -> Result<Value, String> {
    let mut map = DictMap::new();
    for f in &def.fields {
        // SAFETY: inside the struct `p` points at.
        let v = read(unsafe { p.add(f.offset) }, &f.ty).map_err(|why| format!("field '{}': {why}", f.name))?;
        map.insert(f.name.clone(), v);
    }
    Ok(Value::dict(map))
}

/// The C range of an integer type, for checks and messages.
fn int_range(size: u8, signed: bool) -> (i128, i128) {
    let bits = 8 * u32::from(size);
    if signed {
        (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
    } else {
        (0, (1i128 << bits) - 1)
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
                let Value::Int(n) = *v else { return Err(format!("expected an int, got {}", v.type_name())) };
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
                    write(p.add(i * size), t, item, keep.as_deref_mut()).map_err(|why| format!("item {i}: {why}"))?;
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
        write(unsafe { p.add(f.offset) }, &f.ty, value, keep.as_deref_mut()).map_err(|why| format!("field '{}': {why}", f.name))?;
    }
    Ok(())
}

/// The address a V2 value gives a pointer of type `ty` (to `to`), in memory or as an argument
/// (16.8): NULL, a native pointer's address, a callback for a function pointer, and with the
/// call's `keep` a copy of a `str`, a list or a dict.
pub(crate) fn pointer_arg(ty: &CTy, to: &CTy, v: &Value, keep: Option<&mut Keep>) -> Result<usize, String> {
    let to = to.get();
    match v {
        Value::Null => Ok(0),
        Value::Handle(h) if h.is_native() => Ok(h.id as usize),
        Value::Func(_) | Value::Handle(_) if matches!(to, CTy::Func(_)) => {
            let CTy::Func(f) = to else { unreachable!("matched above") };
            super::callback::make(v, f).map(|p| p as usize)
        }
        Value::Str(s) if ty.is_text_pointer() => match keep {
            Some(k) => k.string(s).map(|p| p as usize),
            None => Err("V2 can't store a str through a pointer: its copy would outlive the call; store a native pointer".into()),
        },
        Value::List(l) if knowable(to) => {
            let Some(keep) = keep else { return Err("V2 can't store a list through a pointer: its copy would outlive the call".into()) };
            let items: Vec<Value> = l.borrow().clone();
            let size = to.size_align().map_or(0, |(s, _)| s);
            let p = keep.alloc(size * items.len());
            for (i, item) in items.iter().enumerate() {
                // SAFETY: inside the array just allocated.
                write(unsafe { p.add(i * size) }, to, item, Some(keep)).map_err(|why| format!("item {i}: {why}"))?;
            }
            keep.made.insert(p as usize, Made { value: v.clone(), elem: to.clone(), count: items.len() });
            Ok(p as usize)
        }
        Value::Dict(_) if matches!(to, CTy::Struct(_)) => {
            let Some(keep) = keep else { return Err("V2 can't store a dict through a pointer: its copy would outlive the call".into()) };
            let size = to.size_align().map_or(0, |(s, _)| s);
            let p = keep.alloc(size);
            write(p, to, v, Some(keep))?;
            keep.made.insert(p as usize, Made { value: v.clone(), elem: to.clone(), count: 1 });
            Ok(p as usize)
        }
        Value::Str(_) if matches!(to, CTy::Int { size: 1, .. }) => Err("got str — declare the parameter const char* to pass a string".into()),
        other => {
            let mut what = vec!["a native pointer", "null"];
            if knowable(to) && !matches!(to, CTy::Int { size: 1, plain_char: true, .. }) {
                what.push("a list");
                if matches!(to, CTy::Struct(_)) {
                    what.push("a dict");
                }
            } else if matches!(to, CTy::Func(_)) {
                what.push("a function");
            }
            let last = what.pop().expect("two at least");
            Err(format!("expected {} or {last}, got {}", what.join(", "), other.type_name()))
        }
    }
}

/// After the call (16.8): C's values, copied back into the list or dict. `done`: the copies
/// already copied back during this call's write-back.
pub(crate) fn write_back(w: &WriteBack, keep: &Keep, done: &mut HashSet<usize>) -> Result<(), String> {
    copy_back(w.ptr, &w.elem, &w.target, w.count, keep, done)
}

fn copy_back(p: *const u8, elem: &CTy, target: &Value, count: usize, keep: &Keep, done: &mut HashSet<usize>) -> Result<(), String> {
    done.insert(p as usize);
    match target {
        Value::List(l) => {
            let size = elem.size_align().map_or(0, |(s, _)| s);
            for i in 0..count {
                // SAFETY: inside the array the call was given.
                let v = back(unsafe { p.add(i * size) }, elem, keep, done).map_err(|why| format!("item {i}: {why}"))?;
                let mut items = l.borrow_mut();
                if i < items.len() {
                    items[i] = v;
                }
            }
        }
        Value::Dict(d) => {
            let Value::Dict(fresh) = back(p, elem, keep, done)? else { return Ok(()) };
            let fields: Vec<(Rc<str>, Value)> = fresh.borrow().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            let mut map = d.borrow_mut();
            for (k, v) in fields {
                map.insert(k, v);
            }
        }
        _ => {}
    }
    Ok(())
}

/// The value of type `ty` at `p` after the call, as `read` gives it, except that a pointer to a
/// list's or dict's copy is that list or dict, itself copied back unless it points at `const`:
/// never a pointer into memory gone with the call (16.8).
fn back(p: *const u8, ty: &CTy, keep: &Keep, done: &mut HashSet<usize>) -> Result<Value, String> {
    let ty = ty.get();
    match ty {
        CTy::Ptr { konst, .. } => {
            // SAFETY: a pointer in the call's own memory.
            let addr = unsafe { p.cast::<usize>().read_unaligned() };
            let Some(m) = keep.made.get(&addr) else { return read(p, ty) };
            if !*konst && !done.contains(&addr) {
                copy_back(addr as *const u8, &m.elem, &m.value, m.count, keep, done)?;
            }
            Ok(m.value.clone())
        }
        CTy::Struct(def) => {
            let mut map = DictMap::new();
            for f in &def.fields {
                // SAFETY: inside the struct `p` points at.
                let v = back(unsafe { p.add(f.offset) }, &f.ty, keep, done).map_err(|why| format!("field '{}': {why}", f.name))?;
                map.insert(f.name.clone(), v);
            }
            Ok(Value::dict(map))
        }
        CTy::Array(t, n) if !matches!(**t, CTy::Int { plain_char: true, .. }) => {
            let size = t.size_align().map_or(0, |(s, _)| s);
            let mut items = Vec::with_capacity(*n);
            for i in 0..*n {
                // SAFETY: inside the array `p` points at.
                items.push(back(unsafe { p.add(i * size) }, t, keep, done)?);
            }
            Ok(Value::list(items))
        }
        _ => read(p, ty),
    }
}

/// `p.name` on a typed pointer to a struct (16.8).
pub(crate) fn get_field(h: &HandleRef, to: &CTy, name: &str) -> Result<Value, (&'static str, String)> {
    let f = field(h, to, name)?;
    read((h.id as usize + f.0) as *const u8, &f.1).map_err(|why| ("MarshalError", format!("{}.{name}: {why}", h.type_name)))
}

/// `p.name = v` on a typed pointer to a struct.
pub(crate) fn set_field(h: &HandleRef, to: &CTy, name: &str, v: &Value) -> Result<(), (&'static str, String)> {
    let f = field(h, to, name)?;
    write((h.id as usize + f.0) as *mut u8, &f.1, v, None).map_err(|why| ("MarshalError", format!("{}.{name}: {why}", h.type_name)))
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

/// The address of item `k` of a typed pointer.
fn item(h: &HandleRef, to: &CTy, k: &Value) -> Result<usize, (&'static str, String)> {
    let Value::Int(i) = *k else { return Err(("TypeError", format!("a pointer's index must be an int, got {}", k.type_name()))) };
    let size = to.size_align().map_or(0, |(s, _)| s) as i64;
    let offset = i.checked_mul(size).ok_or(("IndexError", format!("index {i} is too far from the pointer")))?;
    Ok((h.id as i64).wrapping_add(offset) as usize)
}

/// `p[i]` on a typed pointer: the item `i` places past what it points at.
pub(crate) fn get_item(h: &HandleRef, to: &CTy, k: &Value) -> Result<Value, (&'static str, String)> {
    let at = item(h, to, k)?;
    read(at as *const u8, to).map_err(|why| ("MarshalError", format!("{}[{}]: {why}", h.type_name, index_text(k))))
}

/// `p[i] = v` on a typed pointer.
pub(crate) fn set_item(h: &HandleRef, to: &CTy, k: &Value, v: &Value) -> Result<(), (&'static str, String)> {
    let at = item(h, to, k)?;
    write(at as *mut u8, to, v, None).map_err(|why| ("MarshalError", format!("{}[{}]: {why}", h.type_name, index_text(k))))
}

fn index_text(k: &Value) -> String {
    match k {
        Value::Int(i) => i.to_string(),
        other => other.type_name().to_string(),
    }
}
