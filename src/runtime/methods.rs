//! Methods of str, bytes, list and dict (INTERNALS 5.11).

use std::cmp::Ordering;
use std::fmt::Write as _;
use std::mem::take;
use std::rc::Rc;

use super::builtins::{bool_arg, str_arg};
use super::call::ParamSpec;
use super::error::{fail, flow, type_error, value_error, whole, Exec, Flow};
use super::interp::Interp;
use super::ops::{eq, sort_key_cmp};
use super::value::{copied, extend, Callable, Dict, List, Str, Value};
use crate::syntax::span::Span;

/// The receiver, then a value for each parameter, which the method may take.
pub type MethodFn = fn(&mut Interp, &Value, &mut [Value], Span) -> Exec<Value>;

pub struct MethodDef {
    pub name: &'static str,
    pub params: &'static [ParamSpec],
    pub f: MethodFn,
    /// No rest parameter, and at most two: arguments by position need no binder.
    pub simple: bool,
    /// Whether it may run code of the program, a function it is given or a handle's text.
    pub runs: bool,
}

const fn m(name: &'static str, params: &'static [ParamSpec], f: MethodFn) -> MethodDef {
    let mut simple = params.len() <= 2;
    let mut i = 0;
    while i < params.len() {
        simple = simple && !params[i].rest;
        i += 1;
    }
    MethodDef { name, params, f, simple, runs: false }
}

const fn runs(method: MethodDef) -> MethodDef {
    MethodDef { runs: true, ..method }
}

const NONE: &[ParamSpec] = &[];

pub static STR_METHODS: &[MethodDef] = &[
    m("upper", NONE, |_, r, _, _| Ok(in_case(the_str(r), str::make_ascii_uppercase, str::to_uppercase))),
    m("lower", NONE, |_, r, _, _| Ok(in_case(the_str(r), str::make_ascii_lowercase, str::to_lowercase))),
    m("trim", NONE, |_, r, _, _| Ok(Value::str(the_str(r).trim()))),
    m("split", &[ParamSpec::opt("sep", || Value::Null)], str_split),
    m("lines", NONE, |_, r, _, _| Ok(Value::list(text_lines(the_str(r)).map(Value::str).collect()))),
    m("replace", &[ParamSpec::req("old"), ParamSpec::req("new")], str_replace),
    m("starts_with", &[ParamSpec::req("p")], |_, r, a, _| {
        Ok(Value::Bool(the_str(r).starts_with(str_arg(&a[0], "str.starts_with", "p")?)))
    }),
    m("ends_with", &[ParamSpec::req("p")], |_, r, a, _| {
        Ok(Value::Bool(the_str(r).ends_with(str_arg(&a[0], "str.ends_with", "p")?)))
    }),
    m("index_of", &[ParamSpec::req("sub")], str_index_of),
    m("encode", NONE, |_, r, _, _| Ok(Value::Bytes(the_str(r).as_bytes().into()))),
];

pub static BYTES_METHODS: &[MethodDef] = &[
    m("decode", NONE, |_, r, _, _| {
        let b = the_bytes(r);
        match std::str::from_utf8(b) {
            Ok(s) => Ok(Value::str(s)),
            Err(e) => value_error(format!("invalid UTF-8 at byte offset {}", e.valid_up_to())).inspect_err(|f| utf8_only("bytes.decode", f, false)),
        }
    }),
    m("hex", NONE, |_, r, _, _| {
        let mut s = String::with_capacity(the_bytes(r).len() * 2);
        for b in the_bytes(r).iter() {
            let _ = write!(s, "{b:02x}");
        }
        Ok(Value::Str(s.into()))
    }),
];

/// `b.decode("latin-1")`, `s.encode(encoding: "cp1254")`, and bytes that aren't UTF-8: V2's own
/// read and write UTF-8 only, a block any encoding (5.4). The hint for `method`'s ArityError or
/// ValueError; `utf8` when the call named UTF-8 (`names_utf8`), which needs no argument.
pub(crate) fn utf8_only(method: &str, f: &Flow, utf8: bool) {
    let hint = match (method, utf8) {
        ("bytes.decode", true) => "V2's decode() reads UTF-8: write b.decode()",
        ("str.encode", true) => "V2's encode() writes UTF-8: write s.encode()",
        ("bytes.decode", _) => "V2's decode() reads UTF-8 only: for another encoding, decode in a block, as in @py(b) { b.decode(\"cp1254\") }",
        ("str.encode", _) => "V2's encode() writes UTF-8 only: for another encoding, encode in a block, as in @py(s) { s.encode(\"cp1254\") }",
        _ => return,
    };
    if let Flow::Error(e) = f {
        if matches!(&*e.kind, "ArityError" | "ValueError") {
            let _ = e.hint.set(hint.into());
        }
    }
}

