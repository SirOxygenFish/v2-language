//! Zig blocks (INTERNALS 15.3-15.5, roadmap 6.2): signature extraction from the body's text, the
//! generated `unit.zig` (the shims, the host API, the panic handler) and the program wrapper.
//!
//! Text analysis only, no toolchain: a small tokenizer and a depth-0 item walk read each `fn` head
//! and each `extern struct`, and the types are lowered to what a compiled export takes (15.3).

use std::collections::HashMap;
use std::rc::Rc;

use super::c::Def;
use super::shims::Generated;
use crate::ffi::types::{CTy, CType, FnTy, Param, Sig, StructDef, CHAR_SIGNED};

/// A token's kind.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum K<'a> {
    /// An identifier, a keyword or a number.
    Ident(&'a str),
    /// `@name`: a builtin call such as `@import`.
    Builtin,
    /// A string, a `\\` line string, a char literal or an `@"…"` name.
    Literal,
    Punct(char),
}

#[derive(Clone, Copy, Debug)]
struct T<'a> {
    kind: K<'a>,
    lo: usize,
    hi: usize,
}

/// The body's tokens (15.3); `//` comments, Zig's only kind, are dropped.
fn tokenize(src: &str) -> Vec<T<'_>> {
    let b = src.as_bytes();
    let word = |j: usize| j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_');
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        // A comment or a `\\` line string: to the end of the line.
        if src[i..].starts_with("//") || src[i..].starts_with("\\\\") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            if c == b'\\' {
                out.push(T { kind: K::Literal, lo: start, hi: i });
            }
            continue;
        }
        if c == b'"' || c == b'\'' || (c == b'@' && b.get(i + 1) == Some(&b'"')) {
            let quote = if c == b'\'' { b'\'' } else { b'"' };
            i += if c == b'@' { 2 } else { 1 };
            while i < b.len() && b[i] != quote && b[i] != b'\n' {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 1).min(b.len());
            out.push(T { kind: K::Literal, lo: start, hi: i });
            continue;
        }
        if c == b'@' && word(i + 1) {
            let mut j = i + 1;
            while word(j) {
                j += 1;
            }
            out.push(T { kind: K::Builtin, lo: start, hi: j });
            i = j;
            continue;
        }
        if word(i) {
            let mut j = i;
            while word(j) {
                j += 1;
            }
            out.push(T { kind: K::Ident(&src[i..j]), lo: start, hi: j });
            i = j;
            continue;
        }
        let ch = src[i..].chars().next().expect("in bounds");
        out.push(T { kind: K::Punct(ch), lo: i, hi: i + ch.len_utf8() });
        i += ch.len_utf8();
    }
    out
}

/// The index after the bracket group that opens at `open` (`()`, `[]` and `{}` counted together).
fn group_end(toks: &[T<'_>], open: usize) -> usize {
    let mut depth = 0usize;
    for (k, t) in toks.iter().enumerate().skip(open) {
        match t.kind {
            K::Punct('(' | '[' | '{') => depth += 1,
            K::Punct(')' | ']' | '}') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return k + 1;
                }
            }
            _ => {}
        }
    }
    toks.len()
}

