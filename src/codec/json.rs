//! JSON on serde_json (INTERNALS 10.1, 10.2). The plain mode, for `from_json` and
//! `to_json` (5.10); the VEP mode with `$v2` tags (10.3) arrives with the engines.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::Rc;

use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq};

use crate::runtime::error::{type_error, value_error, Exec, Flow};
use crate::runtime::value::{float_str, quoted, Dict, DictMap, List, Value};

/// Past this many nested brackets the codec refuses input and values (10.1).
pub const MAX_JSON_DEPTH: usize = 1_000;

fn invalid<T>(line: usize, col: usize, what: &str) -> Exec<T> {
    value_error(format!("invalid JSON at line {line} column {col}: {what}"))
}

/// The 10.1 byte scan, outside strings: bracket nesting past 1,000 levels, and (for
/// `from_json`, `strict_ints`) integer tokens outside i64, which serde_json would already have
/// made floats, as the compiled path wants (10.2). Columns count chars.
fn scan(text: &str, strict_ints: bool) -> Exec<()> {
    let b = text.as_bytes();
    let (mut line, mut col) = (1usize, 0usize);
    let mut depth = 0usize;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c & 0xC0 != 0x80 {
            col += 1;
        }
        match c {
            b'\n' => {
                line += 1;
                col = 0;
            }
            b'"' => {
                // Skip the string; serde_json reports anything wrong inside it.
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    let step = if b[i] == b'\\' { 2 } else { 1 };
                    for &byte in &b[i..(i + step).min(b.len())] {
                        if byte == b'\n' {
                            line += 1;
                            col = 0;
                        } else if byte & 0xC0 != 0x80 {
                            col += 1;
                        }
                    }
                    i += step;
                }
                col += 1;
            }
            b'[' | b'{' => {
                depth += 1;
                if depth > MAX_JSON_DEPTH {
                    return invalid(line, col, &format!("nested deeper than {MAX_JSON_DEPTH} levels"));
                }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            b'-' | b'0'..=b'9' => {
                let (start, start_col) = (i, col);
                while i + 1 < b.len() && matches!(b[i + 1], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-') {
                    i += 1;
                    col += 1;
                }
                let token = &text[start..=i];
                let digits = token.strip_prefix('-').unwrap_or(token);
                let integral = !digits.is_empty() && digits.bytes().all(|d| d.is_ascii_digit());
                if strict_ints && integral && token.parse::<i64>().is_err() {
                    // Valid JSON, but not V2 data: an id of 20 digits is common (10.2).
                    return value_error(format!("JSON at line {line} column {start_col} holds an integer beyond V2's 64-bit range (the JSON itself is fine): parse it in a @py block, as in @py(text) {{ import json; json.loads(text) }}, or have the number written as a string"));
                }
            }
            _ => {}
        }
        i += 1;
    }
    Ok(())
}

/// `from_json(text)` (5.10): integers that fit i64 → int, anything with `.`/`e`/`E` → float,
/// duplicate keys → the last value at the first key's position; `$v2` keys are plain data. One
/// leading byte-order mark is skipped, as RFC 8259 allows (a file a block read with Python's
/// `open()` keeps the one Windows tools write; `read_file` drops it).
pub fn parse(text: &str) -> Exec<Value> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    match one::<Parsed>(text) {
        Ok(Parsed { v, far: false }) => Ok(v),
        // What `scan` refuses comes first, wherever it is.
        read => scan(text, true).and(read.map(|p| p.v)),
    }
}

