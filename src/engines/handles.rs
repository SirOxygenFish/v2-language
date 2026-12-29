//! Foreign object handles and V2 callables inside workers (INTERNALS ch. 11): the host side of
//! both, and the operations V2 runs on handles (`op` and `call` frames, 9.5, 11.3, 11.4).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use serde_json::{json, Value as Json};

use crate::engines::vep::{self, Part};
use crate::runtime::error::{fail, Exec};
use crate::runtime::interp::Interp;
use crate::runtime::value::Value;
use crate::syntax::span::Span;

/// A session's queue of handle ids to release, sent before its next frame (9.10, 11.2).
pub type ReleaseQueue = Rc<RefCell<Vec<u64>>>;

/// A V2 reference to an object that lives in a worker (11.2). Each decoded `h` tag is its own
/// `HandleRef`, matching one count on the worker side.
#[derive(Debug)]
pub struct HandleRef {
    pub session: usize,
    /// The owning engine's tag, for messages: `py`.
    pub tag: Rc<str>,
    pub id: u64,
    /// The foreign type, as diagnostics show it: `datetime.date`.
    pub type_name: Rc<str>,
    /// A function, method, class or callable object (the `h` tag's `callable`, 11.1, 11.6).
    pub callable: bool,
    /// `None` for a native pointer: no worker owns it, so dropping it sends nothing (16.6).
    releases: Option<ReleaseQueue>,
    /// A native pointer to a type V2 knows, or to `void`: what it points at, for `p.field`, `p[i]` and `p[a:b]` (16.8).
    pub pointee: Option<Rc<crate::ffi::types::CTy>>,
}

/// The session of native pointers (16.6): no worker has it, so nothing that needs one (ops,
/// releases) is ever sent for them.
pub const NATIVE: usize = usize::MAX;

impl HandleRef {
    /// What every operation on a native pointer raises (16.6), and the hint wherever a message would
    /// otherwise suggest a block or `to_data` for a handle.
    pub fn native_ops(&self) -> &'static str {
        match &*self.type_name {
            "char*" => "a char* is a pointer, not text — declare the function const char* to get a str",
            _ => "native pointers support no operations — pass them to extern functions",
        }
    }

    /// For a value that `to_data` can't make data of (a date, a Decimal), the block that can, as
    /// in `@py(h) { h.isoformat() }` (11.5).
    pub fn plain_way(&self) -> Option<String> {
        let t = &*self.type_name;
        // An int beyond 64 bits (Python's int, a JavaScript bigint): to_data can't take it either.
        match (&*self.tag, t) {
            ("py", "int") => return Some("an int beyond 64 bits isn't V2 data: pass it as text, as in @py(h) { str(h) }".into()),
            ("js" | "ts", "bigint") => return Some("a bigint beyond 64 bits isn't V2 data: pass it as text, as in @js(h) { h.toString() }".into()),
            _ => {}
        }
        let last = t.rsplit('.').next().unwrap_or(t);
        let how = match &*self.tag {
            "py" if matches!(last, "datetime" | "date" | "time" | "Timestamp") => "h.isoformat()",
            "py" if matches!(last, "Decimal" | "UUID" | "Fraction") || t.starts_with("pathlib.") => "str(h)",
            "py" if last == "timedelta" => "h.total_seconds()",
            "js" | "ts" if t == "Date" => "h.toISOString()",
            _ => return None,
        };
        let tag = if &*self.tag == "py" { "py" } else { "js" };
        Some(format!("a {t} isn't data: make plain data of it in a block, as in @{tag}(h) {{ {how} }}"))
    }

    /// An integer too big for V2's 64-bit int: a Python `int` or a JavaScript `bigint` arrives as
    /// a handle only then (9.1).
    pub fn big_int(&self) -> bool {
        matches!(&*self.type_name, "int" | "bigint")
    }

    /// Whether V2's operators do on it what its own language's do (11.7).
    pub fn has_operators(&self) -> bool {
        has_operators(&self.tag)
    }

    pub fn new(session: usize, tag: Rc<str>, id: u64, type_name: Rc<str>, releases: ReleaseQueue) -> HandleRef {
        HandleRef { session, tag, id, type_name, callable: false, releases: Some(releases), pointee: None }
    }

    /// A pointer a native function returned: `id` is its address, `type_name` the declared type
    /// (`sqlite3*`) (16.6).
    pub fn native(address: u64, type_name: Rc<str>) -> HandleRef {
        HandleRef { session: NATIVE, tag: "native".into(), id: address, type_name, callable: false, releases: None, pointee: None }
    }

    /// What a native pointer points at, if that has a value: `void` hasn't.
    fn typed(&self) -> Option<&Rc<crate::ffi::types::CTy>> {
        self.pointee.as_ref().filter(|t| !matches!(***t, crate::ffi::types::CTy::Void))
    }

    pub fn is_native(&self) -> bool {
        self.session == NATIVE
    }

    pub fn with_callable(mut self, callable: bool) -> HandleRef {
        self.callable = callable;
        self
    }

    /// `<py datetime.date>`, as diagnostics show a handle (11.6); a native pointer with its
    /// address, `<native sqlite3* 0x000055d0c3e4f5a0>`, which is also its `str()` (16.6).
    pub fn text(&self) -> String {
        if self.is_native() {
            return format!("<native {} 0x{:016x}>", self.type_name, self.id);
        }
        format!("<{} {}>", self.tag, self.type_name)
    }

    /// Same session and id: the same foreign object (11.6).
    pub fn same(&self, other: &HandleRef) -> bool {
        self.session == other.session && self.id == other.id
    }
}

