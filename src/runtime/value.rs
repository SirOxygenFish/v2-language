//! Values (INTERNALS 5.1) and their canonical text (5.10 `str`).

use std::cell::{Cell, OnceCell, RefCell};
use std::fmt;
use std::ops::Deref;
use std::rc::{Rc, Weak};

use super::builtins::BuiltinDef;
use super::env::Env;
use super::error::ErrorValue;
use crate::engines::handles::HandleRef;
use crate::syntax::ast::{EngineImport, FuncDecl, UnitId};

/// A V2 value. Cloning is O(1): lists and dicts are shared, everything else is immutable (5.1).
/// Its tag is a word: a value is copied word by word right after it is made, and a word read back
/// from a tag written as one byte waits until the byte is in memory.
#[derive(Clone, Default)]
#[repr(u64)]
pub enum Value {
    #[default]
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Str),
    Bytes(Rc<[u8]>),
    List(List),
    Dict(Dict),
    Func(Func),
    /// An object that lives in a worker (ch. 11).
    Handle(Rc<HandleRef>),
    Error(Rc<ErrorValue>),
}

/// Something callable (5.1). `repr(u64)`: machine code reads a closure's fields (stencils.c `FN_DECL`).
#[repr(u64)]
pub enum Callable {
    /// A `func` (named or anonymous) with the frame it closes over. `name` is the function's
    /// name, or `func@main.v2:12` (5.7).
    Closure { decl: Rc<FuncDecl>, env: Env, name: Rc<str> },
    Builtin(&'static BuiltinDef),
    /// A bridged export: `name` in the worker's unit `unit` (the wire unit id) (13.4).
    Proxy { session: usize, unit: Rc<str>, name: Rc<str> },
    /// An inner `@import`'s route stub passed back before its route resolved (11.8, 13.6).
    Route { route: usize, name: Rc<str> },
    /// A name bound by an `import` that waited: `local` in `import`, the blocks reached by that
    /// statement, and what it turned out to be once its language started (12.7).
    Waiting { import: Rc<EngineImport>, local: Rc<str>, seen: Rc<[UnitId]>, resolved: OnceCell<Value> },
    /// An `extern` function (16.1), or from 2.3 a compiled block's export (15.8).
    Native(Rc<crate::ffi::call::NativeFn>),
    /// In a built program's runtime (23.6): a function of the compiled program.
    Carried(crate::build::carried::CarriedFn),
}

/// What a V2 function declares: each parameter's name and whether it has a default, its rest
/// parameter, and whether it is a `func` with a name. What a worker's stub and the hints for
/// its calls need (11.8, DOCS 8.2).
pub struct Params<'a> {
    pub params: Vec<(&'a str, bool)>,
    pub rest: Option<&'a str>,
    pub named: bool,
}

impl Callable {
    pub fn name(&self) -> &str {
        match self {
            Callable::Closure { name, .. } | Callable::Proxy { name, .. } | Callable::Route { name, .. } => name,
            Callable::Waiting { local, .. } => local,
            Callable::Builtin(def) => def.name,
            Callable::Native(f) => &f.sig.name,
            Callable::Carried(c) => &c.name,
        }
    }

    /// A V2 function's own parameters; `None` for a builtin and for another language's.
    pub fn sig(&self) -> Option<Params<'_>> {
        match self {
            Callable::Closure { decl, .. } => Some(Params {
                params: decl.params.iter().map(|(n, d)| (&*n.text, d.is_some())).collect(),
                rest: decl.rest.as_ref().map(|r| &*r.text),
                named: decl.name.is_some(),
            }),
            // An anonymous function's name is `func@main.v2:12` (5.7).
            Callable::Carried(c) if !c.builtin => Some(Params {
                params: c.params.iter().map(|(n, d)| (&**n, *d)).collect(),
                rest: c.rest.as_deref(),
                named: !c.name.contains('@'),
            }),
            _ => None,
        }
    }
}

// -- Strings and dict entries ---------------------------------------------------------------------

/// A str (5.1): immutable to V2 code, so a clone shares it. Most are an `Rc<str>`, one allocation;
/// one that `s += piece` grew keeps a `String`'s spare room instead, so the next append goes in
/// place when nothing else holds it (5.3).
#[derive(Clone)]
pub struct Str(Repr);

#[derive(Clone)]
enum Repr {
    Fixed(Rc<str>),
    Growing(Rc<Grown>),
}

/// The text of a string `s += piece` grew, and its count of chars, kept as it grows: `len()` of
/// it never walks the text or makes a char cache entry, whose `Weak` would make the next append
/// copy the string (5.4).
pub struct Grown {
    text: String,
    chars: usize,
}

/// Where machine code finds a grown string's text and count of chars (jit/mod.rs `GrownLayout`): a
/// `String` is laid out as a `Vec` is (`vec`), which is checked.
pub fn grown_layout(vec: crate::runtime::jit::VecWords) -> Option<crate::runtime::jit::GrownLayout> {
    let mut text = String::with_capacity(100);
    text.push_str("ab");
    if std::mem::size_of::<String>() != 24 {
        return None;
    }
    // SAFETY: a `String` is three words (checked); they are read, not interpreted.
    let w: [usize; 3] = unsafe { std::mem::transmute_copy(&text) };
    if w[vec.ptr / 8] != text.as_ptr() as usize || w[vec.len / 8] != 2 || w[vec.cap / 8] != text.capacity() {
        return None;
    }
    let at = 16 + std::mem::offset_of!(Grown, text);
    Some(crate::runtime::jit::GrownLayout { ptr: at + vec.ptr, len: at + vec.len, cap: at + vec.cap, chars: 16 + std::mem::offset_of!(Grown, chars) })
}

/// What the char cache (5.4) holds of a string: it keeps the allocation, so the address can't be
/// reused while the entry lives, and it stops `append` from changing the text under the entry.
pub enum WeakStr {
    Fixed(Weak<str>),
    Growing(Weak<Grown>),
}