/// `args_json` of a compiled block's reverse call (15.9 step 3): the plain mode, except that an
/// integer outside i64 is a Float (10.1, 10.2) and nesting is held to 256 levels (10.5). The
/// error completes "args_json …".
pub fn parse_compiled(text: &str) -> Result<Value, String> {
    let invalid = |f: Flow| match f {
        Flow::Error(e) => format!("is not valid JSON: {}", e.message),
        _ => "is not valid JSON".to_string(),
    };
    scan(text, false).map_err(invalid)?;
    let j = one_value(text).map_err(invalid)?;
    fn depth(j: &serde_json::Value) -> usize {
        match j {
            serde_json::Value::Array(a) => 1 + a.iter().map(depth).max().unwrap_or(0),
            serde_json::Value::Object(o) => 1 + o.values().map(depth).max().unwrap_or(0),
            _ => 0,
        }
    }
    // The array of arguments itself is the first level.
    if depth(&j) > crate::codec::vep::MAX_DEPTH + 1 {
        return Err(format!("is nested deeper than {} levels", crate::codec::vep::MAX_DEPTH));
    }
    Ok(from_json(j))
}

/// Exactly one JSON value, after the byte scan.
fn one_value(text: &str) -> Exec<serde_json::Value> {
    one(text)
}

/// A V2 value made straight from the parser, as `from_json` makes it from a serde_json value
/// (9.2: no tree in between): an integer that fits i64 is an Int, any other number a Float.
struct Parsed {
    v: Value,
    /// One of its floats may be an integer outside i64.
    far: bool,
}

impl<'de> serde::Deserialize<'de> for Parsed {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Parsed, D::Error> {
        let keys = Keys::default();
        let v = Make { left: MAX_JSON_DEPTH, wire: false, keys: &keys }.deserialize(d)?;
        Ok(Parsed { v, far: keys.far.get() })
    }
}

/// The keys of the dicts being read: rows have the same ones, which are then made once.
#[derive(Default)]
pub struct Keys {
    kept: RefCell<Vec<Option<Rc<str>>>>,
    /// A float read may be an integer outside i64 (`Parsed`).
    far: Cell<bool>,
}

impl Keys {
    fn get(&self, k: &str) -> Rc<str> {
        let mut kept = self.kept.borrow_mut();
        if kept.is_empty() {
            kept.resize(64, None);
        }
        let b = k.as_bytes();
        let place = &mut kept[(b.len() * 7 + b.first().map_or(0, |&c| c as usize) + b.last().map_or(0, |&c| c as usize * 5)) % 64];
        match place {
            Some(known) if **known == *k => known.clone(),
            _ => place.insert(k.into()).clone(),
        }
    }
}

/// Reads one value.
#[derive(Clone, Copy)]
pub struct Make<'k> {
    /// The levels of lists and dicts it may still have.
    left: usize,
    /// From a worker: a `$v2` key is a tag, which only `Wire::decode` reads (10.3), so an error here.
    wire: bool,
    keys: &'k Keys,
}

impl<'k> Make<'k> {
    /// For the values of a frame (10.1): plain data only.
    pub fn wire(keys: &'k Keys) -> Make<'k> {
        Make { left: crate::codec::vep::MAX_DEPTH, wire: true, keys }
    }

    fn deeper<E: serde::de::Error>(self) -> Result<Self, E> {
        let left = self.left.checked_sub(1).ok_or_else(|| E::custom("nested too deep"))?;
        Ok(Make { left, ..self })
    }
}

impl<'de> DeserializeSeed<'de> for Make<'_> {
    type Value = Value;

    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Make<'_> {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_bool<E>(self, b: bool) -> Result<Value, E> {
        Ok(Value::Bool(b))
    }
    fn visit_i64<E>(self, n: i64) -> Result<Value, E> {
        Ok(Value::Int(n))
    }
    fn visit_u64<E: serde::de::Error>(self, n: u64) -> Result<Value, E> {
        i64::try_from(n).map_or_else(|_| self.visit_f64(n as f64), |i| Ok(Value::Int(i)))
    }
    fn visit_f64<E>(self, x: f64) -> Result<Value, E> {
        if x.abs() >= i64::MAX as f64 {
            self.keys.far.set(true);
        }
        Ok(Value::Float(x))
    }
    fn visit_str<E>(self, s: &str) -> Result<Value, E> {
        Ok(Value::Str(s.into()))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Value, A::Error> {
        let item = self.deeper()?;
        let mut items = Vec::with_capacity(a.size_hint().unwrap_or(0));
        while let Some(v) = a.next_element_seed(item)? {
            items.push(v);
        }
        Ok(Value::list(items))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Value, A::Error> {
        let item = self.deeper()?;
        let mut out = DictMap::new();
        // A key seen again keeps its first place with the last value (`DictMap::insert`).
        while let Some(k) = a.next_key_seed(Key(self.keys))? {
            if self.wire && &*k == "$v2" {
                return Err(serde::de::Error::custom("a tag"));
            }
            let v = a.next_value_seed(item)?;
            out.insert(k, v);
        }
        Ok(Value::dict(out))
    }
}

/// A key, straight into the `Rc<str>` a dict keeps.
pub struct Key<'k>(pub &'k Keys);