/// Whether the objects of the language `tag` can have operators of their own, which V2's then use (11.7).
pub fn has_operators(tag: &str) -> bool {
    matches!(tag, "py" | "lua")
}

impl Drop for HandleRef {
    /// Only queues the id: never sends anything, so it is safe anywhere (11.2).
    fn drop(&mut self) {
        if let Some(Ok(mut q)) = self.releases.as_ref().map(|r| r.try_borrow_mut()) {
            q.push(self.id);
        }
    }
}

/// The V2 functions (and other sessions' callable handles) a session holds stubs for (11.8): one
/// id per value, counted per `fn` tag sent, dropped when the worker has released every count.
#[derive(Default)]
pub struct CallableTable {
    next: u64,
    entries: HashMap<u64, (Value, u32)>,
    by_addr: HashMap<usize, u64>,
}

/// The `Rc` address that identifies a `Func` or a callable handle in the table.
fn addr(v: &Value) -> usize {
    match v {
        Value::Func(f) => f.addr(),
        Value::Handle(h) => Rc::as_ptr(h) as *const u8 as usize,
        _ => unreachable!("only functions and callable handles are registered"),
    }
}

impl CallableTable {
    /// The id for `v` (a `Func` or a callable handle); sending the same value again reuses its id
    /// and adds a count.
    pub fn register(&mut self, v: &Value) -> u64 {
        let key = addr(v);
        if let Some(&id) = self.by_addr.get(&key) {
            if let Some(entry) = self.entries.get_mut(&id) {
                entry.1 += 1;
                return id;
            }
        }
        self.next += 1;
        let id = self.next;
        self.entries.insert(id, (v.clone(), 1));
        self.by_addr.insert(key, id);
        id
    }

    /// The value behind a `fn` tag the worker sends back; counts do not change.
    pub fn get(&self, id: u64) -> Option<Value> {
        self.entries.get(&id).map(|(v, _)| v.clone())
    }

    /// One count less per occurrence of each id; an entry goes at 0 (11.8). Unknown ids are
    /// ignored (9.10).
    pub fn release(&mut self, ids: &[u64]) {
        for id in ids {
            let Some(entry) = self.entries.get_mut(id) else { continue };
            entry.1 -= 1;
            if entry.1 == 0 {
                if let Some((v, _)) = self.entries.remove(id) {
                    self.by_addr.remove(&addr(&v));
                }
            }
        }
    }

    #[cfg(test)]
    pub fn count(&self, id: u64) -> u32 {
        self.entries.get(&id).map_or(0, |e| e.1)
    }
}

/// Items asked for per `next` (11.4).
const NEXT_BATCH: u64 = 64;