/// The position in `item` of the bracket that closes the one at `open`.
fn matching(toks: &[T<'_>], item: &[usize], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (k, &x) in item.iter().enumerate().skip(open) {
        match toks[x].kind {
            K::Punct('(' | '[' | '{') => depth += 1,
            K::Punct(')' | ']' | '}') => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(k);
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether a `{` after these tokens opens a type (`error{…}`, `struct {…}`, `enum(u8) {…}`) rather
/// than a body.
fn type_brace(toks: &[T<'_>], item: &[usize]) -> bool {
    let kind = |k: usize| toks[item[k]].kind;
    let Some(last) = item.len().checked_sub(1) else { return false };
    if matches!(kind(last), K::Ident("struct" | "enum" | "union" | "opaque" | "error")) {
        return true;
    }
    // `enum(u8) {`, `union(enum) {`, `packed struct(u32) {`: the word before the `(` group.
    if kind(last) == K::Punct(')') {
        let mut depth = 0usize;
        for k in (0..=last).rev() {
            match kind(k) {
                K::Punct(')' | ']' | '}') => depth += 1,
                K::Punct('(' | '[' | '{') => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return k > 0 && matches!(kind(k - 1), K::Ident("struct" | "enum" | "union"));
                    }
                }
                _ => {}
            }
        }
    }
    false
}

/// The tokens of a list split at depth-0 commas.
fn split_commas(toks: &[T<'_>], list: &[usize]) -> Vec<Vec<usize>> {
    let mut out = vec![Vec::new()];
    let mut depth = 0i32;
    for &x in list {
        match toks[x].kind {
            K::Punct('(' | '[' | '{') => depth += 1,
            K::Punct(')' | ']' | '}') => depth -= 1,
            K::Punct(',') if depth == 0 => {
                out.push(Vec::new());
                continue;
            }
            _ => {}
        }
        out.last_mut().expect("one at least").push(x);
    }
    out.retain(|p| !p.is_empty());
    out
}

/// Some tokens as Zig text, spaced as `zig fmt` spaces them (`[]const u8`, `*const fn (i64, Pt)
/// callconv(.c) i64`, `error{ Bad }!i64`): built from the tokens, so a comment or a line break
/// inside a type never reaches a message or the generated code (15.4).
fn text(body: &str, toks: &[T<'_>], ids: &[usize]) -> String {
    let word = |k: K<'_>| matches!(k, K::Ident(_) | K::Builtin | K::Literal);
    let kind = |n: usize| ids.get(n).map(|&x| toks[x].kind);
    let mut out = String::new();
    // The last two tokens written.
    let (mut p, mut before): (Option<K<'_>>, Option<K<'_>>) = (None, None);
    for (n, &x) in ids.iter().enumerate() {
        let t = toks[x];
        // A trailing comma: one line has no use for it.
        if t.kind == K::Punct(',') && matches!(kind(n + 1), Some(K::Punct(')' | ']' | '}'))) {
            continue;
        }
        if let Some(p) = p {
            let space = (word(p) && word(t.kind))
                || matches!(p, K::Ident("const" | "volatile" | "allowzero"))
                || matches!(p, K::Punct(',' | '='))
                || t.kind == K::Punct('=')
                || (p == K::Punct(')') && word(t.kind))
                || (p == K::Punct(':') && before != Some(K::Punct('[')))
                || (p == K::Ident("fn") && t.kind == K::Punct('('))
                || (p == K::Punct('{') && t.kind != K::Punct('}'))
                || (t.kind == K::Punct('}') && p != K::Punct('{'));
            if space {
                out.push(' ');
            }
        }
        (before, p) = (p, Some(t.kind));
        out.push_str(&body[t.lo..t.hi]);
        // A `\\` line string ends at the end of its line.
        if body[t.lo..].starts_with("\\\\") {
            out.push('\n');
        }
    }
    out
}

/// 15.3's Zig numbers and `bool` (64-bit Linux sizes).
fn scalar(w: &str) -> Option<CType> {
    Some(match w {
        "i8" => CType::Int { size: 1, signed: true },
        "c_char" => CType::Int { size: 1, signed: CHAR_SIGNED },
        "u8" => CType::Int { size: 1, signed: false },
        "i16" | "c_short" => CType::Int { size: 2, signed: true },
        "u16" | "c_ushort" => CType::Int { size: 2, signed: false },
        "i32" | "c_int" => CType::Int { size: 4, signed: true },
        "u32" | "c_uint" => CType::Int { size: 4, signed: false },
        "i64" | "isize" | "c_long" | "c_longlong" => CType::Int { size: 8, signed: true },
        "u64" | "usize" | "c_ulong" | "c_ulonglong" => CType::Int { size: 8, signed: false },
        "f32" => CType::F32,
        "f64" => CType::F64,
        "bool" => CType::Bool,
        _ => return None,
    })
}

/// A depth-0 `const S = … struct { … };` of the body: whether it is `extern`, and its fields'
/// names and type tokens, or the member V2 can't read (never a layout with fields left out).
struct ZStruct {
    extern_: bool,
    fields: Result<Vec<(String, Vec<usize>)>, String>,
}

/// The body's structs, read once, and the layouts made of them (16.8's rules, as `extern`).
struct Structs<'s, 'a> {
    toks: &'s [T<'a>],
    items: HashMap<String, ZStruct>,
    made: HashMap<String, Rc<StructDef>>,
}

/// Every depth-0 `[pub] const NAME = [extern|packed] struct [(…)] { … }` of the body.
fn structs(body: &str, toks: &[T<'_>]) -> HashMap<String, ZStruct> {
    let kind = |k: usize| toks.get(k).map(|t| t.kind);
    let mut out = HashMap::new();
    let mut i = 0;
    while i < toks.len() {
        match toks[i].kind {
            K::Punct('(' | '[' | '{') => {
                i = group_end(toks, i);
                continue;
            }
            K::Ident("const") => {
                if let (Some(K::Ident(name)), Some(K::Punct('='))) = (kind(i + 1), kind(i + 2)) {
                    let mut k = i + 3;
                    let mut extern_ = false;
                    while let Some(K::Ident(w @ ("extern" | "packed"))) = kind(k) {
                        extern_ |= w == "extern";
                        k += 1;
                    }
                    if kind(k) == Some(K::Ident("struct")) {
                        k += 1;
                        if kind(k) == Some(K::Punct('(')) {
                            k = group_end(toks, k);
                        }
                        if kind(k) == Some(K::Punct('{')) {
                            let end = group_end(toks, k);
                            out.insert(name.to_string(), ZStruct { extern_, fields: struct_fields(body, toks, k + 1, end.saturating_sub(1)) });
                            i = end;
                            continue;
                        }
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// A field's name: `x`, or `error` written `@"error"`; `Err` with a quoted name V2 doesn't read
/// (one with an escape).
fn field_name(body: &str, t: T<'_>) -> Option<Result<String, String>> {
    match t.kind {
        K::Ident(name) => Some(Ok(name.to_string())),
        K::Literal if body[t.lo..t.hi].starts_with("@\"") => {
            let quoted = &body[t.lo..t.hi];
            let inner = quoted[2..].strip_suffix('"').unwrap_or(&quoted[2..]);
            Some(if inner.contains('\\') { Err(quoted.to_string()) } else { Ok(inner.to_string()) })
        }
        _ => None,
    }
}

/// The declarations a struct's members can start with (`pub fn`, `const`, `comptime { … }`, …).
const DECLARATION: [&str; 12] = ["pub", "const", "var", "fn", "test", "comptime", "usingnamespace", "export", "extern", "inline", "noinline", "threadlocal"];

/// A struct's fields between `from` and `to` (inside its braces): `name: T [= default],`; its
/// declarations (`pub fn`, `const`, …) are passed over. Any other member (a `comptime` field, one
/// V2 can't read) is the `Err`, which refuses the struct.
fn struct_fields(body: &str, toks: &[T<'_>], from: usize, to: usize) -> Result<Vec<(String, Vec<usize>)>, String> {
    let mut out = Vec::new();
    let mut k = from;
    while k < to {
        let field = if toks.get(k + 1).map(|t| t.kind) == Some(K::Punct(':')) { field_name(body, toks[k]) } else { None };
        if let Some(name) = field {
            let name = name.map_err(|quoted| format!("whose field {quoted} V2 can't read"))?;
            // Its type: up to a depth-0 `,` or a default value's `=`.
            let mut ty = Vec::new();
            let mut j = k + 2;
            while j < to && !matches!(toks[j].kind, K::Punct(',' | '=')) {
                if matches!(toks[j].kind, K::Punct('(' | '[' | '{')) {
                    let e = group_end(toks, j).min(to);
                    ty.extend(j..e);
                    j = e;
                } else {
                    ty.push(j);
                    j += 1;
                }
            }
            while j < to && toks[j].kind != K::Punct(',') {
                j = if matches!(toks[j].kind, K::Punct('(' | '[' | '{')) { group_end(toks, j) } else { j + 1 };
            }
            out.push((name, ty));
            k = j + 1;
            continue;
        }
        let comptime_field = toks[k].kind == K::Ident("comptime") && toks.get(k + 1).map(|t| t.kind) != Some(K::Punct('{'));
        if !matches!(toks[k].kind, K::Ident(w) if DECLARATION.contains(&w)) || comptime_field {
            let what = text(body, toks, &(k..(k + 2).min(to)).collect::<Vec<_>>());
            return Err(format!("whose member `{what}` V2 can't read"));
        }
        // A declaration: to its `;`, or to the end of a function's body.
        let mut item: Vec<usize> = Vec::new();
        while k < to {
            match toks[k].kind {
                K::Punct(';') => {
                    k += 1;
                    break;
                }
                K::Punct('{') => {
                    let e = group_end(toks, k).min(to);
                    if type_brace(toks, &item) {
                        item.extend(k..e);
                        k = e;
                        continue;
                    }
                    k = e;
                    break;
                }
                K::Punct('(' | '[') => {
                    let e = group_end(toks, k).min(to);
                    item.extend(k..e);
                    k = e;
                }
                _ => {
                    item.push(k);
                    k += 1;
                }
            }
        }
    }
    Ok(out)
}

impl Structs<'_, '_> {
    /// `name`'s layout as an extern struct (16.8's rules); `Err("")` for a type that isn't a
    /// struct of the body, else why it can't be one.
    fn layout(&mut self, name: &str, depth: usize) -> Result<Rc<StructDef>, String> {
        if let Some(d) = self.made.get(name) {
            return Ok(d.clone());
        }
        let Some(s) = self.items.get(name) else { return Err(String::new()) };
        if !s.extern_ {
            return Err(format!("type {name}, which needs extern struct"));
        }
        if depth > 16 {
            return Err(format!("type {name}, which holds itself"));
        }
        let fields = s.fields.clone().map_err(|why| format!("type {name}, {why}"))?;
        let mut out = Vec::new();
        for (field, ty) in fields {
            let c = self.field_type(&ty, depth).map_err(|why| if why.is_empty() { format!("type {name}, whose field {field} has a type V2 can't lay out") } else { why })?;
            out.push((Rc::from(field.as_str()), c));
        }
        // A struct of no size has no libffi type (16.8): refused, as Rust's is.
        let def = StructDef::new(name.into(), out).ok_or_else(|| format!("type {name}, which is too large to lay out"))?;
        if def.size == 0 {
            return Err(format!("type {name}, which has no fields"));
        }
        let def = Rc::new(def);
        self.made.insert(name.to_string(), def.clone());
        Ok(def)
    }

    /// A field's type: a number, `bool`, `[N]T` or another extern struct.
    fn field_type(&mut self, ty: &[usize], depth: usize) -> Result<CTy, String> {
        let kinds: Vec<K<'_>> = ty.iter().map(|&x| self.toks[x].kind).collect();
        match kinds.as_slice() {
            [K::Ident(w)] => match scalar(w) {
                Some(t) => Ok(CTy::from_ctype(t)),
                None => self.layout(w, depth + 1).map(CTy::Struct),
            },
            [K::Punct('['), K::Ident(n), K::Punct(']'), _, ..] => {
                let n: usize = n.parse().ok().filter(|&n| n > 0).ok_or_else(String::new)?;
                Ok(CTy::Array(Rc::new(self.field_type(&ty[3..], depth)?), n))
            }
            _ => Err(String::new()),
        }
    }

    /// A slice's item type: a number, `bool` or an extern struct.
    fn item(&mut self, w: &str) -> Result<CTy, String> {
        match scalar(w) {
            Some(t) => Ok(CTy::from_ctype(t)),
            None => self.layout(w, 0).map(CTy::Struct),
        }
    }
}

/// A Zig type of 15.3's table.
enum Zt {
    Scalar(CType),
    Void,
    /// `[]const u8` or `[:0]const u8`; `mutable`: `[]u8` or `[:0]u8`.
    Text { mutable: bool },
    /// `[]const T` or `[]T`.
    Slice { item: CTy, mutable: bool },
    /// An extern struct by value.
    Struct(Rc<StructDef>),
    /// `*const S` (false) or `*S` (true).
    Ptr(Rc<StructDef>, bool),
    /// `*const fn (…) callconv(.c) R`.
    Fn(Rc<FnTy>),
}

/// A type's tokens as 15.3's table reads them: `Ok(None)` for one it doesn't have, `Err` with why
/// one can't be taken (`type S, which needs extern struct`).
fn classify(body: &str, st: &mut Structs<'_, '_>, ty: &[usize]) -> Result<Option<Zt>, String> {
    let toks = st.toks;
    let kinds: Vec<K<'_>> = ty.iter().map(|&x| toks[x].kind).collect();
    let ptr = |st: &mut Structs<'_, '_>, w: &str| match st.layout(w, 0) {
        Ok(d) => Ok(Some(d)),
        Err(e) if e.is_empty() => Ok(None),
        Err(e) => Err(e),
    };
    Ok(Some(match kinds.as_slice() {
        [K::Ident("void")] => Zt::Void,
        [K::Ident(w)] => match scalar(w) {
            Some(t) => Zt::Scalar(t),
            None => match ptr(st, w)? {
                Some(d) => Zt::Struct(d),
                None => return Ok(None),
            },
        },
        [K::Punct('['), K::Punct(']'), K::Ident("const"), K::Ident("u8")] | [K::Punct('['), K::Punct(':'), K::Ident("0"), K::Punct(']'), K::Ident("const"), K::Ident("u8")] => Zt::Text { mutable: false },
        [K::Punct('['), K::Punct(']'), K::Ident("u8")] | [K::Punct('['), K::Punct(':'), K::Ident("0"), K::Punct(']'), K::Ident("u8")] => Zt::Text { mutable: true },
        [K::Punct('['), K::Punct(']'), K::Ident("const"), K::Ident(w)] => Zt::Slice { item: st.item(w)?, mutable: false },
        [K::Punct('['), K::Punct(']'), K::Ident(w)] => Zt::Slice { item: st.item(w)?, mutable: true },
        [K::Punct('*'), K::Ident("const"), K::Ident("fn"), ..] => return callback(body, st, ty).map(Some),
        [K::Punct('*'), K::Ident("const"), K::Ident(w)] if scalar(w).is_none() => match ptr(st, w)? {
            Some(d) => Zt::Ptr(d, false),
            None => return Ok(None),
        },
        [K::Punct('*'), K::Ident(w)] if scalar(w).is_none() && *w != "fn" => match ptr(st, w)? {
            Some(d) => Zt::Ptr(d, true),
            None => return Ok(None),
        },
        _ => return Ok(None),
    }))
}

/// `*const fn (A…) callconv(.c) R`: `A` numbers, `bool` or extern structs, `R` a number, `bool` or
/// `void` (16.9).
fn callback(body: &str, st: &mut Structs<'_, '_>, ty: &[usize]) -> Result<Zt, String> {
    let toks = st.toks;
    let close = matching(toks, ty, 3).ok_or_else(String::new)?;
    if toks.get(ty[3]).map(|t| t.kind) != Some(K::Punct('(')) {
        return Err(String::new());
    }
    let mut params = Vec::new();
    for p in split_commas(toks, &ty[4..close]) {
        let p = match (p.first().map(|&x| toks[x].kind), p.get(1).map(|&x| toks[x].kind)) {
            (Some(K::Ident(_)), Some(K::Punct(':'))) => p[2..].to_vec(),
            _ => p,
        };
        let c = match p.iter().map(|&x| toks[x].kind).collect::<Vec<_>>().as_slice() {
            [K::Ident(w)] => st.item(w),
            _ => Err(String::new()),
        };
        let c = c.map_err(|why| if why.is_empty() { format!("a callback's parameter type {} isn't a number, bool or extern struct", text(body, toks, &p)) } else { format!("a callback's parameter has {why}") })?;
        params.push(Param { ty: CType::Void, spelling: text(body, toks, &p).into(), name: None, non_null: false, char_buffer: false, c, decl: None, slice: false });
    }
    let rest: Vec<K<'_>> = ty[close + 1..].iter().map(|&x| toks[x].kind).collect();
    let ret = match rest.as_slice() {
        [K::Ident("callconv"), K::Punct('('), K::Punct('.'), K::Ident("c" | "C"), K::Punct(')'), r @ ..] => match r {
            [K::Ident("void")] => CTy::Void,
            [K::Ident(w)] if scalar(w).is_some() => CTy::from_ctype(scalar(w).expect("checked")),
            _ => return Err(format!("a callback's result type {} isn't a number, bool or void", text(body, toks, &ty[close + 6..]))),
        },
        _ => return Err("a callback must be callconv(.c)".into()),
    };
    Ok(Zt::Fn(Rc::new(FnTy { ret, params, variadic: false })))
}

/// Why a rich type can't be taken, for `parameter 1` or `the result`.
fn rich_why(what: &str, spelling: &str, why: &str) -> String {
    if why.is_empty() {
        format!("{what} has unsupported type {spelling}")
    } else if why.starts_with("type ") {
        format!("{what} has {why}")
    } else {
        format!("{what}: {why}")
    }
}

/// An item's tokens (before its body's `{`) as a `fn` head, if it is one.
fn function(body: &str, st: &mut Structs<'_, '_>, item: &[usize]) -> Option<Def> {
    let toks = st.toks;
    let at = |k: usize| toks[item[k]].kind;
    let fn_at = (0..item.len()).find(|&k| at(k) == K::Ident("fn"))?;
    let name = match item.get(fn_at + 1).map(|&k| toks[k].kind) {
        Some(K::Ident(n)) => n.to_string(),
        _ => return None,
    };
    let line = body[..toks[item[fn_at + 1]].lo].matches('\n').count() as u32 + 1;
    // `*` leaves an `inline fn` out, as C's `inline` (15.2).
    let is_inline = (0..fn_at).any(|k| at(k) == K::Ident("inline"));
    let def = |head: Result<Sig, String>, unsupported: Option<String>| Some(Def { name: name.clone(), head, unsupported, rich: true, is_static: false, is_inline, line });
    let unreadable = || def(Err("its signature cannot be read".into()), None);
    // Qualifiers: `pub`, `export`, `inline`, `noinline`.
    if (0..fn_at).any(|k| !matches!(at(k), K::Ident("pub" | "export" | "inline" | "noinline"))) {
        return unreadable();
    }
    let open = fn_at + 2;
    if item.get(open).map(|&x| toks[x].kind) != Some(K::Punct('(')) {
        return unreadable();
    }
    let Some(close) = matching(toks, item, open) else { return unreadable() };
    // After the parameters: `align(…)`, `linksection(…)`, `addrspace(…)`, `callconv(.c)`.
    let mut k = close + 1;
    while let Some(K::Ident(w @ ("align" | "linksection" | "addrspace" | "callconv"))) = item.get(k).map(|&x| toks[x].kind) {
        if item.get(k + 1).map(|&x| toks[x].kind) != Some(K::Punct('(')) {
            return unreadable();
        }
        let Some(end) = matching(toks, item, k + 1) else { return unreadable() };
        let inside: Vec<K<'_>> = item[k + 2..end].iter().map(|&x| toks[x].kind).collect();
        if w == "callconv" && !matches!(inside.as_slice(), [K::Punct('.'), K::Ident("c" | "C")]) {
            return unreadable();
        }
        k = end + 1;
    }
    let ret_all = &item[k.min(item.len())..];
    if ret_all.is_empty() {
        return unreadable();
    }
    // An error union, `!T` or `E!T`: T after its `!`.
    let ret_toks = match ret_all.iter().rposition(|&x| toks[x].kind == K::Punct('!')) {
        Some(b) => &ret_all[b + 1..],
        None => ret_all,
    };
    let mut params = Vec::new();
    let mut unsupported = None;
    for (n, p) in split_commas(toks, &item[open + 1..close]).into_iter().enumerate() {
        let mut p = p.as_slice();
        if matches!(p.first().map(|&x| toks[x].kind), Some(K::Ident("noalias"))) {
            p = &p[1..];
        }
        let pname = match (p.first().map(|&x| toks[x].kind), p.get(1).map(|&x| toks[x].kind)) {
            (Some(K::Ident("comptime")), _) => return unreadable(),
            (Some(K::Ident("_")), Some(K::Punct(':'))) => None,
            (Some(K::Ident(id)), Some(K::Punct(':'))) => Some(id.to_string()),
            _ => return unreadable(),
        };
        let ty = &p[2..];
        if matches!(ty.iter().map(|&x| toks[x].kind).collect::<Vec<_>>().as_slice(), [K::Ident("anytype")]) {
            return unreadable();
        }
        let spelling = text(body, toks, ty);
        let mut param = Param { ty: CType::Ptr, non_null: true, char_buffer: false, name: pname.map(Into::into), spelling: spelling.clone().into(), c: CTy::Void, decl: None, slice: false };
        match classify(body, st, ty) {
            Ok(Some(Zt::Scalar(t))) => {
                param.ty = t;
                param.non_null = false;
                param.c = CTy::from_ctype(t);
            }
            Ok(Some(Zt::Text { mutable: false })) => {
                param.ty = CType::Str;
                param.c = CTy::from_ctype(CType::Str);
            }
            Ok(Some(Zt::Text { mutable: true })) => {
                unsupported.get_or_insert(format!("parameter {} has type {spelling}, which V2's immutable string can't fill: take []const u8", n + 1));
            }
            Ok(Some(Zt::Slice { item, mutable })) => {
                param.c = CTy::Ptr { to: Rc::new(item), konst: !mutable };
                param.slice = true;
            }
            Ok(Some(Zt::Struct(d))) => {
                param.ty = CType::Struct;
                param.c = CTy::Struct(d);
            }
            Ok(Some(Zt::Ptr(d, mutable))) => param.c = CTy::Ptr { to: Rc::new(CTy::Struct(d)), konst: !mutable },
            Ok(Some(Zt::Fn(f))) => param.c = CTy::Ptr { to: Rc::new(CTy::Func(f)), konst: false },
            Ok(Some(Zt::Void) | None) => {
                unsupported.get_or_insert(format!("parameter {} has unsupported type {spelling}", n + 1));
            }
            Err(why) => {
                unsupported.get_or_insert(rich_why(&format!("parameter {}", n + 1), &spelling, &why));
            }
        }
        params.push(param);
    }
    let ret_spelling = text(body, toks, ret_all);
    let (mut ret_c, mut ret_slice) = (None, false);
    let ret = match classify(body, st, ret_toks) {
        Ok(Some(Zt::Void)) => CType::Void,
        Ok(Some(Zt::Scalar(t))) => t,
        Ok(Some(Zt::Text { .. })) => CType::OwnedStr,
        Ok(Some(Zt::Slice { item, .. })) => {
            ret_c = Some(CTy::Ptr { to: Rc::new(item), konst: true });
            ret_slice = true;
            CType::Ptr
        }
        Ok(Some(Zt::Struct(d))) => {
            ret_c = Some(CTy::Struct(d));
            CType::Struct
        }
        other => {
            if unsupported.is_none() {
                unsupported = Some(match other {
                    Err(why) => rich_why("the result", &text(body, toks, ret_toks), &why),
                    _ => format!("the result has unsupported type {ret_spelling}"),
                });
            }
            CType::Void
        }
    };
    let ret_c = ret_c.unwrap_or_else(|| CTy::from_ctype(ret));
    let sig = Sig { name: name.as_str().into(), ret, ret_spelling: ret_spelling.into(), params, ret_c, variadic: false, link: None, ret_slice };
    def(Ok(sig), unsupported)
}

/// The body's top-level functions (15.3): a depth-0 walk where items start after `;` or a body's
/// `}`, and a `{` after `struct`, `enum`, `union`, `opaque` or `error` belongs to a type.
pub fn definitions(body: &str) -> Vec<Def> {
    let toks = tokenize(body);
    let items = structs(body, &toks);
    let mut st = Structs { toks: &toks, items, made: HashMap::new() };
    let mut defs = Vec::new();
    let mut item: Vec<usize> = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        match toks[i].kind {
            K::Punct(';') => item.clear(),
            K::Punct('(' | '[') => {
                let end = group_end(&toks, i);
                item.extend(i..end);
                i = end;
                continue;
            }
            K::Punct('{') => {
                let end = group_end(&toks, i);
                if type_brace(&toks, &item) {
                    item.extend(i..end);
                    i = end;
                    continue;
                }
                if let Some(def) = function(body, &mut st, &item) {
                    defs.push(def);
                }
                item.clear();
                i = end;
                continue;
            }
            _ => item.push(i),
        }
        i += 1;
    }
    defs
}

/// Whether the body declares `name` at its top level (`const`, `var` or `fn`): its own root
/// `panic` or `std_options` wins over V2's (15.4, 15.5).
fn declares(toks: &[T<'_>], name: &str) -> bool {
    let mut i = 0;
    while i < toks.len() {
        match toks[i].kind {
            K::Punct('(' | '[' | '{') => {
                i = group_end(toks, i);
                continue;
            }
            K::Ident("const" | "var" | "fn") if toks.get(i + 1).map(|t| t.kind) == Some(K::Ident(name)) => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

/// The generated part's helpers (15.4): the slot, the host API, the calls into V2, the error slot
/// and text results. Every name starts with `__v2` but `v2`, so the body's own can't clash.
const PRELUDE: &str = r#"// ---- generated by V2 (INTERNALS 15.4)
const __v2_std = @import("std");
const __v2_slot = extern union { i: i64, u: u64, d: f64, p: ?*const anyopaque };
const __v2_host_api = extern struct {
    unit: u64,
    call: *const fn (u64, [*:0]const u8, [*:0]const u8) callconv(.c) ?[*:0]const u8,
    last_error: *const fn () callconv(.c) [*:0]const u8,
    fatal: *const fn (u64, [*]const u8, usize) callconv(.c) noreturn,
};
var __v2_api: ?*const __v2_host_api = null;
fn __v2_call(__v2_name: [*:0]const u8, __v2_args: [:0]const u8) error{V2}![:0]const u8 {
    const __v2_h = __v2_api orelse return error.V2;
    const __v2_res = __v2_h.call(__v2_h.unit, __v2_name, __v2_args.ptr) orelse return error.V2;
    return __v2_std.mem.span(__v2_res);
}
const v2 = struct {
    /// Why the last call into V2 failed (DOCS 11.6).
    pub fn lastError() [:0]const u8 {
        const __v2_h = __v2_api orelse return "V2 host API not initialized";
        return __v2_std.mem.span(__v2_h.last_error());
    }
};
fn __v2_set_err(__v2_e: *?[*:0]u8, __v2_t: []const u8, __v2_m: []const u8) void {
    const __v2_n = __v2_t.len + 2 + __v2_m.len;
    const __v2_raw = __v2_std.c.malloc(__v2_n + 1) orelse return;
    const __v2_b: [*]u8 = @ptrCast(__v2_raw);
    @memcpy(__v2_b[0..__v2_t.len], __v2_t);
    __v2_b[__v2_t.len] = '\n';
    __v2_b[__v2_t.len + 1] = '\n';
    @memcpy(__v2_b[__v2_t.len + 2 .. __v2_n], __v2_m);
    __v2_b[__v2_n] = 0;
    __v2_e.* = @ptrCast(__v2_b);
}
fn __v2_text(__v2_v: []const u8, __v2_r: *__v2_slot, __v2_e: *?[*:0]u8) void {
    if (__v2_std.mem.indexOfScalar(u8, __v2_v, 0)) |__v2_z| {
        var __v2_buf: [64]u8 = undefined;
        __v2_set_err(__v2_e, "V2:MarshalError", __v2_std.fmt.bufPrint(&__v2_buf, "the returned string has a NUL byte at index {d}", .{__v2_z}) catch "the returned string has a NUL byte");
        return;
    }
    const __v2_raw = __v2_std.c.malloc(__v2_v.len + 1) orelse {
        __v2_set_err(__v2_e, "V2:MarshalError", "out of memory");
        return;
    };
    const __v2_m: [*]u8 = @ptrCast(__v2_raw);
    @memcpy(__v2_m[0..__v2_v.len], __v2_v);
    __v2_m[__v2_v.len] = 0;
    __v2_r.p = __v2_m;
}
"#;

/// The `__v2_*` functions (15.4) and the root panic handler, which hands a panic to V2 (15.9's
/// `fatal`): Zig can't unwind.
const TAIL: &str = r#"export fn __v2_init(__v2_h: *const __v2_host_api) void {
    __v2_api = __v2_h;
}
export fn __v2_free(__v2_p: ?[*:0]u8) void {
    if (__v2_p) |__v2_q| __v2_std.c.free(__v2_q);
}
export fn __v2_free_bytes(__v2_p: ?*anyopaque, __v2_size: usize, __v2_align: usize) void {
    _ = __v2_p;
    _ = __v2_size;
    _ = __v2_align;
}
export fn __v2_flush() c_int {
    return 0;
}
fn __v2_panic(__v2_msg: []const u8, __v2_at: ?usize) noreturn {
    _ = __v2_at;
    if (__v2_api) |__v2_h| __v2_h.fatal(__v2_h.unit, __v2_msg.ptr, __v2_msg.len);
    __v2_std.process.exit(1);
}
"#;

/// The root `panic` of a library (15.4), unless the body has its own.
const LIBRARY_PANIC: &str = "pub const panic = __v2_std.debug.FullPanic(__v2_panic);\n";

/// A program's tail (15.5): a light root `panic` (the message on stderr, then abort) and no
/// segfault handler, so a build doesn't compile Zig's stack-trace printer (about 7 s of LLVM per
/// program); each only when the body has none of its own.
const PROGRAM_HELPERS: &str = r#"// ---- generated by V2 (INTERNALS 15.5)
const __v2_std = @import("std");
const __v2_write = @extern(*const fn (c_int, [*]const u8, usize) callconv(.c) isize, .{ .name = "write" });
const __v2_abort = @extern(*const fn () callconv(.c) noreturn, .{ .name = "abort" });
fn __v2_panic(__v2_msg: []const u8, __v2_at: ?usize) noreturn {
    _ = __v2_at;
    _ = __v2_write(2, "panic: ", 7);
    _ = __v2_write(2, __v2_msg.ptr, __v2_msg.len);
    _ = __v2_write(2, "\n", 1);
    __v2_abort();
}
"#;
const PROGRAM_PANIC: &str = "pub const panic = __v2_std.debug.FullPanic(__v2_panic);\n";
const PROGRAM_OPTIONS: &str = "pub const std_options: __v2_std.Options = .{ .enable_segfault_handler = false };\n";

/// The type after an error union's `!`: `Pt` of `!Pt`.
fn result_type(spelling: &str) -> &str {
    spelling.rsplit_once('!').map_or(spelling, |(_, t)| t).trim()
}

/// One export's shim (15.4): its arguments read from their slots as the types it declares, the
/// call, an error union's error in the error slot, the result into V2's slot.
fn shim(name: &str, sig: &Sig) -> String {
    let mut setup = String::new();
    let mut args = Vec::new();
    for (k, p) in sig.params.iter().enumerate() {
        let n = k + 1;
        let s = &*p.spelling;
        let slot = format!("__v2_a[{k}]");
        let line = if p.slice {
            let (item, mutable) = match s.strip_prefix("[]const ") {
                Some(item) => (item, false),
                None => (s.strip_prefix("[]").unwrap_or(s), true),
            };
            let many = if mutable { format!("[*]{item}") } else { format!("[*]const {item}") };
            format!(
                "    const __v2_h{n}: *align(1) const [2]usize = @ptrCast({slot}.p.?);\n    const __v2_a{n}: {s} = @as({many}, @ptrFromInt(if (__v2_h{n}[0] == 0) @alignOf({item}) else __v2_h{n}[0]))[0..__v2_h{n}[1]];\n"
            )
        } else {
            match (p.ty, &p.c) {
                (CType::Struct, _) => format!("    const __v2_a{n}: {s} = @as(*align(1) const {s}, @ptrCast({slot}.p.?)).*;\n"),
                (CType::Ptr, CTy::Ptr { to, konst: true }) if matches!(**to, CTy::Struct(_)) => format!("    const __v2_a{n}: {s} = @ptrCast(@alignCast({slot}.p.?));\n"),
                (CType::Ptr, CTy::Ptr { to, konst: false }) if matches!(**to, CTy::Struct(_)) => format!("    const __v2_a{n}: {s} = @ptrCast(@alignCast(@constCast({slot}.p.?)));\n"),
                // A callback's pointer.
                (CType::Ptr, _) => format!("    const __v2_a{n}: {s} = @ptrCast({slot}.p.?);\n"),
                (CType::Str, _) => format!("    const __v2_a{n}: {s} = __v2_std.mem.span(@as([*:0]const u8, @ptrCast({slot}.p.?)));\n"),
                (CType::Int { signed: true, .. }, _) => format!("    const __v2_a{n}: {s} = @intCast({slot}.i);\n"),
                (CType::Int { signed: false, .. }, _) => format!("    const __v2_a{n}: {s} = @intCast({slot}.u);\n"),
                (CType::F64, _) => format!("    const __v2_a{n}: {s} = {slot}.d;\n"),
                (CType::F32, _) => format!("    const __v2_a{n}: {s} = @floatCast({slot}.d);\n"),
                // Bool (no other type is a parameter of an export, 15.3).
                _ => format!("    const __v2_a{n}: {s} = {slot}.i != 0;\n"),
            }
        };
        setup.push_str(&line);
        args.push(format!("__v2_a{n}"));
    }
    let call = format!("{name}({})", args.join(", "));
    let error_union = sig.ret_spelling.contains('!');
    let caught = " catch |__v2_x| {\n        __v2_set_err(__v2_e, \"error\", @errorName(__v2_x));\n        return;\n    }";
    let bind = match (sig.ret == CType::Void, error_union) {
        (true, true) => format!("    {call}{caught};\n"),
        (true, false) => format!("    {call};\n"),
        (false, true) => format!("    const __v2_v = {call}{caught};\n"),
        (false, false) => format!("    const __v2_v = {call};\n"),
    };
    let store = match sig.ret {
        CType::Void => String::new(),
        CType::Bool => "    __v2_r.i = @intFromBool(__v2_v);\n".to_string(),
        CType::Int { signed: true, .. } => "    __v2_r.i = @intCast(__v2_v);\n".to_string(),
        CType::Int { signed: false, .. } => "    __v2_r.u = @intCast(__v2_v);\n".to_string(),
        CType::F64 | CType::F32 => "    __v2_r.d = __v2_v;\n".to_string(),
        CType::OwnedStr => "    __v2_text(__v2_v, __v2_r, __v2_e);\n".to_string(),
        CType::Struct => format!("    @as(*align(1) {}, @ptrCast(@constCast(__v2_r.p.?))).* = __v2_v;\n", result_type(&sig.ret_spelling)),
        // A slice: its pointer and length into the two words V2's result slot points at.
        _ => "    const __v2_w: *align(1) [2]usize = @ptrCast(@constCast(__v2_r.p.?));\n    __v2_w[0] = @intFromPtr(__v2_v.ptr);\n    __v2_w[1] = __v2_v.len;\n".to_string(),
    };
    // Zig refuses an unused parameter, and a discarded one that is used.
    let mut unused = String::new();
    if sig.params.is_empty() {
        unused.push_str("    _ = __v2_a;\n");
    }
    if sig.ret == CType::Void {
        unused.push_str("    _ = __v2_r;\n");
    }
    if !error_union && sig.ret != CType::OwnedStr {
        unused.push_str("    _ = __v2_e;\n");
    }
    format!("export fn __v2x_{name}(__v2_a: [*]const __v2_slot, __v2_r: *__v2_slot, __v2_e: *?[*:0]u8) void {{\n{unused}{setup}{bind}{store}}}\n")
}

/// Library mode (15.4): `unit.zig` = the body on lines 1..N, then the generated part.
pub fn library(body: &str, exports: &[(&str, &Sig)], imports: &[&str]) -> Generated {
    let body_lines = body.lines().count() as u32;
    let nl = if body.ends_with('\n') || body.is_empty() { "" } else { "\n" };
    let mut gen = String::from(PRELUDE);
    // One function per inner `@import`, by its local name (DOCS 11.6).
    let mut import_lines = Vec::new();
    for n in imports {
        let w = format!("fn {n}(__v2_args: [:0]const u8) error{{V2}}![:0]const u8 {{\n    return __v2_call(\"{n}\", __v2_args);\n}}\n");
        let first = gen.lines().count() as u32 + 1;
        import_lines.push((first, first + w.lines().count() as u32 - 1, n.to_string()));
        gen.push_str(&w);
    }
    let mut shim_lines = Vec::new();
    for (i, (name, sig)) in exports.iter().enumerate() {
        let s = shim(name, sig);
        let first = gen.lines().count() as u32 + 1;
        shim_lines.push((first, first + s.lines().count() as u32 - 1, i));
        gen.push_str(&s);
    }
    gen.push_str(TAIL);
    if !declares(&tokenize(body), "panic") {
        gen.push_str(LIBRARY_PANIC);
    }
    Generated { source: format!("{body}{nl}{gen}"), header: None, extra: Vec::new(), prelude: gen.clone(), shim_lines, import_lines, file: "unit.zig", body_line: 1, gen_line: body_lines + 1 }
}

/// Program mode (15.5): a body with `main` as it is, one without inside `pub fn main() !void`;
/// then the light root `panic` and `std_options`, those the body doesn't declare itself.
pub fn program(body: &str, has_main: bool) -> Generated {
    let nl = if body.ends_with('\n') || body.is_empty() { "" } else { "\n" };
    let toks = tokenize(body);
    // A wrapped body's declarations are main's locals: the root's are V2's alone.
    let own = |name: &str| has_main && declares(&toks, name);
    let mut gen = String::new();
    if !own("panic") || !own("std_options") {
        gen.push_str(PROGRAM_HELPERS);
    }
    if !own("panic") {
        gen.push_str(PROGRAM_PANIC);
    }
    if !own("std_options") {
        gen.push_str(PROGRAM_OPTIONS);
    }
    let (head, tail) = if has_main { ("", "") } else { ("pub fn main() !void {\n", "}\n") };
    let body_line = if has_main { 1 } else { 2 };
    let gen_line = if gen.is_empty() { 0 } else { body_line + body.lines().count() as u32 + u32::from(!has_main) };
    Generated { source: format!("{head}{body}{nl}{tail}{gen}"), header: None, extra: Vec::new(), prelude: format!("{head}\u{0}{tail}\u{0}{gen}"), shim_lines: Vec::new(), import_lines: Vec::new(), file: "unit.zig", body_line, gen_line }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(body: &str) -> Vec<String> {
        definitions(body).into_iter().map(|d| d.name).collect()
    }

    #[test]
    fn functions_at_depth_zero() {
        // Comments, strings, line strings and char literals hide what's in them; a struct's
        // methods, a test and a comptime block aren't top-level functions; an error set's braces
        // are part of the result type.
        let body = "const std = @import(\"std\");\n// fn fake() void {}\nconst s = \"fn nope() void {\";\nconst t =\n    \\\\ fn line() void {\n;\nconst c = '{';\npub fn add(a: i64, b: i64) i64 {\n    return a + b;\n}\nconst S = struct {\n    x: i64,\n    fn method(self: S) i64 { return self.x; }\n};\ntest \"t\" { _ = add(1, 2); }\ncomptime { _ = 1; }\nfn oops(x: i64) error{ Bad, Worse }!i64 {\n    if (x < 0) return error.Bad;\n    return x;\n}\nexport fn ex() callconv(.c) void {}\nfn @\"quoted\"() void {}\n";
        assert_eq!(names(body), ["add", "oops", "ex"]);
        let d = definitions(body);
        assert_eq!((d[0].line, d[1].line), (8, 17));
        let oops = d[1].head.as_ref().unwrap();
        assert_eq!((oops.ret, &*oops.ret_spelling), (CType::Int { size: 8, signed: true }, "error{ Bad, Worse }!i64"));
        assert!(d[1].unsupported.is_none());
    }

    #[test]
    fn types_and_heads() {
        let one = |body: &str| definitions(body).remove(0);
        let s = one("fn f(a: i8, b: u16, c: c_int, d: usize, e: f32, g: bool, h: []const u8, k: [:0]const u8) f64 { return 0; }").head.unwrap();
        let tys: Vec<CType> = s.params.iter().map(|p| p.ty).collect();
        assert_eq!(tys, [CType::Int { size: 1, signed: true }, CType::Int { size: 2, signed: false }, CType::Int { size: 4, signed: true }, CType::Int { size: 8, signed: false }, CType::F32, CType::Bool, CType::Str, CType::Str]);
        assert!(s.params[6].non_null && !s.params[0].non_null);
        assert_eq!(s.ret, CType::F64);
        let d = one("fn f() []const u8 { return \"x\"; }");
        assert_eq!(d.head.unwrap().ret, CType::OwnedStr);
        assert_eq!(one("fn f() !void {}").head.unwrap().ret, CType::Void);
        assert_eq!(one("fn f(x: ?i64) void {}").unsupported.as_deref(), Some("parameter 1 has unsupported type ?i64"));
        assert_eq!(one("fn f(x: []u8) void {}").unsupported.as_deref(), Some("parameter 1 has type []u8, which V2's immutable string can't fill: take []const u8"));
        assert_eq!(one("fn f() i128 { return 0; }").unsupported.as_deref(), Some("the result has unsupported type i128"));
        assert_eq!(one("fn f() ?i64 { return null; }").unsupported.as_deref(), Some("the result has unsupported type ?i64"));
        assert!(one("fn f(x: anytype) void {}").head.is_err());
        assert!(one("fn f(comptime T: type, x: T) void {}").head.is_err());
        assert!(one("fn f() callconv(.naked) void {}").head.is_err());
        assert!(one("pub inline fn f(noalias x: i64, _: bool) callconv(.c) i64 { return x; }").head.is_ok());
    }

    #[test]
    fn rich_types() {
        // 15.3: slices, extern structs (in any order) by value and by pointer, callbacks.
        let body = "fn f(a: []const f64, b: []Pt, c: Pt, d: *const Pt, e: *Pt, g: *const fn (i64, Pt) callconv(.c) i64) []const Pt { return &.{}; }\nconst Pt = extern struct {\n    x: i32,\n    inner: [3]u8 = .{ 0, 0, 0 },\n    w: Wide,\n    pub fn len(self: Pt) i32 { return self.x; }\n};\nconst Wide = extern struct { v: f64 };\nconst Plain = struct { x: i32 };\nfn g(p: Plain) void {}\nfn h(xs: []const []const u8) void {}\nfn k(f: *const fn (i64) i64) void {}\nfn m(f: *const fn ([]const u8) callconv(.c) void) void {}\n";
        let defs = definitions(body);
        let f = defs[0].head.as_ref().unwrap();
        assert!(defs[0].unsupported.is_none(), "{:?}", defs[0].unsupported);
        let p = &f.params;
        assert!(p[0].slice && matches!(p[0].c, CTy::Ptr { konst: true, .. }) && p[0].non_null);
        assert!(p[1].slice && matches!(p[1].c, CTy::Ptr { konst: false, .. }));
        let CTy::Struct(pt) = &p[2].c else { panic!("{:?}", p[2].c) };
        assert_eq!((pt.size, pt.align, pt.fields[1].offset, pt.fields[2].offset), (16, 8, 4, 8));
        assert!(matches!(&p[3].c, CTy::Ptr { to, konst: true } if matches!(**to, CTy::Struct(_))));
        assert!(matches!(&p[4].c, CTy::Ptr { to, konst: false } if matches!(**to, CTy::Struct(_))));
        assert!(matches!(&p[5].c, CTy::Ptr { to, .. } if matches!(&**to, CTy::Func(fty) if fty.params.len() == 2)));
        assert!(f.ret_slice && matches!(&f.ret_c, CTy::Ptr { to, .. } if matches!(**to, CTy::Struct(_))));
        let why = |name: &str| defs.iter().find(|d| d.name == name).unwrap().unsupported.clone().unwrap();
        assert_eq!(why("g"), "parameter 1 has type Plain, which needs extern struct");
        assert_eq!(why("h"), "parameter 1 has unsupported type []const []const u8");
        assert_eq!(why("k"), "parameter 1: a callback must be callconv(.c)");
        assert!(why("m").starts_with("parameter 1: a callback's parameter type []const u8"), "{}", why("m"));
        // The shim reads each from its slot; a slice result goes out as its two words.
        let lib = library(body, &[("f", f)], &[]);
        for want in [
            "const __v2_a1: []const f64 = @as([*]const f64, @ptrFromInt(",
            "const __v2_a2: []Pt = @as([*]Pt, @ptrFromInt(",
            "const __v2_a3: Pt = @as(*align(1) const Pt, @ptrCast(__v2_a[2].p.?)).*;",
            "const __v2_a4: *const Pt = @ptrCast(@alignCast(__v2_a[3].p.?));",
            "const __v2_a5: *Pt = @ptrCast(@alignCast(@constCast(__v2_a[4].p.?)));",
            "const __v2_a6: *const fn (i64, Pt) callconv(.c) i64 = @ptrCast(__v2_a[5].p.?);",
            "__v2_w[1] = __v2_v.len;",
            "export fn __v2_free_bytes(",
            "pub const panic = __v2_std.debug.FullPanic(__v2_panic);",
        ] {
            assert!(lib.source.contains(want), "{want}\n{}", lib.source);
        }
    }

    #[test]
    fn what_the_review_found() {
        // 6.2's review. A field named `@"…"` is a field: a short layout would let Zig write past
        // V2's copy. A member V2 can't read refuses the struct.
        let defs = definitions("const Msg = extern struct { id: u8, @\"error\": u32, score: f64 };\nconst Esc = extern struct { @\"a\\x41\": u8 };\nfn f(m: Msg) void {}\nfn g(e: Esc) void {}\n");
        let msg = &defs[0].head.as_ref().unwrap().params[0].c;
        let CTy::Struct(d) = msg else { panic!("{msg:?}") };
        let fields: Vec<(&str, usize)> = d.fields.iter().map(|f| (&*f.name, f.offset)).collect();
        assert_eq!((fields, d.size), (vec![("id", 0), ("error", 4), ("score", 8)], 16));
        assert_eq!(defs[1].unsupported.as_deref(), Some("parameter 1 has type Esc, whose field @\"a\\x41\" V2 can't read"));
        // No struct of no size (libffi has no type for one), no `[0]T`, nothing past isize::MAX.
        let defs = definitions("const E = extern struct {};\nconst W = extern struct { e: E, x: i64 };\nconst Z = extern struct { z: [0]u8, x: i64 };\nconst Big = extern struct { data: [2305843009213693952]u64 };\nfn a(cb: *const fn (E, i64) callconv(.c) i64) void {}\nfn b(cb: *const fn (W) callconv(.c) i64) void {}\nfn c(e: E) void {}\nfn d(z: Z) void {}\nfn e(b: *const Big) void {}\n");
        let why: Vec<&str> = defs.iter().map(|d| d.unsupported.as_deref().unwrap()).collect();
        assert_eq!(why, [
            "parameter 1: a callback's parameter has type E, which has no fields",
            "parameter 1: a callback's parameter has type E, which has no fields",
            "parameter 1 has type E, which has no fields",
            "parameter 1 has type Z, whose field z has a type V2 can't lay out",
            "parameter 1 has type Big, which is too large to lay out",
        ]);
        // Types reach the shim from their tokens: spacing and comments inside one don't matter.
        let defs = definitions("fn t(xs: [] const i64) i64 { return 0; }\nfn ap(\n    f: *const fn (\n        a: i64, // the running total\n        b: i64,\n    ) callconv(.c) i64,\n) i64 { return 0; }\n");
        let t = defs[0].head.as_ref().unwrap();
        assert_eq!(&*t.params[0].spelling, "[]const i64");
        assert!(shim("t", t).contains("const __v2_a1: []const i64 = @as([*]const i64, @ptrFromInt(if (__v2_h1[0] == 0) @alignOf(i64) else"), "{}", shim("t", t));
        let ap = defs[1].head.as_ref().unwrap();
        assert_eq!(&*ap.params[0].spelling, "*const fn (a: i64, b: i64) callconv(.c) i64");
        // `*` leaves an `inline fn` out (15.2).
        let defs = definitions("pub inline fn sq(x: i64) i64 { return x * x; }\nfn v(x: i64) i64 { return sq(x); }\n");
        assert!(defs[0].is_inline && !defs[1].is_inline);
    }

    #[test]
    fn shims_discard_what_they_dont_use() {
        // Zig refuses an unused parameter and a discard of a used one.
        let defs = definitions("fn none() void {}\nfn div(a: i64, b: i64) !i64 { return @divTrunc(a, b); }\nfn name() []const u8 { return \"x\"; }\nfn pt() Pt { return .{ .x = 1 }; }\nconst Pt = extern struct { x: f64 };\n");
        let sig = |i: usize| defs[i].head.clone().unwrap();
        let none = shim("none", &sig(0));
        assert!(none.contains("_ = __v2_a;\n") && none.contains("_ = __v2_r;\n") && none.contains("_ = __v2_e;\n"), "{none}");
        let div = shim("div", &sig(1));
        assert!(!div.contains("_ = __v2_e;") && div.contains("catch |__v2_x|") && div.contains("@errorName(__v2_x)"), "{div}");
        let name = shim("name", &sig(2));
        assert!(name.contains("__v2_text(__v2_v, __v2_r, __v2_e);") && !name.contains("_ = __v2_e;"), "{name}");
        assert!(shim("pt", &sig(3)).contains("@as(*align(1) Pt, @ptrCast(@constCast(__v2_r.p.?))).* = __v2_v;"));
    }

    #[test]
    fn imports_and_programs() {
        let lib = library("fn f() i64 { return 1; }", &[], &["mean"]);
        // Its parameter is V2's name, so a body's own top-level `args_json` doesn't clash.
        assert!(lib.source.contains("fn mean(__v2_args: [:0]const u8) error{V2}![:0]const u8 {\n    return __v2_call(\"mean\", __v2_args);\n}\n"));
        assert_eq!((lib.body_line, lib.gen_line, lib.file), (1, 2, "unit.zig"));
        assert_eq!(lib.import_lines.len(), 1);
        let g = program("const std = @import(\"std\");\nstd.debug.print(\"hi\\n\", .{});", false);
        assert!(g.source.starts_with("pub fn main() !void {\nconst std = @import(\"std\");\nstd.debug.print(\"hi\\n\", .{});\n}\n// ---- generated by V2"), "{}", g.source);
        assert_eq!((g.body_line, g.gen_line), (2, 5));
        assert!(g.source.contains(PROGRAM_PANIC) && g.source.contains(PROGRAM_OPTIONS));
        // A program's own root `panic` or `std_options` wins; a wrapped body's are main's locals.
        let own = program("const std = @import(\"std\");\npub const std_options: std.Options = .{};\npub fn main() void {}\n", true);
        assert!(own.source.contains(PROGRAM_PANIC) && !own.source.contains(PROGRAM_OPTIONS), "{}", own.source);
        let both = program("pub const panic = @import(\"std\").debug.simple_panic;\npub const std_options = .{};\npub fn main() void {}\n", true);
        assert_eq!(both.source, "pub const panic = @import(\"std\").debug.simple_panic;\npub const std_options = .{};\npub fn main() void {}\n");
        assert_eq!(both.gen_line, 0);
        let lib = library("pub const panic = @import(\"std\").debug.simple_panic;\nfn f() void {}\n", &[], &[]);
        assert!(!lib.source.contains(LIBRARY_PANIC));
    }
}