/// Whether a call's one argument, by position or as `encoding:`, is `"utf-8"` or `"utf8"` in any
/// case, as in `b.decode("utf-8")` (`utf8_only`).
pub(crate) fn names_utf8(pos: &[Value], named: &crate::runtime::call::Named) -> bool {
    let only = match (pos, named.as_slice()) {
        ([v], []) => v,
        ([], [(k, v)]) if &**k == "encoding" => v,
        _ => return false,
    };
    matches!(only, Value::Str(s) if s.eq_ignore_ascii_case("utf-8") || s.eq_ignore_ascii_case("utf8"))
}

pub static LIST_METHODS: &[MethodDef] = &[
    m("push", &[ParamSpec::rest("items")], |_, r, a, _| {
        // The binder made the rest list, so `xs.push(...xs)` borrows two different lists.
        let Value::List(items) = &a[0] else { unreachable!("the rest parameter is a list") };
        extend(&mut the_list(r).borrow_mut(), &items.borrow());
        Ok(Value::Null)
    }),
    m("pop", &[ParamSpec::opt("i", || Value::Int(-1))], |_, r, a, _| {
        let i = int_arg(&a[0], "list.pop", "i")?;
        let mut l = the_list(r).borrow_mut();
        if l.is_empty() {
            return fail("IndexError", "pop from empty list");
        }
        match normalize(i, l.len()) {
            Some(k) => Ok(l.remove(k)),
            None => index_error("list", i, l.len()),
        }
    }),
    m("get", &[ParamSpec::req("i"), ParamSpec::opt("default", || Value::Null)], |_, r, a, _| {
        let i = int_arg(&a[0], "list.get", "i")?;
        let l = the_list(r).borrow();
        Ok(match normalize(i, l.len()) {
            Some(k) => l[k].clone(),
            None => take(&mut a[1]),
        })
    }),
    m("insert", &[ParamSpec::req("i"), ParamSpec::req("x")], |_, r, a, _| {
        let i = int_arg(&a[0], "list.insert", "i")?;
        let mut l = the_list(r).borrow_mut();
        let len = l.len() as i64;
        let k = if i < 0 { i.saturating_add(len) } else { i }.clamp(0, len);
        l.insert(k as usize, take(&mut a[1]));
        Ok(Value::Null)
    }),
    runs(m("sort", &[ParamSpec::opt("key", || Value::Null), ParamSpec::opt("reverse", || Value::Bool(false))], list_sort)),
    m("reverse", NONE, |_, r, _, _| {
        the_list(r).borrow_mut().reverse();
        Ok(Value::Null)
    }),
    runs(m("map", &[ParamSpec::req("f")], |it, r, a, at| {
        let items = copied(&the_list(r).borrow());
        let mut out = Vec::with_capacity(items.len());
        let mut items = items.into_iter();
        it.call_each(&a[0], || items.next().map(|x| (x, ())), at, |(), v| out.push(v)).map_err(|e| callback_error("map", &a[0], e))?;
        Ok(Value::list(out))
    })),
    runs(m("filter", &[ParamSpec::req("f")], |it, r, a, at| {
        let items = copied(&the_list(r).borrow());
        let mut out = Vec::new();
        let mut items = items.into_iter();
        let next = || items.next().map(|x| (x.clone(), x));
        it.call_each(&a[0], next, at, |x, v| {
            if v.truthy() {
                out.push(x);
            }
        })
        .map_err(|e| callback_error("filter", &a[0], e))?;
        Ok(Value::list(out))
    })),
    runs(m("join", &[ParamSpec::req("sep")], |it, r, a, at| {
        let sep = str_arg(&a[0], "list.join", "sep")?;
        // All strings: no code runs, so the list is read where it is.
        let list = the_list(r).borrow();
        let len = list.iter().try_fold(0, |n, v| if let Value::Str(s) = v { Some(n + s.len()) } else { None });
        if let Some(len) = len {
            let parts = list.iter().enumerate().flat_map(|(i, v)| {
                let Value::Str(s) = v else { unreachable!("just checked") };
                [if i > 0 { sep } else { "" }, s]
            });
            return Ok(Value::Str(Str::of_parts(len + sep.len() * list.len().saturating_sub(1), parts)));
        }
        drop(list);
        let items = the_list(r).borrow().clone();
        let mut out = String::new();
        for (i, x) in items.iter().enumerate() {
            if i > 0 {
                out.push_str(sep);
            }
            out.push_str(&it.str_of(x, at)?);
        }
        Ok(Value::Str(out.into()))
    })),
    m("index_of", &[ParamSpec::req("x")], |_, r, a, _| {
        for (i, x) in the_list(r).borrow().iter().enumerate() {
            if eq(x, &a[0])? {
                return Ok(Value::Int(i as i64));
            }
        }
        Ok(Value::Int(-1))
    }),
    m("copy", NONE, |_, r, _, _| {
        let mut items = Vec::new(); // (With room for four at least: a copy is usually pushed to.)
        super::value::extend(&mut items, &the_list(r).borrow());
        Ok(Value::list(items))
    }),
];