impl<'de> DeserializeSeed<'de> for Key<'_> {
    type Value = Rc<str>;

    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Rc<str>, D::Error> {
        d.deserialize_str(self)
    }
}

impl Visitor<'_> for Key<'_> {
    type Value = Rc<str>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a key")
    }
    fn visit_str<E>(self, s: &str) -> Result<Rc<str>, E> {
        Ok(self.0.get(s))
    }
}

/// Exactly one JSON value of type `T`.
fn one<T: serde::de::DeserializeOwned>(text: &str) -> Exec<T> {
    let mut de = serde_json::Deserializer::from_str(text);
    de.disable_recursion_limit();
    let mut values = de.into_iter::<T>();
    let parsed = match values.next() {
        Some(Ok(v)) => v,
        Some(Err(e)) => return serde_error(text, &e),
        // Nothing but whitespace (an empty file, a program that printed nothing).
        None => return value_error("invalid JSON: the text is empty"),
    };
    // Exactly one value: anything but JSON whitespace after it is an error.
    let end = values.byte_offset();
    let json_space = |c: char| matches!(c, ' ' | '\t' | '\n' | '\r');
    if let Some((k, _)) = text[end..].char_indices().find(|(_, c)| !json_space(*c)) {
        let before = &text[..end + k];
        let line = before.matches('\n').count() + 1;
        let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
        return invalid(line, col, "trailing characters");
    }
    Ok(parsed)
}

/// serde_json counts columns in bytes; V2 counts chars (2.2).
fn serde_error<T>(text: &str, e: &serde_json::Error) -> Exec<T> {
    let full = e.to_string();
    let what = full.rsplit_once(" at line ").map_or(full.as_str(), |(w, _)| w);
    let start = text.split_inclusive('\n').take(e.line().saturating_sub(1)).map(str::len).sum::<usize>();
    let mut end = (start + e.column()).min(text.len());
    while !text.is_char_boundary(end) {
        end += 1;
    }
    let col = text.get(start..end).map_or(e.column(), |s| s.chars().count());
    // `"\ud800"`: half of a surrogate pair, which serde_json words as a hex escape problem.
    let what = match what {
        "unexpected end of hex escape" | "lone leading surrogate in hex escape" => "a \\u escape of half a surrogate pair (\\ud800 to \\udfff) without its other half, which isn't text",
        w => w,
    };
    invalid(e.line(), col, what)
}

fn from_json(v: serde_json::Value) -> Value {
    match v {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Bool(b),
        serde_json::Value::Number(n) => match n.as_i64() {
            Some(i) => Value::Int(i),
            None => Value::Float(n.as_f64().unwrap_or(f64::NAN)),
        },
        serde_json::Value::String(s) => Value::Str(s.into()),
        serde_json::Value::Array(items) => Value::list(items.into_iter().map(from_json).collect()),
        serde_json::Value::Object(map) => {
            let mut out = DictMap::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.into(), from_json(v));
            }
            Value::dict(out)
        }
    }
}

/// `to_json(value, indent = null)` (5.10): compact, or pretty with `indent` spaces.
pub fn stringify(v: &Value, indent: Option<usize>) -> Exec<String> {
    let Some(n) = indent else {
        return match plain_text(v, false) {
            Some(text) => Ok(text),
            None => encoded(v, |e| serde_json::to_string(e)),
        };
    };
    let j = encoded(v, |e| serde_json::to_value(e))?;
    let mut out = String::new();
    pretty(&j, n, 0, &mut out)?;
    Ok(out)
}