impl WeakStr {
    pub fn addr(&self) -> usize {
        match self {
            WeakStr::Fixed(w) => Weak::as_ptr(w) as *const u8 as usize,
            WeakStr::Growing(w) => Weak::as_ptr(w) as usize,
        }
    }

    pub fn alive(&self) -> bool {
        match self {
            WeakStr::Fixed(w) => w.strong_count() > 0,
            WeakStr::Growing(w) => w.strong_count() > 0,
        }
    }
}

/// The kinds' names, by a value's place in `Value` (`type(x)`).
const KIND_NAMES: [&str; 11] = ["null", "bool", "int", "float", "str", "bytes", "list", "dict", "func", "handle", "error"];

thread_local! {
    /// The strings of one ASCII character, each made once (`Str::char`): as values, for machine code.
    static CHARS: [Value; 128] = std::array::from_fn(|i| Value::str(&(i as u8 as char).to_string()));
    static KINDS: [Value; 11] = KIND_NAMES.map(Value::str);
}

impl Str {
    /// This thread's table of them.
    pub fn chars() -> *const Value {
        CHARS.with(|t| t.as_ptr())
    }

    /// A string of one character: `s[i]`, a step of `for c in s`.
    #[inline]
    pub fn char(c: char) -> Str {
        if c.is_ascii() {
            CHARS.with(|t| match &t[c as usize] {
                Value::Str(s) => s.clone(),
                _ => unreachable!("a table of strings"),
            })
        } else {
            Str::from(&*c.encode_utf8(&mut [0; 4]))
        }
    }

    /// `parts` one after the other, `len` bytes in all, in one allocation.
    pub fn of_parts<'a>(len: usize, parts: impl IntoIterator<Item = &'a str>) -> Str {
        let mut text = Rc::<[u8]>::new_uninit_slice(len);
        let mut left = Rc::get_mut(&mut text).expect("a new one");
        for p in parts {
            let (to, rest) = left.split_at_mut(p.len());
            to.write_copy_of_slice(p.as_bytes());
            left = rest;
        }
        assert!(left.is_empty(), "parts of another length");
        // SAFETY: every byte is written, and texts one after the other are UTF-8.
        unsafe { Str::written(text) }
    }

    /// `part`, which isn't empty, `count` times in one allocation.
    pub fn repeated(part: &str, count: usize) -> Str {
        let part = part.as_bytes();
        let mut text = Rc::<[u8]>::new_uninit_slice(part.len() * count);
        let to = Rc::get_mut(&mut text).expect("a new one");
        if let [one] = part {
            to.fill(std::mem::MaybeUninit::new(*one));
        } else {
            to[..part.len()].write_copy_of_slice(part);
            let mut done = part.len();
            while done < to.len() {
                let more = done.min(to.len() - done);
                to.copy_within(..more, done);
                done += more;
            }
        }
        // SAFETY: every byte is written: `part` over and over.
        unsafe { Str::written(text) }
    }

    /// SAFETY: every byte of `text` is written, and they are UTF-8.
    unsafe fn written(text: Rc<[std::mem::MaybeUninit<u8>]>) -> Str {
        Str(Repr::Fixed(unsafe { Rc::from_raw(Rc::into_raw(text.assume_init()) as *const str) }))
    }

    /// Identity: the char cache (5.4) and the collector's weights (5.1) key on it.
    pub fn addr(&self) -> usize {
        match &self.0 {
            Repr::Fixed(s) => Rc::as_ptr(s) as *const u8 as usize,
            Repr::Growing(s) => Rc::as_ptr(s) as usize,
        }
    }

    pub fn ptr_eq(a: &Str, b: &Str) -> bool {
        a.addr() == b.addr()
    }

    pub fn strong_count(&self) -> usize {
        match &self.0 {
            Repr::Fixed(s) => Rc::strong_count(s),
            Repr::Growing(s) => Rc::strong_count(s),
        }
    }

    pub fn downgrade(&self) -> WeakStr {
        match &self.0 {
            Repr::Fixed(s) => WeakStr::Fixed(Rc::downgrade(s)),
            Repr::Growing(s) => WeakStr::Growing(Rc::downgrade(s)),
        }
    }

    /// `self + piece` into `self`: in place when this string grew before and nothing else holds
    /// it, not even the char cache; else into a new one, so other holders keep the old text.
    pub fn append(&mut self, piece: &str) {
        let added = piece.chars().count();
        if let Repr::Growing(g) = &mut self.0 {
            if let Some(g) = Rc::get_mut(g) {
                g.text.push_str(piece);
                g.chars += added;
                return;
            }
        }
        let chars = self.grown_chars().unwrap_or_else(|| self.chars().count()) + added;
        let mut text = String::with_capacity(self.len() + piece.len());
        text.push_str(self);
        text.push_str(piece);
        self.0 = Repr::Growing(Rc::new(Grown { text, chars }));
    }

    /// The count of chars of a string `s += piece` grew, which it keeps; `None` for others.
    pub fn grown_chars(&self) -> Option<usize> {
        match &self.0 {
            Repr::Fixed(_) => None,
            Repr::Growing(g) => Some(g.chars),
        }
    }
}

impl Deref for Str {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        match &self.0 {
            Repr::Fixed(s) => s,
            Repr::Growing(g) => &g.text,
        }
    }
}

impl PartialEq for Str {
    fn eq(&self, other: &Str) -> bool {
        **self == **other
    }
}

impl Eq for Str {}