pub static DICT_METHODS: &[MethodDef] = &[
    m("keys", NONE, |_, r, _, _| {
        let d = the_dict(r).borrow();
        let mut out = Vec::with_capacity(d.len());
        out.extend(d.keys().map(|k| Value::Str(k.clone().into())));
        Ok(Value::list(out))
    }),
    m("values", NONE, |_, r, _, _| {
        let d = the_dict(r).borrow();
        let mut out = Vec::with_capacity(d.len());
        out.extend(d.values().cloned());
        Ok(Value::list(out))
    }),
    m("get", &[ParamSpec::req("k"), ParamSpec::opt("default", || Value::Null)], |_, r, a, _| {
        let k = str_arg(&a[0], "dict.get", "k")?;
        let found = the_dict(r).borrow().get(k).cloned();
        Ok(found.unwrap_or_else(|| take(&mut a[1])))
    }),
    m("remove", &[ParamSpec::req("k")], |_, r, a, _| {
        let k = str_arg(&a[0], "dict.remove", "k")?;
        let removed = the_dict(r).borrow_mut().remove(k);
        match removed {
            Some(v) => Ok(v),
            None => key_error(k, the_dict(r)),
        }
    }),
    m("copy", NONE, |_, r, _, _| Ok(Value::dict(the_dict(r).borrow().clone()))),
];

pub const STR_KIND: u32 = 1;
pub const LIST_KIND: u32 = 3;
pub const DICT_KIND: u32 = 4;

/// Whether `DICT_METHODS` has the name (a test compares them).
#[inline]
pub fn is_dict_method(name: &str) -> bool {
    matches!(name, "keys" | "values" | "get" | "remove" | "copy")
}

/// Whether any type has a method of the name.
pub fn is_method(name: &str) -> bool {
    [STR_METHODS, BYTES_METHODS, LIST_METHODS, DICT_METHODS].iter().any(|t| t.iter().any(|m| m.name == name))
}

/// Whether a method call on `v` keeps no target from `PrepMethod` to `CallMethod`: the method is one of
/// `v`'s table, found again. A str, bytes or a list has no names of its own; a dict has none in the
/// way when `plain` (the name is a dict method's, and no argument runs code that could put a key in)
/// and no key ever had a method's name.
#[inline]
pub fn no_target(v: &Value, plain: bool) -> bool {
    match v {
        Value::Str(_) | Value::Bytes(_) | Value::List(_) => true,
        Value::Dict(d) => plain && !d.borrow().may_name(),
        _ => false,
    }
}

/// Which methods table `table` gives `v`: 1 to 4, 0 for none (a method name's cache, 5.5).
pub fn table_kind(v: &Value) -> u32 {
    match v {
        Value::Str(_) => STR_KIND,
        Value::Bytes(_) => 2,
        Value::List(_) => LIST_KIND,
        Value::Dict(_) => DICT_KIND,
        _ => 0,
    }
}

/// The method table of a receiver type.
pub fn table(v: &Value) -> Option<&'static [MethodDef]> {
    match v {
        Value::Str(_) => Some(STR_METHODS),
        Value::Bytes(_) => Some(BYTES_METHODS),
        Value::List(_) => Some(LIST_METHODS),
        Value::Dict(_) => Some(DICT_METHODS),
        _ => None,
    }
}

fn the_str(v: &Value) -> &Str {
    match v {
        Value::Str(s) => s,
        _ => unreachable!("str method on a str"),
    }
}

fn the_bytes(v: &Value) -> &Rc<[u8]> {
    match v {
        Value::Bytes(b) => b,
        _ => unreachable!("bytes method on bytes"),
    }
}

fn the_list(v: &Value) -> &List {
    match v {
        Value::List(l) => l,
        _ => unreachable!("list method on a list"),
    }
}

fn the_dict(v: &Value) -> &Dict {
    match v {
        Value::Dict(d) => d,
        _ => unreachable!("dict method on a dict"),
    }
}

pub fn int_arg(v: &Value, func: &str, param: &str) -> Exec<i64> {
    match v {
        Value::Int(n) => Ok(*n),
        other => {
            let hint = whole(other).filter(|_| func != "div" && param != "step");
            Err(flow("TypeError", format!("{func}() argument '{param}' must be an int, got {}", other.type_name())).hint(hint))
        }
    }
}

/// A possibly negative index into a sequence of `len` items, if in range.
pub fn normalize(i: i64, len: usize) -> Option<usize> {
    let k = if i < 0 { i.checked_add(len as i64)? } else { i };
    (0..len as i64).contains(&k).then_some(k as usize)
}