/// What serde_json makes of `v` (9.2) with `make`, or the V2 error that stopped it.
fn encoded<T>(v: &Value, make: impl Fn(&Enc) -> serde_json::Result<T>) -> Exec<T> {
    let st = RefCell::new(EncState { path: Vec::new(), open: Vec::new(), err: None });
    match make(&Enc { v, st: &st }) {
        Ok(made) => Ok(made),
        Err(_) => match st.into_inner().err {
            Some(f) => Err(f),
            None => value_error("to_json() failed"),
        },
    }
}

/// `v` as compact JSON when it is plain data. None when something in it can't be written, or for a worker (`wire`) needs a tag
/// (10.3): the slower way then says what and where.
pub fn plain_text(v: &Value, wire: bool) -> Option<String> {
    let left = if wire { crate::codec::vep::MAX_DEPTH } else { MAX_JSON_DEPTH };
    serde_json::to_string(&Plain { v, left, wire, up: None }).ok()
}

/// A value written with no word on what is wrong in it.
struct Plain<'a> {
    v: &'a Value,
    left: usize,
    wire: bool,
    /// The list or dict it is in: one inside itself is an error.
    up: Option<&'a Plain<'a>>,
}

impl Plain<'_> {
    /// The number of levels left inside this list or dict.
    fn open<E: serde::ser::Error>(&self) -> Result<usize, E> {
        let at = |p: &Plain| match p.v {
            Value::List(l) => l.addr(),
            Value::Dict(d) => d.addr(),
            _ => 0,
        };
        let mut up = self.up;
        while let Some(p) = up {
            if at(p) == at(self) {
                return Err(E::custom("inside itself"));
            }
            up = p.up;
        }
        self.left.checked_sub(1).ok_or_else(|| E::custom("nested too deep"))
    }
}

impl serde::Serialize for Plain<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.v {
            Value::Null => s.serialize_unit(),
            Value::Bool(b) => s.serialize_bool(*b),
            Value::Int(n) if !self.wire || crate::codec::vep::safe_int(*n) => s.serialize_i64(*n),
            Value::Float(x) if x.is_finite() => s.serialize_f64(*x),
            Value::Str(text) => s.serialize_str(text),
            // Nothing runs while the borrows are held.
            Value::List(l) => {
                let left = self.open()?;
                let items = l.borrow();
                let mut seq = s.serialize_seq(Some(items.len()))?;
                for v in items.iter() {
                    seq.serialize_element(&Plain { v, left, wire: self.wire, up: Some(self) })?;
                }
                seq.end()
            }
            Value::Dict(d) => {
                let left = self.open()?;
                let entries = d.borrow();
                let mut map = s.serialize_map(Some(entries.len()))?;
                for (k, v) in entries.iter() {
                    if self.wire && &**k == "$v2" {
                        return Err(serde::ser::Error::custom("a tag's key"));
                    }
                    map.serialize_entry(&**k, &Plain { v, left, wire: self.wire, up: Some(self) })?;
                }
                map.end()
            }
            _ => Err(serde::ser::Error::custom("not plain data")),
        }
    }
}

/// The encoder's path, open containers and the V2 error that stopped it.
struct EncState {
    path: Vec<Step>,
    open: Vec<usize>,
    err: Option<Flow>,
}

/// A value for serde_json to write, with V2's checks, paths and errors: the error is kept in `st`
/// while serde_json is told only that it failed.
struct Enc<'a> {
    v: &'a Value,
    st: &'a RefCell<EncState>,
}