impl PartialOrd for Str {
    fn partial_cmp(&self, other: &Str) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Str {
    fn cmp(&self, other: &Str) -> std::cmp::Ordering {
        (**self).cmp(&**other)
    }
}

impl From<Rc<str>> for Str {
    fn from(s: Rc<str>) -> Str {
        Str(Repr::Fixed(s))
    }
}

impl From<&str> for Str {
    fn from(s: &str) -> Str {
        Str(Repr::Fixed(s.into()))
    }
}

/// A long one stays where it is: a copy would take its time, and its memory twice.
impl From<String> for Str {
    fn from(mut s: String) -> Str {
        if s.len() < LONG {
            return Str(Repr::Fixed(s.into()));
        }
        // (malloc maps a big block by itself, its data 16 bytes into a page, until one of that size is let go of whole.
        // One cut to its text never is, and each of many would be mapped anew, so an empty one is.)
        if s.as_ptr() as usize % 4096 == 16 {
            let mut whole = String::new();
            let _ = whole.try_reserve_exact(s.capacity());
            drop(std::hint::black_box(whole));
        }
        s.shrink_to_fit();
        let chars = s.chars().count();
        Str(Repr::Growing(Rc::new(Grown { text: s, chars })))
    }
}

/// From this many bytes on.
const LONG: usize = 1 << 14;

/// A dict key or an error's text: shared when it is an `Rc<str>` already.
impl From<&Str> for Rc<str> {
    fn from(s: &Str) -> Rc<str> {
        match &s.0 {
            Repr::Fixed(s) => s.clone(),
            Repr::Growing(g) => Rc::from(g.text.as_str()),
        }
    }
}

impl fmt::Display for Str {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&**self, f)
    }
}

impl fmt::Debug for Str {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

/// A dict's entries: string keys in insertion order (5.1). `remove` leaves a hole instead of
/// moving every later entry, and the holes go once they outnumber the entries, so it is O(1)
/// amortized. A new key, or one removed and put back, goes at the end.
#[derive(Clone, Default)]
pub struct DictMap {
    /// The entries in order; `None` is a removed one.
    slots: Vec<Option<(Rc<str>, Value)>>,
    /// Where each key is in `slots` once there are more than `SMALL` of them; a small dict's keys
    /// are found by walking `slots`, and it has no index (boxed, so that it takes a word).
    index: Option<Box<Index>>,
    len: usize,
    /// Whether a key with a dict method's name was ever put in: `d.get(…)` calls that key first.
    named: bool,
}

/// The keys of a dict literal, all constant and different, `SMALL` at most: its dicts are made in one go.
pub struct Keys {
    keys: Box<[Rc<str>]>,
    named: bool,
}

impl Keys {
    pub fn new(keys: Vec<Rc<str>>) -> Option<Keys> {
        let fits = keys.len() <= SMALL && keys.iter().enumerate().all(|(i, k)| !keys[..i].contains(k));
        let named = keys.iter().any(|k| super::methods::is_dict_method(k));
        fits.then(|| Keys { keys: keys.into(), named })
    }

    pub fn dict(&self, values: impl Iterator<Item = Value>) -> DictMap {
        let slots: Vec<_> = self.keys.iter().cloned().zip(values).map(Some).collect();
        DictMap { len: slots.len(), slots, index: None, named: self.named }
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }
}

/// A big dict's keys: a table of a power of two places, each a key's hash and its slot + 1, a key
/// in the first free place from its hash on. A place is `FREE` or `GONE` (its key was removed).
#[derive(Clone)]
struct Index {
    places: Vec<(u32, u32)>,
    /// The places that aren't free: at most two thirds.
    used: usize,
}

const FREE: u32 = 0;
const GONE: u32 = u32::MAX;

/// Up to this many slots a dict has no `index`.
const SMALL: usize = 8;

impl Index {
    /// Room for `n` keys and as many again.
    fn new(n: usize) -> Index {
        Index { places: vec![(0, FREE); (n * 3).next_power_of_two()], used: 0 }
    }

    /// `k`'s place and slot, or the place for it: the first one its search met whose key was removed, else the
    /// free one where it ended. (One key put in and removed over and over would leave a row of places to pass.)
    #[inline]
    fn find(&self, h: u32, k: &str, slots: &[Option<(Rc<str>, Value)>]) -> Result<(usize, usize), usize> {
        let last = self.places.len() - 1;
        let mut at = h as usize & last;
        let mut gone = None;
        loop {
            let (hash, slot) = self.places[at];
            if slot == FREE {
                return Err(gone.unwrap_or(at));
            }
            if slot == GONE {
                gone = gone.or(Some(at));
            } else if hash == h && matches!(&slots[slot as usize - 1], Some((key, _)) if std::ptr::eq(&**key, k) || **key == *k) {
                return Ok((at, slot as usize - 1));
            }
            at = (at + 1) & last;
        }
    }

    /// A key that isn't in, at the place `at` that `find` gave.
    #[inline]
    fn put(&mut self, at: usize, h: u32, slot: usize) {
        self.used += usize::from(self.places[at].1 == FREE);
        self.places[at] = (h, u32::try_from(slot + 1).ok().filter(|&s| s != GONE).expect("a dict of under 4 billion entries"));
        if self.used * 3 > self.places.len() * 2 {
            self.grow();
        }
    }

    /// Room for the keys still in: the removed ones' places don't count, so a key put in and
    /// removed over and over makes it no bigger.
    #[cold]
    fn grow(&mut self) {
        let keys = || self.places.iter().filter(|p| p.1 != FREE && p.1 != GONE);
        let mut new = Index::new(keys().count());
        for &(h, slot) in keys() {
            new.add(h, slot);
        }
        *self = new;
    }