/// `IndexError: list index 9 out of range (length 5)` (5.4).
pub fn index_error<T>(what: &str, i: i64, len: usize) -> Exec<T> {
    fail("IndexError", format!("{what} index {i} out of range (length {len})"))
}

/// `KeyError: key 'nmae' not found — did you mean 'name'?` (5.5, 5.9).
pub fn key_error<T>(key: &str, d: &Dict) -> Exec<T> {
    let keys: Vec<Rc<str>> = d.borrow().keys().cloned().collect();
    let msg = super::error::with_suggestion(format!("key '{key}' not found"), key, keys.iter().map(|k| &**k));
    fail("KeyError", msg)
}

/// `util._helper`, a member read: `key_error`, and for a name that starts with `_`, that an
/// imported .v2 file keeps such names to itself (6.4).
pub fn member_key_error<T>(key: &str, d: &Dict) -> Exec<T> {
    let Err(Flow::Error(e)) = key_error::<T>(key, d) else { unreachable!("key_error fails") };
    // `d.keys` without the call reads a key named keys.
    if DICT_METHODS.iter().any(|m| m.name == key) {
        let _ = e.hint.set(format!("{key} is a method of dicts, so call it, as in d.{key}()").into());
    } else if key.starts_with('_') {
        return fail("KeyError", format!("{} (an imported .v2 file keeps names that start with _ to itself)", e.message));
    }
    Err(Flow::Error(e))
}

/// `lines()`: the text split at `\n`, `\r\n` and a lone `\r` (an old Mac file), without the
/// breaks; a break at the very end makes no empty last line (5.11).
fn text_lines(s: &str) -> impl Iterator<Item = &str> {
    let mut at = 0;
    std::iter::from_fn(move || next_line(s, &mut at))
}

/// The line at byte `at`, which goes to the next one's.
pub fn next_line<'a>(s: &'a str, at: &mut usize) -> Option<&'a str> {
    let rest = &s[*at..];
    let b = rest.as_bytes();
    let is_break = |c: &u8| (*c == b'\n') | (*c == b'\r');
    // Sixteen bytes at a time (as one step for the processor), then up to the break.
    let far = 16 * b.as_chunks::<16>().0.iter().take_while(|c| !c.iter().fold(false, |any, c| any | is_break(c))).count();
    let n = b[far..].iter().position(is_break).map_or(b.len(), |i| far + i);
    *at += if b[n..].starts_with(b"\r\n") { n + 2 } else { (n + 1).min(b.len()) };
    (!b.is_empty()).then(|| &rest[..n])
}

/// `upper` and `lower`: ASCII changed in the new string itself.
fn in_case(s: &str, ascii: fn(&mut str), any: fn(&str) -> String) -> Value {
    if !s.is_ascii() {
        return Value::Str(any(s).into());
    }
    let mut new: Rc<str> = s.into();
    ascii(Rc::get_mut(&mut new).expect("just made"));
    Value::Str(new.into())
}

/// `split(sep = null)`: without `sep`, on runs of whitespace with no empty parts (5.11).
fn str_split(_: &mut Interp, r: &Value, a: &mut [Value], _: Span) -> Exec<Value> {
    if let Value::Null = a[0] {
        return Ok(Value::list(the_str(r).split_whitespace().map(Value::str).collect()));
    }
    let sep = str_arg(&a[0], "str.split", "sep")?;
    if sep.is_empty() {
        return value_error("str.split() separator must not be empty");
    }
    Ok(Value::list(the_str(r).split(sep).map(Value::str).collect()))
}

fn str_replace(_: &mut Interp, r: &Value, a: &mut [Value], _: Span) -> Exec<Value> {
    let old = str_arg(&a[0], "str.replace", "old")?;
    let new = str_arg(&a[1], "str.replace", "new")?;
    if old.is_empty() {
        return value_error("str.replace() argument 'old' must not be empty");
    }
    Ok(Value::Str(the_str(r).replace(old, new).into()))
}

fn str_index_of(it: &mut Interp, r: &Value, a: &mut [Value], _: Span) -> Exec<Value> {
    let sub = str_arg(&a[0], "str.index_of", "sub")?;
    let s = the_str(r);
    Ok(Value::Int(match super::strings::find(s, sub) {
        Some(b) => it.chars.char_of(s, b) as i64,
        None => -1,
    }))
}