impl Enc<'_> {
    fn fail<E: serde::ser::Error>(&self, r: Exec<()>) -> Result<(), E> {
        match r {
            Ok(()) => Ok(()),
            Err(f) => {
                self.st.borrow_mut().err = Some(f);
                Err(E::custom("v2"))
            }
        }
    }

    /// Into the list or dict at `addr` (`enter`).
    fn open<E: serde::ser::Error>(&self, addr: usize, kind: &str) -> Result<(), E> {
        let r = enter(addr, kind, &mut self.st.borrow_mut().open);
        self.fail(r)
    }

    /// A list. Its own function, as `dict` is, so the frames of deep values stay small.
    fn list<S: serde::Serializer>(&self, l: &List, s: S) -> Result<S::Ok, S::Error> {
        let st = self.st;
        self.open(l.addr(), "list")?;
        // Clone the items out: no borrow is held while encoding (5.11 borrow rule).
        let items = l.borrow().clone();
        let mut seq = s.serialize_seq(Some(items.len()))?;
        for (i, x) in items.iter().enumerate() {
            st.borrow_mut().path.push(Step::Index(i));
            seq.serialize_element(&Enc { v: x, st })?;
            st.borrow_mut().path.pop();
        }
        st.borrow_mut().open.pop();
        seq.end()
    }

    fn dict<S: serde::Serializer>(&self, d: &Dict, s: S) -> Result<S::Ok, S::Error> {
        let st = self.st;
        self.open(d.addr(), "dict")?;
        let entries: Vec<(Rc<str>, Value)> = d.borrow().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let mut map = s.serialize_map(Some(entries.len()))?;
        for (k, x) in &entries {
            st.borrow_mut().path.push(Step::Key(k.clone()));
            map.serialize_entry(&**k, &Enc { v: x, st })?;
            st.borrow_mut().path.pop();
        }
        st.borrow_mut().open.pop();
        map.end()
    }
}

impl serde::Serialize for Enc<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let st = self.st;
        match self.v {
            Value::Null => s.serialize_unit(),
            Value::Bool(b) => s.serialize_bool(*b),
            Value::Int(n) => s.serialize_i64(*n),
            Value::Float(x) if x.is_finite() => s.serialize_f64(*x),
            Value::Str(text) => s.serialize_str(text),
            Value::List(l) => self.list(l, s),
            Value::Dict(d) => self.dict(d, s),
            Value::Handle(h) => {
                let r = handle_not_json(h, &st.borrow().path);
                self.fail(r).and_then(|()| unreachable!("handle_not_json fails"))
            }
            other => {
                let r = not_json(other, &st.borrow().path);
                self.fail(r).and_then(|()| unreachable!("not_json fails"))
            }
        }
    }
}

/// A newline and `indent * level` spaces; the size is checked and reserved first, as for `*`
/// repetition (5.3).
fn pad(out: &mut String, indent: usize, level: usize) -> Exec<()> {
    let n = indent.checked_mul(level).and_then(|n| n.checked_add(1));
    match n {
        Some(n) if out.try_reserve(n).is_ok() => {
            out.push('\n');
            out.extend(std::iter::repeat_n(' ', n - 1));
            Ok(())
        }
        _ => value_error("to_json() result too large"),
    }
}

/// Like `JSON.stringify(v, null, n)` and Python's `json.dumps(v, indent=n)`: one item per line,
/// `": "` after keys, empty containers as `[]` / `{}`.
fn pretty(j: &serde_json::Value, indent: usize, level: usize, out: &mut String) -> Exec<()> {
    match j {
        serde_json::Value::Array(items) if !items.is_empty() => {
            out.push('[');
            for (i, x) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                pad(out, indent, level + 1)?;
                pretty(x, indent, level + 1, out)?;
            }
            pad(out, indent, level)?;
            out.push(']');
        }
        serde_json::Value::Object(map) if !map.is_empty() => {
            out.push('{');
            for (i, (k, x)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                pad(out, indent, level + 1)?;
                out.push_str(&serde_json::Value::String(k.clone()).to_string());
                out.push_str(": ");
                pretty(x, indent, level + 1, out)?;
            }
            pad(out, indent, level)?;
            out.push('}');
        }
        other => out.push_str(&other.to_string()),
    }
    Ok(())
}

