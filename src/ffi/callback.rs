//! V2 functions as C function pointers (INTERNALS 16.9): a libffi closure per V2 function and
//! signature, made once and kept for the run, since a library may keep the pointer.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::io::Write;
use std::rc::Rc;

use libffi::low::{closure_alloc, ffi_cif, prep_closure};
use libffi::middle::Cif;

use super::types::{CTy, FnTy};
use crate::runtime::error::{ErrorValue, Flow};
use crate::runtime::value::Value;

/// What a closure calls: the V2 function, its C signature and the `Cif` libffi reads it by.
struct Callback {
    f: Value,
    ty: Rc<FnTy>,
    cif: Cif,
}

/// A closure made for a signature: the signature and the closure's code.
type Made = (Rc<FnTy>, usize);

thread_local! {
    /// The closures made, by the V2 function's address: each signature's and its code. Two
    /// declarations of the same signature share one, so a library sees one pointer per function.
    static MADE: RefCell<HashMap<usize, Vec<Made>>> = RefCell::new(HashMap::new());
    /// The V2 function of each closure's code: what C gives back reads as it (16.9).
    static FUNCS: RefCell<HashMap<usize, Value>> = RefCell::new(HashMap::new());
    /// Some closure was made: native calls then let V2 be called back (16.9).
    static ANY: Cell<bool> = const { Cell::new(false) };
    /// What a callback raised (an error, `exit`), raised once the native call returns.
    static PENDING: RefCell<Option<Flow>> = const { RefCell::new(None) };
}

/// Some callback exists: native calls run in a scope V2 can be called back from.
pub(crate) fn any() -> bool {
    ANY.with(Cell::get)
}

/// The V2 function whose callback is at `addr`, if one is.
pub(crate) fn function_at(addr: usize) -> Option<Value> {
    FUNCS.with(|f| f.borrow().get(&addr).cloned())
}

/// What a callback raised during the native call that just returned.
pub(crate) fn take_pending() -> Option<Flow> {
    PENDING.with(|p| p.borrow_mut().take())
}

fn pend(flow: Flow) {
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        if p.is_none() {
            *p = Some(flow);
        }
    });
}

fn marshal(message: String) -> Flow {
    Flow::Error(Rc::new(ErrorValue::new("MarshalError", message)))
}

/// The C function pointer for `v` with signature `f`: made at the first use, then the same.
pub(crate) fn make(v: &Value, f: &Rc<FnTy>) -> Result<*const c_void, String> {
    let id = match v {
        Value::Func(c) => c.addr(),
        Value::Handle(h) if h.callable && !h.is_native() => Rc::as_ptr(h) as *const () as usize,
        other => return Err(format!("expected a function, null or a native pointer, got {}", other.type_name())),
    };
    let same = |g: &FnTy| g.ret == f.ret && g.variadic == f.variadic && g.params.len() == f.params.len() && g.params.iter().zip(&f.params).all(|(a, b)| a.c == b.c);
    let found = MADE.with(|m| m.borrow().get(&id).and_then(|made| made.iter().find(|(g, _)| same(g)).map(|(_, code)| *code)));
    if let Some(code) = found {
        return Ok(code as *const c_void);
    }
    let cif = Cif::new(f.params.iter().map(|p| super::call::ffi_type_c(&p.c)), super::call::ffi_type_c(&f.ret));
    // Never freed: a library may call the pointer for the rest of the run (16.9).
    let data: &'static Callback = Box::leak(Box::new(Callback { f: v.clone(), ty: f.clone(), cif }));
    let (closure, code) = closure_alloc();
    // SAFETY: the closure, its cif and its data live for the rest of the process.
    unsafe { prep_closure(closure, data.cif.as_raw_ptr(), trampoline, data as *const Callback, code) }
        .map_err(|e| format!("libffi can't make a callback: {e:?}"))?;
    MADE.with(|m| m.borrow_mut().entry(id).or_default().push((f.clone(), code.as_ptr() as usize)));
    FUNCS.with(|m| m.borrow_mut().insert(code.as_ptr() as usize, v.clone()));
    ANY.with(|a| a.set(true));
    Ok(code.as_ptr())
}

/// What C calls. No panic crosses into C: one is resumed once the native call returns.
unsafe extern "C" fn trampoline(_cif: &ffi_cif, result: &mut u64, args: *const *const c_void, data: &Callback) {
    *result = 0;
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(result, args, data)));
    if let Err(payload) = r {
        crate::build::pend_panic(payload);
        *result = 0;
    }
}

fn run(result: &mut u64, args: *const *const c_void, data: &Callback) {
    let Some((it, at)) = crate::build::active() else {
        // Another thread, or no native call running: V2 can't run code there (16.9).
        let _ = writeln!(
            std::io::stderr(),
            "v2: a C library called a V2 callback from another thread, or while V2 wasn't calling it: V2 runs callbacks only on its own thread, during a call into the library; the program stops"
        );
        std::process::abort();
    };
    // After an error, C's later calls get 0 without running V2 (16.9).
    if PENDING.with(|p| p.borrow().is_some()) {
        return;
    }
    let mut values = Vec::with_capacity(data.ty.params.len());
    for (i, p) in data.ty.params.iter().enumerate() {
        // SAFETY: libffi gives one pointer per parameter of the cif.
        let ptr = unsafe { *args.add(i) }.cast::<u8>();
        match super::mem::read(ptr, &p.c) {
            Ok(v) => values.push(v),
            Err(why) => return pend(marshal(format!("a callback's argument {}: {why}", i + 1))),
        }
    }
    // SAFETY: the interpreter that set ACTIVE is inside a native call on this thread and holds no
    // borrow of its state across it (15.9).
    let it: &mut crate::runtime::interp::Interp = unsafe { &mut *it };
    if it.xdepth >= crate::engines::session::MAX_XDEPTH {
        return pend(crate::engines::session::depth_error());
    }
    it.xdepth += 1;
    let r = it.call_value(&data.f, values, Vec::new(), at);
    it.xdepth -= 1;
    // What V2 printed goes out before C goes on, and C's own output is due again (16.7).
    it.out.flush_or_stop();
    super::call::mark_due(None);
    match r {
        Ok(v) => {
            if let Err(why) = give(result, &data.ty.ret, &v) {
                pend(marshal(format!("a callback's result: {why}")));
            }
        }
        Err(flow) => pend(flow),
    }
}

/// The callback's result into libffi's return slot: small integers widened to the full slot.
fn give(result: &mut u64, ty: &CTy, v: &Value) -> Result<(), String> {
    match ty {
        CTy::Void => Ok(()),
        CTy::Bool | CTy::Int { .. } => {
            let mut buf = [0u8; 8];
            super::mem::write(buf.as_mut_ptr(), ty, v, None)?;
            *result = match ty {
                CTy::Int { size: 1, signed: true, .. } => buf[0] as i8 as i64 as u64,
                CTy::Int { size: 2, signed: true, .. } => i16::from_ne_bytes([buf[0], buf[1]]) as i64 as u64,
                CTy::Int { size: 4, signed: true, .. } => i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as i64 as u64,
                _ => u64::from_ne_bytes(buf),
            };
            Ok(())
        }
        _ => super::mem::write((result as *mut u64).cast::<u8>(), ty, v, None),
    }
}