/// `ranked` by rank, equal ones as they were: a pass for each byte in which any two differ. False, nothing
/// done, when there are too few for passes over 256 counts, or so few places (`back`) where one goes before
/// the one ahead of it that merging what lies between them is less work.
fn byte_sort(ranked: &mut [(u64, usize)], back: usize) -> bool {
    let differ = ranked.iter().fold(0, |d, x| d | (x.0 ^ ranked[0].0));
    let passes = (0..64).step_by(8).filter(|s| differ >> s & 255 != 0);
    let n = passes.clone().count();
    if ranked.len() < 32 * n || back < 1 << n >> 2 {
        return false;
    }
    let mut other = vec![(0, 0); ranked.len()];
    let (mut from, mut to) = (&mut *ranked, &mut other[..]);
    for shift in passes {
        let byte = |x: &(u64, usize)| (x.0 >> shift) as usize & 255;
        let mut at = [0; 256];
        from.iter().for_each(|x| at[byte(x)] += 1);
        let mut before = 0;
        for n in &mut at {
            before += std::mem::replace(n, before);
        }
        for x in from.iter() {
            to[at[byte(x)]] = *x;
            at[byte(x)] += 1;
        }
        std::mem::swap(&mut from, &mut to);
    }
    if n % 2 == 1 {
        ranked.copy_from_slice(&other);
    }
    true
}

/// `ranked` by rank, equal ones as they were.
fn by_rank(ranked: &mut [(u64, usize)]) {
    // None: in order already. All: in the opposite one, with no two the same.
    let back = ranked.windows(2).filter(|w| w[1].0 < w[0].0).count();
    if back == 0 {
    } else if back == ranked.len() - 1 {
        ranked.reverse();
    } else if !byte_sort(ranked, back) {
        ranked.sort_by_key(|x| x.0);
    }
}

/// Whether `n` texts are of twelve kinds at most, none long, as 32 from all over the list tell (at places in step with nothing):
/// merging them is less work than ranks.
fn of_few_kinds<'a>(n: usize, text: impl Fn(usize) -> &'a [u8]) -> bool {
    let (mut kinds, mut at) = (Vec::new(), 1u64);
    (0..32).all(|_| {
        at = at.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
        let t = text((((at >> 32) * n as u64) >> 32) as usize);
        if !kinds.contains(&t) {
            kinds.push(t);
        }
        t.len() < 256 && kinds.len() <= 12
    })
}

/// Whether `x` is a few parts that go up, or down, and merge in no more steps than three as long as each other. (Names as they are
/// counted, "item 1" to "item 30000", are five, of which two hold nearly all.)
fn of_few_parts<T>(x: &[T], order: impl Fn(&T, &T) -> Ordering) -> bool {
    [false, true].into_iter().any(|down| {
        let mut parts = x.chunk_by(|x, y| order(x, y).is_gt() == down).enumerate();
        parts.try_fold(0.0, |steps, (i, part)| {
            let of = x.len() as f64 / part.len() as f64;
            let steps = steps + of.log2() / of;
            (i < 8 && steps < 1.6).then_some(steps)
        }).is_some()
    })
}

/// Sorts a few texts, and those that only go up or only go down for the first half or more (a list that was sorted and got
/// some more): `rest` sorts what comes after that by itself, then both are merged. False: nothing is done.
fn nearly_in_order<T: Default>(x: &mut [T], order: impl Fn(&T, &T) -> Ordering, rest: impl FnOnce(&mut [T])) -> bool {
    if x.len() < 12 {
        x.sort_by(order);
        return true;
    }
    let (mut way, mut same) = (Ordering::Equal, false);
    let n = 1 + x.windows(2).take_while(|w| {
        let step = order(&w[0], &w[1]);
        same |= step.is_eq();
        way = way.then(step);
        step == way || step.is_eq()
    }).count();
    if n < x.len() / 2 {
        return false;
    }
    if way.is_gt() {
        x[..n].reverse();
        if same { // (Equal ones as they were.)
            x[..n].chunk_by_mut(|x, y| order(x, y).is_eq()).for_each(<[T]>::reverse);
        }
    }
    if n < x.len() {
        rest(&mut x[n..]);
        // (What of the first ones stays where it is is found by halves.)
        let mut to = x[..n].partition_point(|y| order(y, &x[n]).is_le());
        let mut first: Vec<T> = x[to..n].iter_mut().map(take).collect();
        let mut first = &mut first[..];
        for next in n..x.len() {
            let before = first.iter().take_while(|y| order(y, &x[next]).is_le()).count();
            let (these, others) = first.split_at_mut(before);
            x[to..to + before].swap_with_slice(these);
            x.swap(to + before, next);
            (to, first) = (to + before + 1, others);
        }
        x[to..].swap_with_slice(first);
    }
    true
}