/// One step of the path to a value, for messages: `[2]`, `["name"]`.
enum Step {
    Index(usize),
    Key(Rc<str>),
}

/// A value JSON has no form for, with what to do instead as the error's hint (5.10).
#[cold]
#[inline(never)]
fn not_json<T>(v: &Value, path: &[Step]) -> Exec<T> {
    let what = match v {
        Value::Float(x) => format!("the float {}", float_str(*x)),
        other => other.type_name().to_string(),
    };
    let hint = match v {
        Value::Float(_) => "JSON has no NaN or infinity: store null instead (x != x is true for NaN), or write it with Python's json in a block, as in @py(v) { __import__(\"json\").dumps(v) }",
        Value::Bytes(_) => "JSON holds text, not bytes: store b.hex(), or b.decode() for UTF-8 text, or base64 from a block, as in @py(b) { __import__(\"base64\").b64encode(b).decode() }",
        Value::Func(_) => "a function isn't data: store what it returns, or leave it out",
        // An error value, the one other kind that comes here.
        _ => "an error isn't data: store its fields, as in {type: e.type, message: e.message}",
    };
    let err = not_json_hint::<T>(&what, path, "");
    if let Err(Flow::Error(e)) = &err {
        let _ = e.hint.set(hint.into());
    }
    err
}

/// A handle, which isn't JSON: `to_data` first, or the block for a type it can't convert. Out of
/// line, so `Enc`'s frame stays small for deep values.
#[cold]
#[inline(never)]
fn handle_not_json<T>(h: &crate::engines::handles::HandleRef, path: &[Step]) -> Exec<T> {
    let how = if h.is_native() {
        format!(" ({}; a native pointer isn't data)", crate::engines::handles::NATIVE_OPS)
    } else {
        h.plain_way().map_or_else(|| " (use to_data(h) first)".to_string(), |w| format!(" ({w})"))
    };
    not_json_hint("handle", path, &how)
}

fn not_json_hint<T>(what: &str, path: &[Step], hint: &str) -> Exec<T> {
    let mut at = String::new();
    for p in path {
        match p {
            Step::Index(i) => at.push_str(&format!("[{i}]")),
            Step::Key(k) => {
                at.push('[');
                quoted(k, &mut at);
                at.push(']');
            }
        }
    }
    let at = if at.is_empty() { at } else { format!(" at {at}") };
    type_error(format!("cannot convert {what} to JSON{at}{hint}"))
}