    fn add(&mut self, h: u32, slot: u32) {
        let last = self.places.len() - 1;
        let mut at = h as usize & last;
        while self.places[at].1 != FREE {
            at = (at + 1) & last;
        }
        self.places[at] = (h, slot);
        self.used += 1;
    }
}

/// A key's hash: 8 bytes at a time, folded by a 128-bit multiplication, from two secrets made at
/// start, so keys that come from outside (JSON) can't be chosen to collide.
#[inline]
fn hash(k: &str) -> u32 {
    static SECRETS: std::sync::OnceLock<[u64; 2]> = std::sync::OnceLock::new();
    let [mut h, by] = *SECRETS.get_or_init(|| {
        use std::hash::BuildHasher;
        let random = std::hash::RandomState::new();
        [random.hash_one(1), random.hash_one(2) | 1]
    });
    let mut fold = |x: u64| {
        let m = u128::from(h ^ x) * u128::from(by);
        h = m as u64 ^ (m >> 64) as u64;
    };
    let bytes = k.as_bytes();
    let n = bytes.len();
    let word = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"));
    let half = |at: usize| u64::from(u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes")));
    // The last bytes read with some before them, not copied to a word of their own: read back at
    // once, it would wait for them.
    match n {
        0 => {}
        1..=3 => fold(u64::from(bytes[0]) << 16 | u64::from(bytes[n / 2]) << 8 | u64::from(bytes[n - 1])),
        4..=7 => fold(half(0) << 32 | half(n - 4)),
        _ => {
            for at in (0..n - 8).step_by(8) {
                fold(word(at));
            }
            fold(word(n - 8));
        }
    }
    // The length tells "a" from "a\0".
    fold(n as u64);
    h as u32
}

impl DictMap {
    pub fn new() -> DictMap {
        DictMap::default()
    }

    pub fn with_capacity(n: usize) -> DictMap {
        DictMap { slots: Vec::with_capacity(n), ..DictMap::default() }
    }

    /// `more` and `fit` for its slots.
    pub fn more(&mut self, first: usize) {
        more(&mut self.slots, first);
    }

    pub fn fit(&mut self) {
        fit(&mut self.slots);
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn find(&self, k: &str) -> Option<usize> {
        if self.slots.len() <= SMALL {
            // The same string first: names in code share theirs (`lexer::intern`).
            self.slots.iter().position(|e| matches!(e, Some((key, _)) if std::ptr::eq(&**key, k) || **key == *k))
        } else {
            let index = self.index.as_ref().expect("an index past SMALL slots");
            index.find(hash(k), k, &self.slots).ok().map(|(_, i)| i)
        }
    }

    /// `find`, looking first where the name was last found (`hint`, a slot under 65,536).
    #[inline]
    pub fn find_near(&self, k: &Rc<str>, hint: &std::cell::Cell<u32>) -> Option<usize> {
        let i = hint.get() as usize;
        if matches!(self.slots.get(i), Some(Some((key, _))) if Rc::ptr_eq(key, k)) {
            return Some(i);
        }
        let i = self.find(k)?;
        if i < 1 << 16 {
            hint.set(i as u32);
        }
        Some(i)
    }

    /// The value in slot `i`, which `find_near` gave.
    #[inline]
    pub fn at(&self, i: usize) -> &Value {
        &self.slots[i].as_ref().expect("a key found has its entry").1
    }

    #[inline]
    pub fn at_mut(&mut self, i: usize) -> &mut Value {
        &mut self.slots[i].as_mut().expect("a key found has its entry").1
    }

    pub fn contains_key(&self, k: &str) -> bool {
        self.find(k).is_some()
    }

    pub fn get(&self, k: &str) -> Option<&Value> {
        let i = self.find(k)?;
        self.slots[i].as_ref().map(|(_, v)| v)
    }

    pub fn get_mut(&mut self, k: &str) -> Option<&mut Value> {
        let i = self.find(k)?;
        self.slots[i].as_mut().map(|(_, v)| v)
    }

    /// A key already there keeps its place and gets `v`; its old value comes back.
    pub fn insert(&mut self, k: Rc<str>, v: Value) -> Option<Value> {
        if let Some(i) = self.place(&k) {
            return Some(std::mem::replace(self.at_mut(i), v));
        }
        self.push(k, v);
        None
    }

    /// `insert`, the key copied only when it is new.
    #[inline]
    pub fn set(&mut self, k: &Str, v: Value) -> Option<Value> {
        let mut v = Some(v);
        self.add(k, &mut v).map(|old| std::mem::replace(old, v.expect("not put in")))
    }

    /// `k`'s value when it is in; when it isn't, it goes in with `v`'s.
    #[inline]
    pub fn add(&mut self, k: &Str, v: &mut Option<Value>) -> Option<&mut Value> {
        match self.place(k) {
            Some(i) => Some(self.at_mut(i)),
            None => {
                self.push(k.into(), v.take().expect("a value"));
                None
            }
        }
    }

    /// The slot of `k`; none when it isn't in, and then the index has it at the end, where `push` is
    /// to put it.
    #[inline]
    fn place(&mut self, k: &str) -> Option<usize> {
        let Some(index) = &mut self.index else { return self.find(k) };
        let h = hash(k);
        match index.find(h, k, &self.slots) {
            Ok((_, i)) => Some(i),
            Err(at) => {
                index.put(at, h, self.slots.len());
                None
            }
        }
    }

    /// A key that isn't there yet (and, past `SMALL` slots, has its place in the index).
    #[inline]
    fn push(&mut self, k: Rc<str>, v: Value) {
        self.named |= super::methods::is_dict_method(&k);
        self.slots.push(Some((k, v)));
        self.len += 1;
        if self.slots.len() == SMALL + 1 {
            self.reindex();
        }
    }

    /// Whether a dict method's name may be a key here.
    #[inline]
    pub fn may_name(&self) -> bool {
        self.named
    }

    pub fn remove(&mut self, k: &str) -> Option<Value> {
        let before = self.slots.len();
        let i = match &mut self.index {
            Some(index) => {
                let (at, i) = index.find(hash(k), k, &self.slots).ok()?;
                index.places[at].1 = GONE;
                i
            }
            None => self.find(k)?,
        };
        let (_, v) = self.slots[i].take().expect("a key found has its entry");
        self.len -= 1;
        // Holes at the end go at once, the others when there are more of them than entries.
        while let Some(None) = self.slots.last() {
            self.slots.pop();
        }
        if self.slots.len() > 2 * self.len + SMALL {
            self.slots.retain(Option::is_some);
            self.reindex();
        } else if before > SMALL && self.slots.len() <= SMALL {
            self.reindex();
        }
        Some(v)
    }

    /// `index` from `slots`: every key when there are more than `SMALL` slots, else none.
    fn reindex(&mut self) {
        if self.slots.len() <= SMALL {
            self.index = None;
            return;
        }
        let mut index = Index::new(self.len);
        for (i, entry) in self.slots.iter().enumerate() {
            if let Some((k, _)) = entry {
                index.add(hash(k), i as u32 + 1);
            }
        }
        self.index = Some(Box::new(index));
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Rc<str>, &Value)> {
        self.slots.iter().flatten().map(|(k, v)| (k, v))
    }

    pub fn keys(&self) -> impl Iterator<Item = &Rc<str>> {
        self.iter().map(|(k, _)| k)
    }

    pub fn values(&self) -> impl Iterator<Item = &Value> {
        self.iter().map(|(_, v)| v)
    }

    pub fn into_values(self) -> impl Iterator<Item = Value> {
        self.slots.into_iter().flatten().map(|(_, v)| v)
    }
}

/// A dict's layout, for machine code (`jit::layout`): `None` when it isn't one the stencils can read.
/// `none` is the tag byte of no value.
pub fn dict_layout(vec: crate::runtime::jit::VecWords, none: u8) -> Option<crate::runtime::jit::DictLayout> {
    use std::mem::{offset_of, size_of};
    type Entry = (Rc<str>, Value);
    let (key, value) = (offset_of!(Entry, 0), offset_of!(Entry, 1));
    let k: Rc<str> = Rc::from("key");
    let mut slots: Vec<Option<Entry>> = Vec::with_capacity(7);
    slots.extend([Some((k.clone(), Value::Int(1))), None]);
    if size_of::<Option<Entry>>() != size_of::<Entry>() || size_of::<Rc<str>>() != 16 || crate::runtime::jit::vec_words(&slots)? != vec {
        return None;
    }
    let first = slots.as_mut_ptr() as *const u8;
    // SAFETY: the first entry's key pointer and value tag, inside it (an `Option`'s size is its
    // `Some`'s); the tag is read again once the entry is removed, where a removed one must say so.
    let (word, removed) = unsafe {
        let word = std::ptr::read_volatile(first.add(key).cast::<usize>());
        drop(slots[0].take());
        (word, std::ptr::read_volatile(first.add(value)))
    };
    if word != Rc::as_ptr(&k) as *const u8 as usize - 16 || removed != none {
        return None;
    }
    let (flag, map) = crate::runtime::jit::cell_words(RefCell::new(DictMap::new()))?;
    let slots = 16 + map + offset_of!(DictMap, slots);
    Some(crate::runtime::jit::DictLayout { flag: 16 + flag, ptr: slots + vec.ptr, len: slots + vec.len, entry_size: size_of::<Entry>(), key, value, named: 16 + map + offset_of!(DictMap, named) })
}

/// Later duplicates replace the value and keep the first one's place, as `insert` does.
impl FromIterator<(Rc<str>, Value)> for DictMap {
    fn from_iter<I: IntoIterator<Item = (Rc<str>, Value)>>(items: I) -> DictMap {
        let mut map = DictMap::new();
        for (k, v) in items {
            map.insert(k, v);
        }
        map
    }
}

// -- Shared containers ----------------------------------------------------------------------------
//
// Dropping the last reference to a list, dict or closure frees what it holds iteratively: a value
// nested a million levels deep (`for i in 0..1000000 { v = [v] }`) must not overflow the stack
// when it goes away.

macro_rules! shared {
    ($(#[$doc:meta])* $name:ident, $target:ty) => {
        $(#[$doc])*
        #[derive(Clone)]
        pub struct $name(Rc<$target>);

        impl $name {
            pub fn new(v: $target) -> $name {
                $name(Rc::new(v))
            }

            pub fn ptr_eq(a: &$name, b: &$name) -> bool {
                Rc::ptr_eq(&a.0, &b.0)
            }

            /// Identity, for cycle detection.
            pub fn addr(&self) -> usize {
                Rc::as_ptr(&self.0) as *const u8 as usize
            }

            pub fn strong_count(&self) -> usize {
                Rc::strong_count(&self.0)
            }

            /// A reference that doesn't keep it, and the value again while something does.
            pub fn downgrade(&self) -> Weak<$target> {
                Rc::downgrade(&self.0)
            }

            pub fn upgrade(weak: &Weak<$target>) -> Option<$name> {
                weak.upgrade().map($name)
            }
        }

        impl Deref for $name {
            type Target = $target;
            fn deref(&self) -> &$target {
                &self.0
            }
        }
    };
}

shared!(
    /// A list: ordered, mutable, shared.
    List,
    RefCell<Vec<Value>>
);
shared!(
    /// A dict: string keys in insertion order, mutable, shared.
    Dict,
    RefCell<DictMap>
);
shared!(
    /// A function value.
    Func,
    Callable
);

impl Drop for List {
    fn drop(&mut self) {
        if Rc::strong_count(&self.0) == 1 {
            if let Ok(mut items) = self.0.try_borrow_mut() {
                let items = std::mem::take(&mut *items);
                release(items);
            }
        }
    }
}

impl Drop for Dict {
    fn drop(&mut self) {
        if Rc::strong_count(&self.0) == 1 {
            if let Ok(mut map) = self.0.try_borrow_mut() {
                let map = std::mem::take(&mut *map);
                if map.values().any(Value::holds_values) {
                    release(map.into_values().collect());
                }
            }
        }
    }
}

impl Drop for Func {
    fn drop(&mut self) {
        if let Callable::Closure { env, .. } = &*self.0 {
            match Rc::strong_count(&self.0) {
                1 => closure_freed(env),
                // One holder will be left, which can be the frame's own: not a call's copy going.
                2 => super::env::closure_dropped(env),
                _ => {}
            }
        }
    }
}

/// A closure's last reference going (out of line: a call's copy going is the common drop).
#[cold]
#[inline(never)]
fn closure_freed(env: &super::env::Env) {
    // A frame nothing else holds: its values freed here, not through the frame's own drop.
    if Rc::strong_count(env) == 1 {
        release(super::env::take_values(env));
    }
    // Its frame goes too, and with it a hold on the frames above (5.1).
    super::env::closure_dropped(env);
}

/// Whether each of `items` is a null, a boolean, an int or a float (the first four kinds): it holds nothing.
/// The first one tells for most lists.
fn plain(items: &[Value]) -> bool {
    items.first().is_none_or(|v| v.kind_number() < 4) && items.iter().fold(0, |kinds, v| kinds | v.kind_number()) < 4
}

/// Room for one more item in what JSON fills: for `first` items at the first one, then as if it had grown from nothing.
pub fn more<T>(items: &mut Vec<T>, first: usize) {
    if items.len() == items.capacity() {
        let room = if items.is_empty() { first } else { grown(items.len() + 1) };
        items.reserve_exact(room - items.len());
    }
}

/// Gives back room that growing from nothing wouldn't have taken.
pub fn fit<T>(items: &mut Vec<T>) {
    if items.capacity() > grown(items.len()) {
        items.shrink_to_fit();
    }
}

/// The room of a `Vec` that grew from nothing to `n` items.
fn grown(n: usize) -> usize {
    n.next_power_of_two().max(4)
}

/// `items` copied onto the end of `out`; plain ones as bytes, without a look at each.
pub fn extend(out: &mut Vec<Value>, items: &[Value]) {
    if !plain(items) {
        return out.extend_from_slice(items);
    }
    out.reserve(items.len());
    // SAFETY: there is room for them, `out` is another list's, and a copy of a plain value is one.
    unsafe {
        std::ptr::copy_nonoverlapping(items.as_ptr(), out.as_mut_ptr().add(out.len()), items.len());
        out.set_len(out.len() + items.len());
    }
}

/// `out`'s first `n` items copied onto its end.
pub fn extend_within(out: &mut Vec<Value>, n: usize) {
    if !plain(&out[..n]) {
        return out.extend_from_within(..n);
    }
    out.reserve(n);
    // SAFETY: as in `extend`; the first `n` end before the place they go to.
    unsafe {
        let items = out.as_mut_ptr();
        std::ptr::copy_nonoverlapping(items, items.add(out.len()), n);
        out.set_len(out.len() + n);
    }
}

/// A list's items copied.
pub fn copied(items: &[Value]) -> Vec<Value> {
    let mut out = Vec::with_capacity(items.len());
    extend(&mut out, items);
    out
}

thread_local! {
    static PENDING: RefCell<Vec<Value>> = const { RefCell::new(Vec::new()) };
    static DRAINING: Cell<bool> = const { Cell::new(false) };
}

/// Drop `items`. Containers among them are queued and dropped one at a time by the outermost
/// call, so nested drops never recurse more than one level.
pub fn release(mut items: Vec<Value>) {
    if plain(&items) {
        // SAFETY: none of them has anything to drop.
        unsafe { items.set_len(0) };
        return;
    }
    if !items.iter().any(Value::holds_values) {
        return;
    }
    PENDING.with(|p| p.borrow_mut().extend(items));
    if DRAINING.with(|d| d.replace(true)) {
        return;
    }
    while let Some(v) = PENDING.with(|p| p.borrow_mut().pop()) {
        drop(v);
    }
    DRAINING.with(|d| d.set(false));
}

impl Value {
    /// Whether dropping it may drop other values (`release`).
    #[inline]
    pub(super) fn holds_values(&self) -> bool {
        matches!(self, Value::List(_) | Value::Dict(_) | Value::Func(_) | Value::Error(_))
    }

    pub fn str(s: &str) -> Value {
        Value::Str(s.into())
    }

    pub fn list(items: Vec<Value>) -> Value {
        super::env::made(items.len() + 1);
        Value::List(List::new(RefCell::new(items)))
    }

    pub fn dict(map: DictMap) -> Value {
        super::env::made(map.len() + 1);
        Value::Dict(Dict::new(RefCell::new(map)))
    }

    pub fn func(c: Callable) -> Value {
        Value::Func(Func::new(c))
    }

    /// This thread's table of the kinds' names.
    pub fn kinds() -> *const Value {
        KINDS.with(|t| t.as_ptr())
    }

    /// Its place in `Value`.
    #[inline]
    fn kind_number(&self) -> u64 {
        // SAFETY: `Value` is `repr(u64)`: its first word is its kind.
        unsafe { *(self as *const Value as *const u64) }
    }

    /// `type(x)`.
    pub fn kind(&self) -> Value {
        KINDS.with(|t| t[self.kind_number() as usize].clone())
    }

    /// The name `type()` returns (5.1).
    pub fn type_name(&self) -> &'static str {
        KIND_NAMES[self.kind_number() as usize]
    }

    /// The type name as a message says it: `an int`, `a str`, `null`.
    pub fn a_type_name(&self) -> String {
        match self.type_name() {
            "null" => "null".to_string(),
            t @ ("int" | "error") => format!("an {t}"),
            t => format!("a {t}"),
        }
    }

    /// Falsy: `null`, `false`, `0`, `0.0`, `-0.0` and empty str, bytes, list, dict (5.2).
    pub fn truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Int(n) => *n != 0,
            Value::Float(x) => *x != 0.0,
            Value::Str(s) => !s.is_empty(),
            Value::Bytes(b) => !b.is_empty(),
            Value::List(l) => !l.borrow().is_empty(),
            Value::Dict(d) => !d.borrow().is_empty(),
            Value::Func(_) | Value::Handle(_) | Value::Error(_) => true,
        }
    }
}

/// `n` in decimal, as `n.to_string()` writes it, in `buf`: without the formatting machinery or a
/// string of its own (5.2).
pub fn int_text(n: i64, buf: &mut [u8; 20]) -> &str {
    let mut at = buf.len();
    let mut m = n.unsigned_abs();
    loop {
        at -= 1;
        buf[at] = b'0' + (m % 10) as u8;
        m /= 10;
        if m == 0 {
            break;
        }
    }
    if n < 0 {
        at -= 1;
        buf[at] = b'-';
    }
    // SAFETY: digits and a minus sign.
    unsafe { std::str::from_utf8_unchecked(&buf[at..]) }
}

/// `int_text` appended to `out`.
pub fn push_int(out: &mut String, n: i64) {
    out.push_str(int_text(n, &mut [0; 20]));
}

/// Floats print like Rust's `{:?}` (`2.0`, `0.1`, `1e20`), with `nan`, `inf`, `-inf`.
pub fn float_str(x: f64) -> String {
    if x.is_nan() {
        "nan".into()
    } else {
        format!("{x:?}")
    }
}

/// `b"…"` with `\" \\ \n \r \t` and `\xNN` for other non-printable bytes.
pub fn bytes_repr(b: &[u8]) -> String {
    let mut s = String::from("b\"");
    for &c in b {
        match c {
            b'"' => s.push_str("\\\""),
            b'\\' => s.push_str("\\\\"),
            b'\n' => s.push_str("\\n"),
            b'\r' => s.push_str("\\r"),
            b'\t' => s.push_str("\\t"),
            0x20..=0x7e => s.push(c as char),
            _ => s.push_str(&format!("\\x{c:02x}")),
        }
    }
    s.push('"');
    s
}

/// A string inside a container: double-quoted, with `\" \\ \n \r \t`, and `\u{..}` for other
/// control characters and the invisible ones (a byte-order mark, zero-width and bidi
/// characters, a soft hyphen), so `["\u{feff}name"]` shows what `==` will see (5.10).
pub fn quoted(s: &str, out: &mut String) {
    out.push('"');
    let chars: Vec<char> = s.chars().collect();
    // A joiner between two letters or emoji (a family emoji, a Persian word) is part of how they
    // read; next to ASCII, a space or an end it is a stray invisible character.
    let joins = |i: usize| {
        let shown = |c: Option<&char>| c.is_some_and(|c| !c.is_ascii() && !c.is_whitespace());
        shown(i.checked_sub(1).and_then(|j| chars.get(j))) && shown(chars.get(i + 1))
    };
    for (i, &c) in chars.iter().enumerate() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{200C}' | '\u{200D}' if joins(i) => out.push(c),
            // Invisible characters, and spaces other than the plain one (a no-break space from a
            // web page or Excel looks like one and isn't equal to it); WSL's stand-ins for what a
            // Windows name can't hold (U+F03A for the `:` of a Linux name, `span::is_stand_in`).
            c if c.is_control()
                || crate::syntax::span::is_stand_in(c)
                || matches!(c as u32, 0x00A0 | 0x00AD | 0x1680 | 0x2000..=0x200F | 0x2028..=0x202F | 0x205F..=0x2064 | 0x3000 | 0xFEFF) =>
            {
                out.push_str(&format!("\\u{{{:x}}}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `s` as a V2 string literal.
pub fn quoted_text(s: &str) -> String {
    let mut out = String::new();
    quoted(s, &mut out);
    out
}

/// Scalars as `str()` would print them inside a container; containers only by size (tests and
/// `ErrorValue`'s `Debug`).
impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => write!(f, "null"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Int(n) => write!(f, "{n}"),
            Value::Float(x) => write!(f, "{}", float_str(*x)),
            Value::Str(s) => write!(f, "{}", quoted_text(s)),
            Value::Bytes(b) => write!(f, "{}", bytes_repr(b)),
            Value::List(l) => write!(f, "<list of {}>", l.try_borrow().map_or(0, |l| l.len())),
            Value::Dict(d) => write!(f, "<dict of {}>", d.try_borrow().map_or(0, |d| d.len())),
            Value::Func(c) => write!(f, "<func {}>", c.name()),
            Value::Handle(h) => write!(f, "<{} {}>", h.tag, h.type_name),
            Value::Error(e) => write!(f, "<error {}: {}>", e.kind, e.message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_grows_in_place_only_when_nothing_else_holds_the_string() {
        // A str is an `Rc<str>` until it grows, and no bigger than one.
        assert_eq!(std::mem::size_of::<Str>(), std::mem::size_of::<Rc<str>>());
        assert_eq!(std::mem::size_of::<Value>(), 24);
        let literal: Rc<str> = Rc::from("ab");
        let mut s = Str::from(literal.clone());
        assert_eq!(s.addr(), Rc::as_ptr(&literal) as *const u8 as usize, "made from an Rc<str>: shared");
        s.append("c");
        assert_eq!((&*s, &*literal), ("abc", "ab"), "the first append copies");
        let addr = s.addr();
        s.append("d");
        assert_eq!((&*s, s.addr()), ("abcd", addr), "alone: in place");
        let other = s.clone();
        s.append("e");
        assert_eq!((&*s, &*other), ("abcde", "abcd"), "shared: the other holder keeps its text");
        assert_ne!(s.addr(), other.addr());
        drop(other);
        // The char cache holds a `WeakStr`: its entry must not see the text change under it.
        let weak = s.downgrade();
        let addr = s.addr();
        s.append("f");
        assert_eq!((&*s, weak.alive(), weak.addr()), ("abcdef", false, addr));
        assert_eq!(Rc::<str>::from(&s), Rc::from("abcdef"));
        // Grown or not, the text alone decides `==` and order.
        assert!(Str::from("abcdef") == s && Str::from("abcdeg") > s && Str::from("abc") < s);
    }

    /// 10.1: a list or dict from JSON gets the room the last one that deep needed, and keeps none it has no use for.
    #[test]
    fn json_rows_get_the_room_they_need() {
        let rooms = |rows: &str| -> Vec<usize> {
            let Ok(Value::List(all)) = crate::codec::json::parse(&format!("[{rows}]")) else { panic!("{rows}") };
            let all = all.borrow();
            all.iter().map(|v| if let Value::List(l) = v { l.borrow().capacity() } else if let Value::Dict(d) = v { d.borrow().slots.capacity() } else { panic!("{rows}") }).collect()
        };
        // Alike: exactly their size, but for the first.
        assert_eq!(rooms("[1,2,3,4,5],[1,2,3,4,5],[1,2,3,4,5]")[1..], [5, 5]);
        assert_eq!(rooms(r#"{"a":1,"b":2,"c":3},{"a":1,"b":2,"c":3},{"a":1,"b":2,"c":3}"#)[1..], [3, 3]);
        // Short after long: what they need, and nothing when they are empty; long after short: exactly their size.
        assert_eq!(rooms("[1,2,3,4,5,6,7,8,9],[],[1,2,3,4,5,6,7,8,9],[1,2]"), [16, 0, 9, 2]);
        assert_eq!(rooms(r#"{"a":1,"b":2,"c":3,"d":4,"e":5},{},{"a":1,"b":2,"c":3,"d":4,"e":5},{"a":1}"#), [8, 0, 5, 1]);
        // One longer than the last, and a shorter one: never more than one that grew from nothing has.
        let list = |n: usize| format!("[{}]", vec!["1"; n].join(","));
        assert_eq!(rooms(&[14, 15, 8, 9, 5].map(list).join(",")), [16, 16, 8, 15, 5]);
        let dict = |n: usize| format!("{{{}}}", (0..n).map(|i| format!("\"{i}\":1")).collect::<Vec<_>>().join(","));
        assert_eq!(rooms(&[7, 8, 3].map(dict).join(",")), [8, 8, 3]);
    }

    /// Removals, keys put back and the compactions behind them keep a `DictMap` in step with a
    /// plain list of pairs, with no more holes than entries (plus a few).
    #[test]
    fn dict_map_keeps_insertion_order() {
        let pairs = |map: &DictMap| -> Vec<(String, i64)> {
            map.iter().map(|(k, v)| (k.to_string(), if let Value::Int(n) = v { *n } else { unreachable!("ints only") })).collect()
        };
        let mut map = DictMap::new();
        let mut model: Vec<(String, i64)> = Vec::new();
        let mut seed = 7u64;
        for step in 0..20_000i64 {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            // Few keys early (a small dict, no index; then one around the cut), so most steps hit
            // one, then more, so the map grows and shrinks.
            let keys = match step {
                0..3_000 => 6,
                3_000..6_000 => 14,
                6_000..10_000 => 40,
                _ => 2_000,
            };
            let key = format!("k{}", (seed >> 33) % keys);
            let found = model.iter().position(|(k, _)| *k == key);
            if seed & (1 << 20) == 0 {
                let removed = map.remove(&key).map(|v| matches!(v, Value::Int(_)));
                assert_eq!(removed, found.map(|i| model.remove(i)).map(|_| true), "remove {key}");
            } else {
                let old = map.insert(Rc::from(key.as_str()), Value::Int(step));
                assert_eq!(old.is_some(), found.is_some(), "insert {key}");
                match found {
                    Some(i) => model[i].1 = step,
                    None => model.push((key, step)),
                }
            }
            assert_eq!(map.len(), model.len());
            assert!(map.slots.len() <= 2 * map.len() + SMALL, "holes are bounded");
            assert_eq!(map.index.as_ref().map_or(0, |t| t.places.iter().filter(|p| p.1 != FREE && p.1 != GONE).count()), if map.slots.len() > SMALL { map.len() } else { 0 }, "indexed only past SMALL");
            if step % 97 == 0 {
                assert_eq!(pairs(&map), model);
                assert!(model.iter().all(|(k, n)| matches!(map.get(k), Some(Value::Int(m)) if m == n) && map.contains_key(k)));
            }
        }
        assert_eq!(pairs(&map), model);
        assert_eq!(pairs(&map.clone()), model);
        let collected: DictMap = model.iter().map(|(k, n)| (Rc::from(k.as_str()), Value::Int(*n))).collect();
        assert_eq!(pairs(&collected), model);
    }

    /// A key put in and removed over and over leaves its places to others: the index stays the size its
    /// keys need.
    #[test]
    fn a_dict_index_does_not_grow_with_removals() {
        let mut map: DictMap = (0..20).map(|n| (Rc::from(format!("k{n}")), Value::Int(n))).collect();
        for n in 0..100_000 {
            let key = format!("x{n}");
            map.insert(Rc::from(key.as_str()), Value::Null);
            assert!(map.remove(&key).is_some() && !map.contains_key(&key));
        }
        assert!((0..20).all(|n| matches!(map.get(&format!("k{n}")), Some(Value::Int(m)) if *m == n)));
        let places = map.index.as_ref().expect("an index").places.len();
        assert!(places <= 128, "{places} places for 20 keys");
    }

    /// A key put in and removed over and over takes one place again and again: the places of removed keys, which
    /// a search has to pass, don't get more.
    #[test]
    fn a_dict_index_uses_the_place_of_a_removed_key_again() {
        let mut map: DictMap = (0..1_000).map(|n| (Rc::from(format!("k{n}")), Value::Int(n))).collect();
        let gone = |map: &DictMap| map.index.as_ref().expect("an index").places.iter().filter(|p| p.1 == GONE).count();
        for n in 0..300 {
            for key in ["one", "two", "three"] {
                map.insert(Rc::from(key), Value::Int(n));
                assert!(matches!(map.get(key), Some(Value::Int(m)) if *m == n));
            }
            for key in ["two", "one", "three"] {
                assert!(map.remove(key).is_some() && !map.contains_key(key));
            }
            assert!(gone(&map) <= 3, "{} places of removed keys", gone(&map));
        }
        assert!((0..1_000).all(|n| matches!(map.get(&format!("k{n}")), Some(Value::Int(m)) if *m == n)) && map.len() == 1_000);
    }
}