/// `x`, all strings, in order, equal ones as they were: without a table of their places where they need no ranks.
fn sort_texts(x: &mut [Value], reverse: bool) {
    let order = |x: &Value, y: &Value| match (x, y) {
        (Value::Str(x), Value::Str(y)) => if reverse { y.cmp(x) } else { x.cmp(y) },
        _ => unreachable!("only strings"),
    };
    if nearly_in_order(x, order, |rest| sort_texts(rest, reverse)) {
    } else if x.len() >= 64 && of_few_kinds(x.len(), |i| the_str(&x[i]).as_bytes()) || x.len() >= 256 && of_few_parts(x, order) {
        x.sort_by(order);
    } else {
        let mut places: Vec<_> = (0..x.len()).map(|i| (0, i)).collect();
        texts_by_rank(x, &mut places, reverse, 2);
        let mut sorted: Vec<_> = places.into_iter().map(|(_, i)| take(&mut x[i])).collect();
        x.swap_with_slice(&mut sorted);
    }
}

/// The places in `ranked` in the order of their `keys`, all strings, equal ones as they were.
fn texts_in_order(keys: &[Value], ranked: &mut [(u64, usize)], reverse: bool, again: usize) {
    let order = |x: &(u64, usize), y: &(u64, usize)| if reverse { the_str(&keys[y.1]).cmp(the_str(&keys[x.1])) } else { the_str(&keys[x.1]).cmp(the_str(&keys[y.1])) };
    if nearly_in_order(ranked, order, |rest| texts_in_order(keys, rest, reverse, again)) {
    } else if again < 2 && of_few_kinds(ranked.len(), |i| the_str(&keys[ranked[i].1]).as_bytes()) {
        // (Not at the first look: eight bytes most often put few kinds in order, for less.)
        ranked.sort_by(order);
    } else {
        texts_by_rank(keys, ranked, reverse, again);
    }
}

/// `texts_in_order` by the eight bytes after what all of them begin with. Many that are the same there too go by the next
/// ones, up to `again` times.
fn texts_by_rank(keys: &[Value], ranked: &mut [(u64, usize)], reverse: bool, again: usize) {
    let text = |x: &(u64, usize)| match &keys[x.1] {
        Value::Str(s) => s.as_bytes(),
        _ => unreachable!("only strings"),
    };
    let order = |x: &(u64, usize), y: &(u64, usize)| if reverse { text(y).cmp(text(x)) } else { text(x).cmp(text(y)) };
    let first = text(&ranked[0]);
    let mut same = first.len();
    for t in ranked.iter().map(text) {
        if !t.starts_with(&first[..same]) {
            same = 0;
            for by in [1024, 32] {
                same += first[same..].chunks_exact(by).zip(t[same..].chunks_exact(by)).take_while(|(a, b)| a == b).count() * by;
            }
            same += first[same..].iter().zip(&t[same..]).take_while(|(a, b)| a == b).count();
        }
    }
    let turn = if reverse { u64::MAX } else { 0 };
    for x in ranked.iter_mut() {
        let rest = &text(x)[same..];
        let mut next = [0; 8];
        let n = rest.len().min(8);
        next[..n].copy_from_slice(&rest[..n]);
        x.0 = u64::from_be_bytes(next) ^ turn;
    }
    by_rank(ranked);
    for alike in ranked.chunk_by_mut(|x, y| x.0 == y.0) {
        if alike.len() <= 16 || again == 0 {
            alike.sort_by(order);
        } else {
            texts_in_order(keys, alike, reverse, again - 1);
        }
    }
}

/// The places of `keys`, all numbers or all strings (else a TypeError), in their order, equal ones as they
/// were, each after the number it was compared by first, in the same order. Where two ints or floats have
/// the same one and may still differ, the keys decide.
fn in_order(keys: &[Value], reverse: bool) -> Exec<Vec<(u64, usize)>> {
    // Ints, floats, strings, others.
    let mut kinds = [0; 4];
    let kind = |v: &Value| match v {
        Value::Int(_) => 0,
        Value::Float(_) => 1,
        Value::Str(_) => 2,
        _ => 3,
    };
    keys.iter().for_each(|k| kinds[kind(k)] += 1);
    if kinds[3] > 0 || (kinds[2] > 0 && kinds[2] < keys.len()) {
        return Err(cannot_sort(keys));
    }
    if kinds[2] > 0 {
        let mut places: Vec<_> = (0..keys.len()).map(|i| (0, i)).collect();
        texts_in_order(keys, &mut places, reverse, 2);
        return Ok(places);
    }
    let float = |x: f64| {
        // NaN last; -0.0 is 0.0.
        let b = (x + 0.0).to_bits();
        if x.is_nan() { u64::MAX } else if b >> 63 == 1 { !b } else { b | 1 << 63 }
    };
    let ints = kinds[0] == keys.len();
    let exact = ints || kinds[1] == keys.len();
    let mut ranked: Vec<(u64, usize)> = keys.iter().enumerate().map(|(i, k)| {
        let rank = match k {
            Value::Int(n) if ints => *n as u64 ^ 1 << 63,
            Value::Int(n) => float(*n as f64),
            Value::Float(x) => float(*x),
            _ => unreachable!("only numbers"),
        };
        (if reverse { !rank } else { rank }, i)
    }).collect();
    by_rank(&mut ranked);
    if !exact {
        let order = |x: &(u64, usize), y: &(u64, usize)| {
            let (a, b) = if reverse { (y, x) } else { (x, y) };
            sort_key_cmp(&keys[a.1], &keys[b.1])
        };
        ranked.chunk_by_mut(|x, y| x.0 == y.0).for_each(|same| same.sort_by(order));
    }
    Ok(ranked)
}