/// A container about to be encoded: a cycle or nesting past 1,000 levels is a ValueError.
fn enter(addr: usize, kind: &str, open: &mut Vec<usize>) -> Exec<()> {
    if open.contains(&addr) {
        return value_error(format!("cannot convert a cyclic {kind} to JSON"));
    }
    if open.len() >= MAX_JSON_DEPTH {
        return value_error(format!("cannot convert to JSON: nested deeper than {MAX_JSON_DEPTH} levels"));
    }
    open.push(addr);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::error::Flow;

    fn parsed(text: &str) -> String {
        match parse(text) {
            Ok(v) => format!("{v:?}"),
            Err(Flow::Error(e)) => e.message.to_string(),
            Err(_) => "flow".into(),
        }
    }

    fn json(v: &Value) -> String {
        stringify(v, None).unwrap_or_else(|f| match f {
            Flow::Error(e) => e.message.to_string(),
            _ => "flow".into(),
        })
    }

    #[test]
    fn numbers_keep_their_kind() {
        assert_eq!(parsed("1"), "1");
        assert_eq!(parsed("1.0"), "1.0");
        assert_eq!(parsed("1e2"), "100.0");
        assert_eq!(parsed("-0"), "-0.0");
        assert_eq!(parsed("9223372036854775807"), "9223372036854775807");
        assert_eq!(parsed("-9223372036854775808"), "-9223372036854775808");
        let big = "holds an integer beyond V2's 64-bit range (the JSON itself is fine): parse it in a @py block, as in @py(text) { import json; json.loads(text) }, or have the number written as a string";
        assert_eq!(parsed("9223372036854775808"), format!("JSON at line 1 column 1 {big}"));
        assert_eq!(parsed("[1,\n  -99999999999999999999]"), format!("JSON at line 2 column 3 {big}"));
        assert_eq!(json(&Value::Float(2.0)), "2.0");
        assert_eq!(json(&Value::Float(-0.0)), "-0.0");
        assert_eq!(json(&Value::Float(1e21)), "1e+21");
        assert_eq!(json(&Value::Int(i64::MIN)), "-9223372036854775808");
    }

    #[test]
    fn strings_objects_and_errors() {
        assert_eq!(json(&parse(r#""\r\n \u0000""#).ok().unwrap()), r#""\r\n \u0000""#);
        assert_eq!(parsed(r#""\uD800""#).split(':').next().unwrap(), "invalid JSON at line 1 column 8");
        let d = parse(r#"{"b": 1, "a": 2, "b": 3, "$v2": "plain"}"#).ok().unwrap();
        assert_eq!(json(&d), r#"{"b":3,"a":2,"$v2":"plain"}"#);
        assert_eq!(parsed("[1, 2"), "invalid JSON at line 1 column 5: EOF while parsing a list");
        assert_eq!(parsed("1 2"), "invalid JSON at line 1 column 3: trailing characters");
        assert_eq!(parsed(""), "invalid JSON: the text is empty");
        assert_eq!(parsed("\n\n   "), "invalid JSON: the text is empty");
        assert!(parsed(r#""\uD800""#).ends_with("without its other half, which isn't text"), "{}", parsed(r#""\uD800""#));
        // Columns count chars, also in serde_json's own errors.
        assert_eq!(parsed("{\"ключ\": tru}"), "invalid JSON at line 1 column 13: expected ident");
        assert_eq!(parsed("[\"é\""), "invalid JSON at line 1 column 4: EOF while parsing a list");
        // Only JSON whitespace may follow the value.
        for t in ["[1]\u{3000}", "[1]\u{b}", "\"s\"\u{a0}", "{}\u{85}"] {
            assert!(parsed(t).ends_with("trailing characters"), "{t:?}");
        }
        assert_eq!(parsed("[1]\n\t\r "), "<list of 1>");
        let huge = stringify(&Value::list(vec![Value::Int(1)]), Some(usize::MAX / 2));
        assert!(matches!(huge, Err(Flow::Error(e)) if &*e.message == "to_json() result too large"));
        // 1,000 levels are allowed; parsing them recurses, so use a stack like the interpreter's.
        let deep = std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn(|| parse(&format!("{}{}", "[".repeat(1000), "]".repeat(1000))).is_ok())
            .unwrap()
            .join()
            .unwrap();
        assert!(deep);
        assert_eq!(parsed(&"[".repeat(1001)), "invalid JSON at line 1 column 1001: nested deeper than 1000 levels");
        assert_eq!(parsed(r#"["[[[[", "]]]"]"#), r#"<list of 2>"#);
    }

    #[test]
    fn stringify_rejects_what_json_cannot_hold() {
        let l = Value::list(vec![Value::Int(1), Value::dict(DictMap::from_iter([("k".into(), Value::Bytes(Rc::from(&b"x"[..])))]))]);
        assert_eq!(json(&l), r#"cannot convert bytes to JSON at [1]["k"]"#);
        assert_eq!(json(&Value::Float(f64::NAN)), "cannot convert the float nan to JSON");
        let cyc = Value::list(vec![]);
        if let Value::List(inner) = &cyc {
            inner.borrow_mut().push(cyc.clone());
        }
        assert_eq!(json(&cyc), "cannot convert a cyclic list to JSON");
        if let Value::List(inner) = &cyc {
            inner.borrow_mut().clear();
        }
        let pretty = stringify(&parse(r#"{"a": [1, {}], "b": []}"#).ok().unwrap(), Some(2)).ok().unwrap();
        assert_eq!(pretty, "{\n  \"a\": [\n    1,\n    {}\n  ],\n  \"b\": []\n}");
    }

    #[test]
    fn an_indent_refuses_what_the_compact_form_does() {
        fn check() {
            let error = |v: &Value, indent| match stringify(v, indent) {
                Err(Flow::Error(e)) => (e.message.to_string(), e.hint.get().map(|h| h.to_string())),
                _ => panic!("no error"),
            };
            let at = |v: Value| Value::list(vec![Value::Int(1), Value::dict(DictMap::from_iter([("k".into(), v)]))]);
            let nested = |n: usize| (1..n).fold(Value::list(vec![]), |v, _| Value::list(vec![v]));
            let cyc = Value::list(vec![]);
            if let Value::List(inner) = &cyc {
                inner.borrow_mut().push(at(cyc.clone()));
            }
            for (v, message) in [
                (at(Value::Float(f64::NEG_INFINITY)), r#"cannot convert the float -inf to JSON at [1]["k"]"#),
                (at(Value::Bytes(Rc::from(&b"x"[..]))), r#"cannot convert bytes to JSON at [1]["k"]"#),
                (cyc.clone(), "cannot convert a cyclic list to JSON"),
                (nested(1001), "cannot convert to JSON: nested deeper than 1000 levels"),
            ] {
                assert_eq!(error(&v, Some(2)).0, message);
                assert_eq!(error(&v, Some(2)), error(&v, None));
            }
            if let Value::List(inner) = &cyc {
                inner.borrow_mut().clear();
            }
            assert_eq!(stringify(&nested(1000), Some(1)).ok().unwrap().lines().count(), 1999);
        }
        // Encoding 1,000 levels recurses, and the deepest call can ask for it: on the eighth that
        // the stack guard keeps (5.9) of the smallest interpreter stack, 16 MB.
        std::thread::Builder::new().stack_size(2 << 20).spawn(check).unwrap().join().unwrap();
    }

    #[test]
    fn one_leading_byte_order_mark_is_skipped() {
        // RFC 8259 lets a parser ignore it, and read_file drops it (5.10); columns count after it.
        assert_eq!(parsed("\u{feff}[1]"), "<list of 1>");
        assert_eq!(parsed("\u{feff}[1, x]"), "invalid JSON at line 1 column 5: expected value");
        assert_eq!(parsed("\u{feff}\u{feff}[1]"), "invalid JSON at line 1 column 1: expected value");
        assert_eq!(parsed(" \u{feff}[1]"), "invalid JSON at line 1 column 2: expected value");
        assert_eq!(parsed("\u{feff}"), "invalid JSON: the text is empty");
    }

    #[test]
    fn what_json_cannot_hold_says_what_to_store() {
        // 5.10, round 17: each kind's hint, the message as it was.
        let hint = |v: Value| match stringify(&v, None) {
            Err(Flow::Error(e)) => (e.message.to_string(), e.hint.get().map(|h| h.to_string()).unwrap_or_default()),
            _ => panic!("no error"),
        };
        let float = "JSON has no NaN or infinity: store null instead (x != x is true for NaN), or write it with Python's json in a block, as in @py(v) { __import__(\"json\").dumps(v) }";
        for (x, shown) in [(f64::NAN, "nan"), (f64::INFINITY, "inf"), (f64::NEG_INFINITY, "-inf")] {
            assert_eq!(hint(Value::list(vec![Value::Float(x)])), (format!("cannot convert the float {shown} to JSON at [0]"), float.to_string()));
        }
        let (_, h) = hint(Value::Bytes(Rc::from(&b"x"[..])));
        assert!(h.starts_with("JSON holds text, not bytes: store b.hex(), or b.decode() for UTF-8 text"), "{h}");
        let (_, h) = hint(Value::Error(Rc::new(crate::runtime::error::ErrorValue::new("ValueError", "bad"))));
        assert_eq!(h, "an error isn't data: store its fields, as in {type: e.type, message: e.message}");
    }
}