impl Interp {
    /// One `op` frame on `h` (9.5, 11.3) and the decoded reply; `what` names it in crash and
    /// timeout messages.
    fn handle_op(&mut self, h: &HandleRef, op: &str, members: Vec<(&'static str, Part)>, what: &str, at: Span) -> Exec<Value> {
        let mut frame = vep::frame("op", [("op", json!(op).into()), ("h", json!(h.id).into())]);
        if let Part::Map(all) = &mut frame {
            all.extend(members.into_iter().map(|(k, v)| (k.into(), v)));
        }
        Ok(self.request(h.session, frame, what, at)?.value)
    }

    /// `v` for `h`'s session, or the ConvertError naming `root` (10.5).
    fn encode_for(&mut self, h: &HandleRef, v: &Value, root: &str, at: Span) -> Exec<Part> {
        // A dead session's caps say nothing; its own error comes first (8.2).
        self.check_alive(h.session, at)?;
        self.wire(h.session).encode(v, root).map_err(|f| self.raise(f, at))
    }

    /// A typed native pointer's own operation (16.8), its error raised at `at`.
    pub(crate) fn typed<T>(&mut self, at: Span, op: impl FnOnce() -> Result<T, (&'static str, String)>) -> Exec<T> {
        let r = crate::ffi::crash::through_pointer(self, at, op);
        r.or_else(|(kind, msg)| fail(kind, msg).map_err(|f| self.raise(f, at)))
    }

    /// The TypeError of any operation on a native pointer (16.6).
    fn native_op(&self, h: &HandleRef, at: Span) -> Exec<()> {
        if h.is_native() {
            return self.fail_at("TypeError", h.native_ops(), at);
        }
        Ok(())
    }

    /// `h.name` (11.3).
    pub fn handle_getattr(&mut self, h: &HandleRef, name: &str, at: Span) -> Exec<Value> {
        if let Some(to) = h.typed() {
            return self.typed(at, || crate::ffi::mem::get_field(h, to, name));
        }
        self.native_op(h, at)?;
        let what = format!("reading '{name}' of {}", h.text());
        self.handle_op(h, "getattr", vec![("name", json!(name).into())], &what, at)
    }

    /// `h.name = v` (11.3).
    pub fn handle_setattr(&mut self, h: &HandleRef, name: &str, v: &Value, at: Span) -> Exec<()> {
        if let Some(to) = h.typed() {
            return self.typed(at, || crate::ffi::mem::set_field(h, to, name, v));
        }
        self.native_op(h, at)?;
        let value = self.encode_for(h, v, "value", at)?;
        let what = format!("setting '{name}' of {}", h.text());
        self.handle_op(h, "setattr", vec![("name", json!(name).into()), ("value", value)], &what, at)?;
        Ok(())
    }

    /// `h[k]` (11.3).
    pub fn handle_getitem(&mut self, h: &HandleRef, k: &Value, at: Span) -> Exec<Value> {
        if let Some(to) = h.typed() {
            return self.typed(at, || crate::ffi::mem::get_item(h, to, k));
        }
        self.native_op(h, at)?;
        let key = self.encode_for(h, k, "key", at)?;
        let what = format!("indexing {}", h.text());
        self.handle_op(h, "getitem", vec![("key", key)], &what, at)
    }

    /// `h[k] = v` (11.3).
    pub fn handle_setitem(&mut self, h: &HandleRef, k: &Value, v: &Value, at: Span) -> Exec<()> {
        if let Some(to) = h.typed() {
            return self.typed(at, || crate::ffi::mem::set_item(h, to, k, v));
        }
        self.native_op(h, at)?;
        let key = self.encode_for(h, k, "key", at)?;
        let value = match self.encode_for(h, v, "value", at) {
            Ok(j) => j,
            Err(flow) => {
                self.sessions[h.session].callables.release(&crate::codec::vep::fn_ids(&key));
                return Err(flow);
            }
        };
        let what = format!("setting an item of {}", h.text());
        self.handle_op(h, "setitem", vec![("key", key), ("value", value)], &what, at)?;
        Ok(())
    }

    /// `len(h)` (11.3).
    pub fn handle_len(&mut self, h: &HandleRef, at: Span) -> Exec<i64> {
        self.native_op(h, at)?;
        let what = format!("len() of {}", h.text());
        match self.handle_op(h, "len", Vec::new(), &what, at)? {
            Value::Int(n) => Ok(n),
            other => fail("ProtocolError", format!("language '{}' answered len() with {}", h.tag, other.type_name())),
        }
    }

    /// `str(h)`: the foreign text form (11.3).
    pub fn handle_str(&mut self, h: &HandleRef, at: Span) -> Exec<String> {
        if h.is_native() {
            return Ok(h.text());
        }
        let what = format!("str() of {}", h.text());
        match self.handle_op(h, "str", Vec::new(), &what, at)? {
            Value::Str(s) => Ok(s.to_string()),
            other => fail("ProtocolError", format!("language '{}' answered str() with {}", h.tag, other.type_name())),
        }
    }

    /// `to_data(h)`: the object as plain data, converted inside the worker (11.5).
    pub fn handle_value(&mut self, h: &HandleRef, at: Span) -> Exec<Value> {
        if h.is_native() {
            let msg = format!("to_data() can't convert a native pointer ({}): it isn't data; pass it to extern functions", h.type_name);
            return fail("ConvertError", msg).map_err(|f| self.raise(f, at));
        }
        let what = format!("to_data() of {}", h.text());
        self.handle_op(h, "value", Vec::new(), &what, at)
    }

    /// `h(args)`, or `h.method(args)` in one round trip (9.5, 11.3).
    pub fn handle_call(&mut self, h: &HandleRef, method: Option<&str>, pos: Vec<Value>, named: Vec<(Rc<str>, Value)>, at: Span) -> Exec<Value> {
        self.native_op(h, at)?;
        let target = match method {
            Some(m) => json!({"h": h.id, "method": m}),
            None => json!({"h": h.id}),
        };
        let what = match method {
            Some(m) => format!("a call to '{m}'"),
            None => format!("a call to {}", h.text()),
        };
        self.foreign_call(h.session, target, pos, named, &what, at)
    }

    /// V2's operator `name` on `args`, one of them `h` (11.7): the function of that name in the unit that `h`'s adapter
    /// has for them from its start.
    pub fn handle_operator(&mut self, h: &HandleRef, name: &str, args: Vec<Value>, at: Span) -> Exec<Value> {
        let what = format!("'{name}' on {}", h.text());
        self.foreign_call(h.session, json!({"unit": "operators", "name": name}), args, Vec::new(), &what, at)
    }

    /// A `call` frame to session `s` (9.5): a handle or a Proxy (13.4). Named args need the
    /// session's `kwargs` capability (10.8); `what` names the call in crash and timeout messages.
    pub fn foreign_call(&mut self, s: usize, target: Json, pos: Vec<Value>, named: Vec<(Rc<str>, Value)>, what: &str, at: Span) -> Exec<Value> {
        self.check_alive(s, at)?;
        if let Some((k, _)) = named.first() {
            if !self.sessions[s].caps.kwargs {
                let tag = self.sessions[s].key.clone();
                return fail("ArityError", format!("{tag} functions take positional arguments only (got '{k}')")).map_err(|f| self.raise(f, at));
            }
        }
        let mut args = Vec::with_capacity(pos.len());
        let mut kwargs = Vec::with_capacity(named.len());
        // Where a value is, for a ConvertError's message (10.5): the first few made once.
        const ROOTS: [&str; 8] = ["args[0]", "args[1]", "args[2]", "args[3]", "args[4]", "args[5]", "args[6]", "args[7]"];
        let arg_root = |i: usize| ROOTS.get(i).map_or_else(|| std::borrow::Cow::Owned(format!("args[{i}]")), |r| std::borrow::Cow::Borrowed(*r));
        let encoded = pos.iter().enumerate().map(|(i, v)| (arg_root(i), None, v)).chain(named.iter().map(|(k, v)| (std::borrow::Cow::Owned(format!("kwargs[\"{k}\"]")), Some(k), v)));
        for (root, key, v) in encoded {
            match self.wire(s).encode(v, &root) {
                Ok(j) => match key {
                    Some(k) => kwargs.push((k.to_string().into(), j)),
                    None => args.push(j),
                },
                Err(flow) => {
                    // The frame is never sent: what was encoded gives its counts back (10.1).
                    let sent = Part::List(vec![Part::List(args), Part::Map(kwargs)]);
                    self.sessions[s].callables.release(&crate::codec::vep::fn_ids(&sent));
                    return Err(self.raise(flow, at));
                }
            }
        }
        let frame = vep::frame("call", [("target", Part::Json(target)), ("args", Part::List(args)), ("kwargs", Part::Map(kwargs))]);
        Ok(self.request(s, frame, what, at)?.value)
    }

    /// `for x in h` starts here (11.4): the iterator's handle, and whether `h` is a mapping
    /// (whose items are `[key, value]` pairs).
    /// `pairs`: the loop has two variables, so a Python object with an `items()` method gives
    /// keys and values (11.4).
    pub fn handle_iter(&mut self, h: &HandleRef, pairs: bool, at: Span) -> Exec<(Rc<HandleRef>, bool)> {
        self.native_op(h, at)?;
        let what = format!("iterating {}", h.text());
        let fields = if pairs { vec![("pairs", json!(true).into())] } else { Vec::new() };
        // An async generator has no plain iterator: its language collects it (11.4).
        let reply = self.handle_op(h, "iter", fields, &what, at).map_err(|f| f.hint(async_iter_hint(h)))?;
        match two(&reply, "it", "mapping") {
            (Some(Value::Handle(it)), Some(Value::Bool(mapping))) => Ok((it, mapping)),
            _ => fail("ProtocolError", format!("language '{}' answered iter without an iterator handle", h.tag)).map_err(|f| self.raise(f, at)),
        }
    }

    /// The next items of an iterator handle, and whether it is done (11.4).
    pub fn handle_next(&mut self, it: &HandleRef, at: Span) -> Exec<(Vec<Value>, bool)> {
        let what = format!("iterating {}", it.text());
        let reply = self.handle_op(it, "next", vec![("n", json!(NEXT_BATCH).into())], &what, at)?;
        match two(&reply, "items", "done") {
            (Some(Value::List(items)), Some(Value::Bool(done))) => Ok((items.borrow().clone(), done)),
            _ => fail("ProtocolError", format!("language '{}' answered next without items", it.tag)).map_err(|f| self.raise(f, at)),
        }
    }
}

/// Two members of an `iter` or `next` reply (11.4).
fn two(reply: &Value, a: &str, b: &str) -> (Option<Value>, Option<Value>) {
    let Value::Dict(d) = reply else { return (None, None) };
    let d = d.borrow();
    (d.get(a).cloned(), d.get(b).cloned())
}

/// What to write for `for x in h` over an async generator, which `for` can't step through.
fn async_iter_hint(h: &HandleRef) -> Option<&'static str> {
    match &*h.type_name {
        "AsyncGenerator" => Some("an async generator can't be looped over in V2: collect it in JavaScript, as in let items = @js(h) { Array.fromAsync(h) } (V2 waits for the Promise)"),
        "async_generator" => Some("an async generator can't be looped over in V2: collect it with an async function that a block exports, as in async def collect(h): return [x async for x in h] (V2 waits for the coroutine it returns)"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::builtins::BUILTINS;
    use crate::runtime::value::{Callable, Func};

    fn builtin(name: &str) -> Value {
        Value::Func(Func::new(Callable::Builtin(BUILTINS.iter().find(|b| b.name == name).unwrap())))
    }

    #[test]
    fn handle_drop_only_queues() {
        let q: ReleaseQueue = Rc::new(RefCell::new(Vec::new()));
        let a = HandleRef::new(0, "py".into(), 7, "datetime.date".into(), q.clone());
        let b = HandleRef::new(0, "py".into(), 7, "datetime.date".into(), q.clone());
        let c = HandleRef::new(1, "js".into(), 7, "Date".into(), q.clone());
        assert!(a.same(&b) && !a.same(&c));
        drop(a);
        drop(b);
        assert_eq!(*q.borrow(), [7, 7], "one id per reference");
        // A queue that is borrowed (it never is across calls) loses the id rather than panic.
        let held = q.borrow_mut();
        drop(c);
        drop(held);
        assert_eq!(q.borrow().len(), 2);
    }

    #[test]
    fn callables_reuse_ids_and_count() {
        let mut t = CallableTable::default();
        let (print, len) = (builtin("print"), builtin("len"));
        let p = t.register(&print);
        assert_eq!(t.register(&print.clone()), p, "same function, same id");
        let l = t.register(&len);
        assert_ne!(p, l);
        assert_eq!((t.count(p), t.count(l)), (2, 1));
        assert!(matches!((t.get(p), &print), (Some(Value::Func(f)), Value::Func(g)) if Func::ptr_eq(&f, g)));
        // A callable handle is keyed by its `HandleRef`, like a function by its `Rc`.
        let h = Value::Handle(Rc::new(HandleRef::new(1, "js".into(), 3, "function".into(), Rc::default()).with_callable(true)));
        let id = t.register(&h);
        assert_eq!(t.register(&h.clone()), id);
        assert!(matches!(t.get(id), Some(Value::Handle(r)) if r.id == 3));
        t.release(&[p, 99]);
        assert_eq!(t.count(p), 1);
        t.release(&[p, l]);
        assert!(t.get(p).is_none() && t.get(l).is_none());
        assert_ne!(t.register(&print), p, "a released function gets a new id");
    }
}