/// The error for keys that aren't all numbers or all strings.
#[cold]
fn cannot_sort(keys: &[Value]) -> Flow {
    let number = |v: &Value| matches!(v, Value::Int(_) | Value::Float(_));
    let r: Exec<()> = if let Some(bad) = keys.iter().find(|v| !number(v) && !matches!(v, Value::Str(_))) {
        let hint = super::ops::handle_hint(bad, "sorted(h)", "[...h].sort()", "table.sort(h)");
        type_error(format!("cannot sort a list containing {} (only numbers or strings){hint}", bad.type_name()))
    } else {
        let other = keys.iter().find(|v| number(v) != number(&keys[0])).expect("both kinds");
        type_error(format!("cannot sort a list mixing {} and {}", keys[0].type_name(), other.type_name()))
    };
    r.unwrap_err()
}

/// The error of a method's call of `f` with an item. Where `f` can't be called so, the call's own names only `f` (5.7), and
/// what is wrong is what the method was given: this names the method and what it calls `f` with.
#[cold]
fn callback_error(method: &str, f: &Value, e: Flow) -> Flow {
    let sort = method == "sort";
    let Value::Func(c) = f else {
        if matches!(f, Value::Handle(_)) {
            return e;
        }
        let (arg, hint) = if sort {
            ("key", "the key is a function that gives what to sort by, as in xs.sort(key: p => p.age); xs.sort(reverse: true) sorts descending".into())
        } else {
            ("f", format!("give the function itself, as in xs.{method}(f), not the result of a call"))
        };
        return flow("TypeError", format!("list.{method}() argument '{arg}' must be a func, got {}", f.type_name())).hint(Some(hint));
    };
    let (needs, takes) = match &**c {
        Callable::Closure { decl, .. } => (decl.params.iter().filter(|(_, d)| d.is_none()).count(), decl.params.len() + decl.rest.iter().count()),
        Callable::Builtin(def) => (def.params.iter().filter(|p| p.default.is_none() && !p.rest).count(), def.params.len()),
        _ => return e,
    };
    if needs < 2 && takes > 0 {
        return e;
    }
    let (what, hint) = match sort {
        true => ("key", "sort() takes no comparator: xs.sort() sorts numbers or text, xs.sort(key: p => p.age) by a field, and reverse: true sorts descending"),
        false => ("function", "for the index too, write for i, x in xs { … }"),
    };
    let wants = if takes == 0 { "takes none".to_string() } else { format!("needs {needs}") };
    flow("ArityError", format!("list.{method}() calls its {what} with one argument, the item, but {}() {wants}", c.name())).hint((takes > 0).then_some(hint))
}

/// `sort(key = null, reverse = false)`: stable, in place. `key` is called once per item, in
/// order, on a snapshot; the keys (else the items) must be all numbers (exact order, NaN last)
/// or all strings. `reverse` reverses the comparator, so equal items keep their order (5.11).
fn list_sort(it: &mut Interp, r: &Value, a: &mut [Value], at: Span) -> Exec<Value> {
    let l = the_list(r);
    let reverse = bool_arg(&a[1], "list.sort", "reverse")?;
    if let Value::Null = a[0] {
        let mut items = l.borrow_mut();
        // Equal ints can't be told apart, so they are sorted as they are, which is quicker.
        if items.iter().all(|v| matches!(v, Value::Int(_))) {
            let mut ints: Vec<i64> = items.iter().map(|v| if let Value::Int(n) = v { *n } else { 0 }).collect();
            ints.sort_unstable();
            if reverse {
                ints.reverse();
            }
            items.iter_mut().zip(ints).for_each(|(v, n)| *v = Value::Int(n));
            return Ok(Value::Null);
        }
        if items.iter().all(|v| matches!(v, Value::Str(_))) {
            sort_texts(&mut items, reverse);
            return Ok(Value::Null);
        }
        let places = in_order(&items, reverse)?;
        *items = places.into_iter().map(|(_, i)| take(&mut items[i])).collect();
        return Ok(Value::Null);
    }
    // No borrow is held across the key function, which may change this list (5.11).
    let mut items = copied(&l.borrow());
    let mut keys = Vec::with_capacity(items.len());
    let mut each = items.iter();
    it.call_each(&a[0], || each.next().map(|x| (x.clone(), ())), at, |(), k| keys.push(k)).map_err(|e| callback_error("sort", &a[0], e))?;
    // Sorting would drop what the key function added or removed, as Python says (5.11).
    if l.borrow().len() != items.len() {
        return value_error("list modified during sort()");
    }
    let sorted = in_order(&keys, reverse)?.into_iter().map(|(_, i)| take(&mut items[i])).collect();
    *l.borrow_mut() = sorted;
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_list_of_texts_is_like_tells_how_it_is_sorted() {
        // How many `rest` got, when they were nearly in order.
        let nearly = |f: fn(usize) -> usize| {
            let mut x: Vec<_> = (0..1000).map(f).collect();
            let (mut right, mut n) = (x.clone(), 0);
            right.sort();
            let done = nearly_in_order(&mut x, usize::cmp, |rest| {
                n = rest.len();
                rest.sort();
            });
            assert!(!done || x == right);
            done.then_some(n)
        };
        assert_eq!(nearly(|i| i / 3), Some(0), "in order");
        assert_eq!(nearly(|i| 1000 - i), Some(0), "in the opposite one");
        assert_eq!(nearly(|i| if i < 999 { i } else { 5 }), Some(1), "one more");
        assert_eq!(nearly(|i| if i < 500 { i } else { i * 7919 % 1009 }), Some(500), "as many again");
        assert_eq!(nearly(|i| if i < 700 { 2000 - i } else { i * 3 }), Some(300), "down, then others");
        assert_eq!(nearly(|i| i % 500), Some(500), "two sorted parts");
        assert_eq!(nearly(|i| if i < 498 { i } else { i * 7919 % 1009 }), None, "less than half in order");
        assert_eq!(nearly(|i| i % 50), None, "many sorted parts");

        assert_eq!(nearly(|i| 1000 - i.max(2)), Some(0), "down, the first ones the same");
        let mut x: Vec<_> = (0..1000).map(|i| ((1100 - i) / 3, i)).collect();
        assert!(nearly_in_order(&mut x, |x, y| x.0.cmp(&y.0), |_| panic!("all of it goes down")));
        assert!(x.is_sorted(), "down, each three times: these stay as they were");

        fn mixed(i: usize) -> usize {
            i * 7919 % 1009
        }
        let few = |n: usize, f: fn(usize) -> String| {
            let x: Vec<_> = (0..n).map(f).collect();
            of_few_kinds(n, |i| x[i].as_bytes())
        };
        assert!(few(800, |i| (i % 12).to_string()), "twelve kinds");
        assert!(!few(1000, |i| (i / 50).to_string()), "twenty");
        assert!(few(1000, |i| if mixed(i) < 800 { "".into() } else { i.to_string() }), "most of them empty");
        assert!(!few(1000, |i| if mixed(i) < 500 { "".into() } else { i.to_string() }), "half of them");
        assert!(few(100, |i| (i % 2).to_string().repeat(255)), "long ones");
        assert!(!few(100, |i| (i % 2).to_string().repeat(256)), "longer ones");
        for times in [8, 12, 16, 24, 31, 36, 144, 288, 366] {
            for rows in [25, 38, 40, 60, 100] {
                let x: Vec<_> = (0..rows).map(|i| mixed(i).to_string()).collect();
                assert!(!of_few_kinds(times * rows, |i| x[i % rows].as_bytes()), "the same {rows} rows {times} times");
            }
        }

        let parts = |f: fn(usize) -> usize| of_few_parts(&(0..1000).map(f).collect::<Vec<_>>(), usize::cmp);
        assert!(parts(|i| i % 334), "three parts in order");
        assert!(!parts(|i| i % 250), "four");
        assert!(parts(|i| if i == 300 || i == 600 { 5 } else { i }), "two changed");
        assert!(parts(|i| 2000 - i % 334), "three parts that go down");
        assert!(parts(|i| if i < 7 { 2000 - i } else { i }), "seven short ones and a long one");
        assert!(!parts(|i| if i < 8 { 2000 - i } else { i }), "eight");
        for i in [1, 4, 25] {
            let mut names: Vec<_> = (0..i * 1200).map(|i| i.to_string()).collect();
            assert!(of_few_parts(&names, String::cmp), "names as they are counted");
            names.reverse();
            assert!(of_few_parts(&names, String::cmp), "and down");
        }
        assert!(!parts(mixed), "in no order");
    }

    #[test]
    fn a_dict_knows_each_of_its_methods_names() {
        for m in DICT_METHODS {
            assert!(is_dict_method(m.name), "{}: `d.{}()` could miss a key of that name", m.name, m.name);
        }
        for m in STR_METHODS.iter().chain(LIST_METHODS) {
            assert_eq!(is_dict_method(m.name), DICT_METHODS.iter().any(|d| d.name == m.name), "{}", m.name);
        }
    }
}
