//! Rust blocks: signature extraction and generated sources (INTERNALS 15.3-15.5).
//!
//! A small tokenizer feeds a depth-0 item walk for `fn` heads; types are matched as token lists
//! (`&'a str` is `&str`). The generated `lib.rs` holds the body on lines 1..N (Rust has no
//! `#line`), then `mod v2`, one `catch_unwind` shim per export and the `__v2_*` functions.

use std::collections::HashMap;
use std::rc::Rc;

use super::c::Def;
use super::shims::{append, lay_out, matching, param, push, result, split_commas, Generated, Kind, K, T};
use crate::ffi::types::{CTy, CType, FnTy, Param, Sig, StructDef};

/// 15.3's tokenizer: `//` and nested `/* */` comments dropped; strings, raw strings, byte and
/// char literals as one token each; `'a` not followed by `'` is a lifetime.
fn tokenize(src: &str) -> Vec<T<'_>> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if src[i..].starts_with("//") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if src[i..].starts_with("/*") {
            let mut depth = 0usize;
            // By bytes: `i` may be inside a character of the comment.
            while i < b.len() {
                if b[i..].starts_with(b"/*") {
                    depth += 1;
                    i += 2;
                } else if b[i..].starts_with(b"*/") {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }
        let lo = i;
        // A raw identifier: `r#type`.
        if src[i..].starts_with("r#") && b.get(i + 2).is_some_and(|&x| x == b'_' || x.is_ascii_alphabetic()) {
            i += 2;
            while i < b.len() && (b[i] == b'_' || b[i].is_ascii_alphanumeric()) {
                i += 1;
            }
            push(&mut out, src, K::Ident(&src[lo..i]), lo, i);
            continue;
        }
        // Raw strings: r"…", r#"…"#, br#"…"#, cr#"…"#.
        let raw_at = if src[i..].starts_with("br") || src[i..].starts_with("cr") {
            Some(i + 2)
        } else if src[i..].starts_with('r') {
            Some(i + 1)
        } else {
            None
        };
        if let Some(mut j) = raw_at {
            let hashes = src[j..].bytes().take_while(|&x| x == b'#').count();
            j += hashes;
            if b.get(j) == Some(&b'"') {
                let close = format!("\"{}", "#".repeat(hashes));
                i = src[j + 1..].find(&close).map_or(b.len(), |k| j + 1 + k + close.len());
                push(&mut out, src, K::Literal, lo, i);
                continue;
            }
        }
        if c == b'"' || ((c == b'b' || c == b'c') && b.get(i + 1) == Some(&b'"')) {
            i += if c == b'"' { 1 } else { 2 };
            while i < b.len() && b[i] != b'"' {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 1).min(b.len());
            push(&mut out, src, K::Literal, lo, i);
            continue;
        }
        if c == b'\'' || (c == b'b' && b.get(i + 1) == Some(&b'\'')) {
            let start = i + if c == b'b' { 2 } else { 1 };
            // A char literal: one char or an escape, then `'`; otherwise a lifetime.
            let mut j = start;
            if b.get(j) == Some(&b'\\') {
                j += 2;
                while j < b.len() && b[j] != b'\'' && b[j] != b'\n' {
                    j += 1;
                }
            } else if let Some(ch) = src[j..].chars().next() {
                j += ch.len_utf8();
            }
            if b.get(j) == Some(&b'\'') {
                i = j + 1;
                push(&mut out, src, K::Literal, lo, i);
            } else {
                i = start;
                while i < b.len() && (b[i] == b'_' || b[i].is_ascii_alphanumeric()) {
                    i += 1;
                }
                push(&mut out, src, K::Lifetime, lo, i);
            }
            continue;
        }
        if c == b'_' || c.is_ascii_alphabetic() || c >= 0x80 {
            while i < b.len() && (b[i] == b'_' || b[i].is_ascii_alphanumeric() || b[i] >= 0x80) {
                i += 1;
            }
            push(&mut out, src, K::Ident(&src[lo..i]), lo, i);
            continue;
        }
        if c.is_ascii_digit() {
            while i < b.len() && (b[i] == b'_' || b[i] == b'.' || b[i].is_ascii_alphanumeric()) {
                i += 1;
            }
            push(&mut out, src, K::Literal, lo, i);
            continue;
        }
        if src[i..].starts_with("->") {
            i += 2;
            push(&mut out, src, K::Arrow, lo, i);
            continue;
        }
        let ch = src[i..].chars().next().unwrap_or(' ');
        i += ch.len_utf8();
        push(&mut out, src, K::Punct(ch), lo, i);
    }
    out
}

/// The brackets of Rust's types: the opening ones, then the closing ones.
const BRACKETS: (&str, &str) = ("([<", ")]>");

/// The index after the group that opens at `open` (`(`, `[` or `{`).
fn group_end(toks: &[T<'_>], open: usize) -> usize {
    let (o, c) = match toks[open].kind {
        K::Punct('(') => ('(', ')'),
        K::Punct('[') => ('[', ']'),
        _ => ('{', '}'),
    };
    let mut depth = 0usize;
    for (k, t) in toks.iter().enumerate().skip(open) {
        match t.kind {
            K::Punct(x) if x == o => depth += 1,
            K::Punct(x) if x == c => {
                depth -= 1;
                if depth == 0 {
                    return k + 1;
                }
            }
            _ => {}
        }
    }
    toks.len()
}

/// Every top-level `fn` of `body`, in order (15.3): an item starts after `;` or `}`; `#[…]` and
/// `#![…]` are skipped; any other `{` (`impl`, `mod`, a struct) is skipped whole.
pub fn definitions(body: &str) -> Vec<Def> {
    let toks = tokenize(body);
    let mut structs = Structs { src: body, items: repr_structs(body, &toks), made: HashMap::new() };
    let mut defs = Vec::new();
    let mut item: Vec<usize> = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        match toks[i].kind {
            K::Punct('#') => {
                let open = if matches!(toks.get(i + 1).map(|t| t.kind), Some(K::Punct('!'))) { i + 2 } else { i + 1 };
                if matches!(toks.get(open).map(|t| t.kind), Some(K::Punct('['))) {
                    i = group_end(&toks, open);
                    continue;
                }
                item.push(i);
            }
            K::Punct(';') => item.clear(),
            K::Punct('(') | K::Punct('[') => {
                let end = group_end(&toks, i);
                item.extend(i..end);
                i = end;
                continue;
            }
            K::Punct('{') => {
                if let Some(def) = function(body, &toks, &item, &mut structs) {
                    defs.push(def);
                }
                item.clear();
                i = group_end(&toks, i);
                continue;
            }
            _ => item.push(i),
        }
        i += 1;
    }
    defs
}

/// A struct item of the body (15.3): whether it is `#[repr(C)]`, and its fields' names and type
/// tokens.
struct RStruct {
    repr_c: bool,
    /// `packed` or `align` in its `#[repr(…)]`: a layout V2 doesn't follow.
    odd: Option<String>,
    /// Defined again, differently (under `#[cfg]`): V2 can't tell which one Rust builds.
    several: bool,
    fields: Vec<(String, Vec<usize>)>,
}

/// The body's structs, read once, and the layouts made of them (16.8's rules, as `repr(C)`).
struct Structs<'s> {
    src: &'s str,
    items: HashMap<String, RStruct>,
    made: HashMap<String, Rc<StructDef>>,
}

/// Every depth-0 `struct NAME { … }` of the body, with whether a `#[repr(C)]` precedes it.
fn repr_structs(body: &str, toks: &[T<'_>]) -> HashMap<String, RStruct> {
    let mut out: HashMap<String, RStruct> = HashMap::new();
    let mut item: Vec<usize> = Vec::new();
    let mut repr_c = false;
    let mut odd: Option<String> = None;
    let mut i = 0;
    while i < toks.len() {
        match toks[i].kind {
            K::Punct('#') => {
                let open = if matches!(toks.get(i + 1).map(|t| t.kind), Some(K::Punct('!'))) { i + 2 } else { i + 1 };
                if matches!(toks.get(open).map(|t| t.kind), Some(K::Punct('['))) {
                    let end = group_end(toks, open);
                    if toks.get(open + 1).map(|t| t.kind) == Some(K::Ident("repr")) {
                        repr_c |= toks[open..end].iter().any(|t| t.kind == K::Ident("C"));
                        if let Some(K::Ident(w)) = toks[open..end].iter().map(|t| t.kind).find(|k| matches!(k, K::Ident("packed" | "align"))) {
                            odd = Some(w.to_string());
                        }
                    }
                    i = end;
                    continue;
                }
            }
            K::Punct(';') => {
                item.clear();
                repr_c = false;
                odd = None;
            }
            K::Punct('(') | K::Punct('[') => {
                i = group_end(toks, i);
                item.push(usize::MAX);
                continue;
            }
            K::Punct('{') => {
                let end = group_end(toks, i);
                let n = item.len();
                if n >= 2 && item[n - 2] != usize::MAX && toks[item[n - 2]].kind == K::Ident("struct") {
                    if let Some(K::Ident(name)) = item.get(n - 1).filter(|&&x| x != usize::MAX).map(|&x| toks[x].kind) {
                        let inner: Vec<usize> = (i + 1..end.saturating_sub(1)).collect();
                        let mut fields = Vec::new();
                        for f in split_commas(toks, &inner, BRACKETS) {
                            // `#[…]` and `pub`/`pub(…)` before a field's name.
                            let mut k = 0;
                            while k < f.len() {
                                match toks[f[k]].kind {
                                    K::Punct('#') if matches!(f.get(k + 1).map(|&x| toks[x].kind), Some(K::Punct('['))) => {
                                        k = matching(toks, &f, k + 1, ("[", "]")).map_or(f.len(), |c| c + 1);
                                    }
                                    K::Ident("pub") if matches!(f.get(k + 1).map(|&x| toks[x].kind), Some(K::Punct('('))) => {
                                        k = matching(toks, &f, k + 1, ("(", ")")).map_or(f.len(), |c| c + 1);
                                    }
                                    K::Ident("pub") => k += 1,
                                    _ => break,
                                }
                            }
                            match (f.get(k).map(|&x| toks[x].kind), f.get(k + 1).map(|&x| toks[x].kind)) {
                                (Some(K::Ident(field)), Some(K::Punct(':'))) => fields.push((field.to_string(), f[k + 2..].to_vec())),
                                _ => fields.push((String::new(), Vec::new())),
                            }
                        }
                        let new = RStruct { repr_c, odd: odd.clone(), several: false, fields };
                        let same = |a: &RStruct, b: &RStruct| {
                            let texts = |s: &RStruct| s.fields.iter().map(|(n, t)| (n.clone(), text(body, toks, t))).collect::<Vec<_>>();
                            a.repr_c == b.repr_c && a.odd == b.odd && texts(a) == texts(b)
                        };
                        match out.get_mut(name) {
                            Some(old) => old.several |= !same(old, &new),
                            None => {
                                out.insert(name.to_string(), new);
                            }
                        }
                    }
                }
                item.clear();
                repr_c = false;
                odd = None;
                i = end;
                continue;
            }
            _ => item.push(i),
        }
        i += 1;
    }
    out
}

/// A Rust number or `bool` (15.3).
pub(super) fn scalar(w: &str) -> Option<CType> {
    Some(match w {
        "i8" => CType::Int { size: 1, signed: true },
        "u8" => CType::Int { size: 1, signed: false },
        "i16" => CType::Int { size: 2, signed: true },
        "u16" => CType::Int { size: 2, signed: false },
        "i32" => CType::Int { size: 4, signed: true },
        "u32" => CType::Int { size: 4, signed: false },
        "i64" | "isize" => CType::Int { size: 8, signed: true },
        "u64" | "usize" => CType::Int { size: 8, signed: false },
        "f32" => CType::F32,
        "f64" => CType::F64,
        "bool" => CType::Bool,
        _ => return None,
    })
}

impl Structs<'_> {
    /// The layout of the body's struct `name` (16.8's rules, which `repr(C)` follows), or why V2
    /// can't take it.
    fn layout(&mut self, toks: &[T<'_>], name: &str, depth: u32) -> Result<Rc<StructDef>, String> {
        if let Some(d) = self.made.get(name) {
            return Ok(d.clone());
        }
        // Not a struct of the body: the type as written is unsupported.
        let Some(item) = self.items.get(name) else { return Err(String::new()) };
        if item.several {
            return Err(format!("type {name}, which has several definitions (under #[cfg]), so V2 can't tell which one Rust builds"));
        }
        if let Some(w) = &item.odd {
            return Err(format!("type {name}, whose #[repr({w})] layout V2 can't follow: use #[repr(C)] alone"));
        }
        if depth > 32 {
            return Err(format!("type {name}, which contains itself"));
        }
        let repr_c = item.repr_c;
        let fields: Vec<(String, Vec<usize>)> = item.fields.iter().map(|(n, t)| (n.clone(), t.clone())).collect();
        let mut laid = Vec::new();
        for (field, ty) in fields {
            let t = self.field_type(toks, &ty, depth).ok_or_else(|| format!("type {name}, whose field '{field}' V2 can't take (numbers, bool, [T; N] and #[repr(C)] structs)"))?;
            laid.push((Rc::<str>::from(field), t));
        }
        if !repr_c {
            return Err(format!("type {name}: put #[repr(C)] above it"));
        }
        lay_out(&mut self.made, name, laid)
    }

    /// A struct field's type: a number, `bool`, `[T; N]`, a `#[repr(C)]` struct.
    fn field_type(&mut self, toks: &[T<'_>], ty: &[usize], depth: u32) -> Option<CTy> {
        let kinds: Vec<K<'_>> = ty.iter().map(|&x| toks[x].kind).collect();
        match kinds.as_slice() {
            [K::Ident(w)] => scalar(w).map(CTy::from_ctype).or_else(|| self.layout(toks, w, depth + 1).ok().map(CTy::Struct)),
            // `[T; N]`, N a number (a suffix such as `usize` allowed).
            [K::Punct('['), .., K::Literal, K::Punct(']')] => {
                let semi = ty.iter().rposition(|&x| toks[x].kind == K::Punct(';'))?;
                if semi + 3 != ty.len() {
                    return None;
                }
                let lit = toks[ty[semi + 1]];
                let n: usize = self.src[lit.lo..lit.hi].trim_end_matches(|c: char| c.is_ascii_alphabetic()).replace('_', "").parse().ok()?;
                let item = self.field_type(toks, &ty[1..semi], depth)?;
                (n > 0).then(|| CTy::Array(Rc::new(item), n))
            }
            _ => None,
        }
    }
}

/// An item type of a slice or a `Vec`: a number, `bool` or a `#[repr(C)]` struct.
fn item_type(toks: &[T<'_>], ty: &[usize], structs: &mut Structs<'_>) -> Result<CTy, String> {
    match ty.iter().map(|&x| toks[x].kind).collect::<Vec<_>>().as_slice() {
        [K::Ident(w)] => match scalar(w) {
            Some(t) => Ok(CTy::from_ctype(t)),
            None => structs.layout(toks, w, 0).map(CTy::Struct),
        },
        _ => Err(String::new()),
    }
}

/// A list's item, where it isn't copied back: as `item_type`, or text (V2's C strings, 15.4).
fn listed(toks: &[T<'_>], ty: &[usize], structs: &mut Structs<'_>) -> Result<CTy, String> {
    match ty.iter().map(|&x| toks[x].kind).collect::<Vec<_>>().as_slice() {
        [K::Ident("String")] | [K::Punct('&'), K::Ident("str")] => Ok(CTy::from_ctype(CType::Str)),
        _ => item_type(toks, ty, structs),
    }
}

/// Whether a list's items are text.
fn of_texts(list: &CTy) -> bool {
    matches!(list, CTy::Ptr { to, .. } if to.is_text_pointer())
}

/// A type's tokens as 15.3's table reads them: `Ok(None)` for one it doesn't have, `Err` with why
/// one can't be taken (`type Span: put #[repr(C)] above it`). `result`: a reference (but `&str`) or a
/// callback is a parameter type only, nothing or `()` a result only.
fn classify(body: &str, toks: &[T<'_>], ty: &[usize], structs: &mut Structs<'_>, result: bool) -> Result<Option<Kind>, String> {
    let ty: Vec<usize> = ty.iter().copied().filter(|&x| toks[x].kind != K::Lifetime).collect();
    let kinds: Vec<K<'_>> = ty.iter().map(|&x| toks[x].kind).collect();
    Ok(Some(match kinds.as_slice() {
        [] | [K::Punct('('), K::Punct(')')] if result => Kind::Void,
        [K::Ident("String")] | [K::Punct('&'), K::Ident("str")] => Kind::Text { mutable: false },
        [K::Punct('&'), K::Ident("String")] if !result => Kind::Text { mutable: false },
        [K::Ident(w)] => match scalar(w) {
            Some(t) => Kind::Scalar(t),
            None => Kind::Struct(structs.layout(toks, w, 0)?),
        },
        [K::Punct('&'), K::Punct('['), .., K::Punct(']')] if !result => Kind::Slice { item: listed(toks, &ty[2..ty.len() - 1], structs)?, mutable: false },
        [K::Punct('&'), K::Ident("mut"), K::Punct('['), .., K::Punct(']')] if !result => Kind::Slice { item: item_type(toks, &ty[3..ty.len() - 1], structs)?, mutable: true },
        [K::Ident("Vec"), K::Punct('<'), .., K::Punct('>')] => Kind::Slice { item: listed(toks, &ty[2..ty.len() - 1], structs)?, mutable: false },
        [K::Punct('&'), K::Ident("Vec"), K::Punct('<'), .., K::Punct('>')] if !result => Kind::Slice { item: listed(toks, &ty[3..ty.len() - 1], structs)?, mutable: false },
        // (V2's result slot has no null for a number, 15.4.)
        [K::Ident("Option"), K::Punct('<'), ..] if result => {
            return Err(format!("type {}: return a Result (.ok_or(\"not found\") makes one), or a value that means none", text(body, toks, &ty)));
        }
        [K::Punct('&'), K::Ident(w)] if !result && scalar(w).is_none() => Kind::Ptr(structs.layout(toks, w, 0)?, false),
        [K::Punct('&'), K::Ident("mut"), K::Ident(w)] if !result && scalar(w).is_none() && *w != "str" => Kind::Ptr(structs.layout(toks, w, 0)?, true),
        _ if !result && kinds.windows(2).any(|w| w == [K::Ident("fn"), K::Punct('(')]) => {
            let at = kinds.iter().position(|k| *k == K::Ident("fn")).expect("matched");
            let prefix = &kinds[..at];
            if !matches!(prefix, [K::Ident("extern"), K::Literal] | [K::Ident("unsafe"), K::Ident("extern"), K::Literal]) || !text(body, toks, &ty[at - 1..at]).contains("\"C\"") {
                return Err("a callback must be an extern \"C\" fn".into());
            }
            let open = at + 1;
            let close = matching(toks, &ty, open, BRACKETS).ok_or_else(String::new)?;
            let mut params = Vec::new();
            for p in split_commas(toks, &ty[open + 1..close], BRACKETS) {
                let p = match (p.first().map(|&x| toks[x].kind), p.get(1).map(|&x| toks[x].kind)) {
                    (Some(K::Ident(_)), Some(K::Punct(':'))) => p[2..].to_vec(),
                    _ => p,
                };
                let c = item_type(toks, &p, structs).map_err(|_| format!("a callback's parameter type {} isn't a number, bool or #[repr(C)] struct", text(body, toks, &p)))?;
                params.push(Param { ty: CType::Void, spelling: text(body, toks, &p).into(), name: None, non_null: false, char_buffer: false, c, decl: None, slice: false });
            }
            let ret = match kinds.get(close + 1) {
                None => CTy::Void,
                Some(K::Arrow) => {
                    let r = &ty[close + 2..];
                    match r.iter().map(|&x| toks[x].kind).collect::<Vec<_>>().as_slice() {
                        [K::Punct('('), K::Punct(')')] => CTy::Void,
                        [K::Ident(w)] if scalar(w).is_some() => CTy::from_ctype(scalar(w).expect("checked")),
                        _ => return Err(format!("a callback's result type {} isn't a number, bool or ()", text(body, toks, r))),
                    }
                }
                Some(_) => return Err(String::new()),
            };
            Kind::Fn(Rc::new(FnTy { ret, params, variadic: false }))
        }
        _ => return Ok(None),
    }))
}

/// A result type `Result<T, E>`, or an alias of it with `T` alone (`io::Result<T>`): `T`'s tokens, and `E` as written,
/// or the alias's path (`io::`, nothing for `Result<T>`), as only rustc knows its `E`. An enum or a struct `Result` at
/// the block's top level isn't one.
fn fallible(body: &str, toks: &[T<'_>], ret: &[usize]) -> Option<(Vec<usize>, String)> {
    let at = ret.windows(2).position(|w| toks[w[0]].kind == K::Ident("Result") && toks[w[1]].kind == K::Punct('<'))?;
    let path = &ret[..at];
    let mut depth = 0i32;
    let own = path.is_empty() && toks.windows(2).any(|w| {
        match w[0].kind {
            K::Punct('{') => depth += 1,
            K::Punct('}') => depth -= 1,
            _ => {}
        }
        depth == 0 && matches!(w[0].kind, K::Ident("enum" | "struct")) && w[1].kind == K::Ident("Result")
    });
    if own || !path.iter().all(|&x| matches!(toks[x].kind, K::Ident(_) | K::Punct(':'))) || matching(toks, ret, at + 1, BRACKETS) != Some(ret.len() - 1) {
        return None;
    }
    let mut args = split_commas(toks, &ret[at + 2..ret.len() - 1], BRACKETS).into_iter().filter(|a| toks[a[0]].kind != K::Lifetime);
    let value = args.next()?;
    let error = args.next();
    Some((value, text(body, toks, error.as_deref().unwrap_or(path))))
}

/// An item's tokens (before its `{`) as a `fn` head, if it is one.
fn function(body: &str, toks: &[T<'_>], item: &[usize], structs: &mut Structs<'_>) -> Option<Def> {
    let at = |k: usize| toks[item[k]].kind;
    let fn_at = (0..item.len()).find(|&k| at(k) == K::Ident("fn"))?;
    let name = match item.get(fn_at + 1).map(|&k| toks[k].kind) {
        Some(K::Ident(n)) => n.to_string(),
        _ => return None,
    };
    let line = toks[item[fn_at + 1]].line;
    let def = |head: Result<Sig, String>, unsupported: Option<String>| Some(Def { name: name.clone(), head, unsupported, rich: true, is_static: false, is_inline: false, line });
    // Qualifiers: `pub`, `pub(…)`, `const`, `extern "C"`; anything but `unsafe` and `async` makes the
    // head unreadable.
    let mut k = 0;
    while k < fn_at {
        match at(k) {
            K::Ident("pub") if matches!(item.get(k + 1).map(|&x| toks[x].kind), Some(K::Punct('('))) => {
                k = matching(toks, item, k + 1, ("(", ")")).unwrap_or(item.len());
            }
            K::Ident("pub") | K::Ident("const") => {}
            K::Ident("extern") if matches!(item.get(k + 1).map(|&x| toks[x].kind), Some(K::Literal)) => k += 1,
            K::Ident(w @ ("unsafe" | "async")) => return def(Err(String::new()), Some(format!("it is {w}"))),
            _ => return def(Err("its signature cannot be read".into()), None),
        }
        k += 1;
    }
    let mut open = fn_at + 2;
    let forever = |x: usize| toks[x].kind == K::Lifetime && &body[toks[x].lo..toks[x].hi] == "'static";
    if matches!(item.get(open).map(|&x| toks[x].kind), Some(K::Punct('<'))) {
        // `fn f<'a>(…)`: the types are read past its lifetimes, unless one has to be `'static`. `fn f<T>(…)`: generics.
        let end = matching(toks, item, open, ("<", ">")).unwrap_or(item.len());
        if !item[open + 1..end].iter().all(|&x| matches!(toks[x].kind, K::Lifetime | K::Punct(',' | ':' | '+')) && !forever(x)) {
            return def(Err(String::new()), Some("it is generic".into()));
        }
        open = end + 1;
    }
    if !matches!(item.get(open).map(|&x| toks[x].kind), Some(K::Punct('('))) {
        return def(Err("its signature cannot be read".into()), None);
    }
    let close = matching(toks, item, open, ("(", ")")).unwrap_or(item.len());
    let params_toks: Vec<usize> = item[open + 1..close].to_vec();
    let rest: Vec<usize> = item.get(close + 1..).map(<[usize]>::to_vec).unwrap_or_default();
    if rest.iter().any(|&x| toks[x].kind == K::Ident("where")) {
        return def(Err(String::new()), Some("it has a where clause".into()));
    }
    let ret_toks: &[usize] = match rest.first().map(|&x| toks[x].kind) {
        None => &[],
        Some(K::Arrow) => &rest[1..],
        Some(_) => return def(Err("its signature cannot be read".into()), None),
    };
    let mut params = Vec::new();
    let mut unsupported = None;
    for (n, p) in split_commas(toks, &params_toks, BRACKETS).into_iter().enumerate() {
        let mut p = p.as_slice();
        if matches!(p.first().map(|&x| toks[x].kind), Some(K::Ident("mut"))) {
            p = &p[1..];
        }
        let pname = match (p.first().map(|&x| toks[x].kind), p.get(1).map(|&x| toks[x].kind)) {
            (Some(K::Ident("_")), Some(K::Punct(':'))) => None,
            (Some(K::Ident(id)), Some(K::Punct(':'))) => Some(id.to_string()),
            _ => return def(Err("its signature cannot be read".into()), None),
        };
        let ty = &p[2..];
        let spelling = text(body, toks, ty);
        let kind = classify(body, toks, ty, structs, false);
        // V2's string, or its copy of a list or a dict, lives only during the call, so a parameter
        // that claims it for longer (a `&'static str`, which the function could keep) can't be
        // given one (15.3).
        if ty.iter().any(|&x| forever(x)) {
            let kept = match kind {
                Ok(Some(Kind::Text { .. })) => Some(("string", "&str".to_string())),
                Ok(Some(Kind::Slice { .. })) => Some(("list", without_lifetimes(&spelling))),
                Ok(Some(Kind::Ptr(..))) => Some(("dict", without_lifetimes(&spelling))),
                _ => None,
            };
            if let Some((what, instead)) = kept {
                unsupported.get_or_insert(format!("parameter {} has type {spelling}, but V2's {what} lives only during the call: take {instead}", n + 1));
            }
        }
        params.push(param(pname, &spelling, n + 1, kind, &mut unsupported));
    }
    let mut ret_spelling = if ret_toks.is_empty() { "()".to_string() } else { text(body, toks, ret_toks) };
    let failing = fallible(body, toks, ret_toks);
    let value = failing.as_ref().map_or(ret_toks, |(value, _)| value);
    let (ret, ret_c, ret_slice) = result(&ret_spelling, &text(body, toks, value), classify(body, toks, value, structs, true), &mut unsupported);
    // As 15.4's shim reads it.
    if let Some((value, error)) = &failing {
        ret_spelling = format!("Result<{}, {error}>", without_lifetimes(&text(body, toks, value)));
    }
    let sig = Sig { name: name.as_str().into(), ret, ret_spelling: ret_spelling.into(), params, ret_c, variadic: false, link: None, ret_slice };
    def(Ok(sig), unsupported)
}

/// A type as written without its lifetimes: `&[i64]` of `&'static [i64]`.
fn without_lifetimes(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\'' {
            while chars.peek().is_some_and(|c| c.is_alphanumeric() || *c == '_') {
                chars.next();
            }
            if chars.peek() == Some(&' ') {
                chars.next();
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The source text of some tokens, without comments and its whitespace collapsed: `&'a mut str`.
fn text(body: &str, toks: &[T<'_>], ids: &[usize]) -> String {
    let (Some(&a), Some(&b)) = (ids.first(), ids.last()) else { return String::new() };
    let mut out = String::new();
    for i in a..=b {
        let gap = if i > a { &body[toks[i - 1].hi..toks[i].lo] } else { "" };
        let word = |i: usize| !matches!(toks[i].kind, K::Punct(_));
        if !gap.is_empty() && (gap.trim().is_empty() || word(i - 1) && word(i)) {
            out.push(' ');
        }
        out.push_str(&body[toks[i].lo..toks[i].hi]);
    }
    out
}

/// `mod v2` (15.4): the host API, the error slot and the panic hook's state. Absolute paths
/// throughout, so the body's `use` lines can't clash.
const MOD_V2: &str = r#"
#[allow(dead_code)]
mod v2 {
    /// One argument or the result of a shim (15.4), as `v2.h`'s `v2_slot`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub union Slot {
        pub i: i64,
        pub u: u64,
        pub d: f64,
        pub p: *const ::std::ffi::c_void,
    }
    #[repr(C)]
    pub struct HostApi {
        pub unit: u64,
        pub call: unsafe extern "C" fn(u64, *const ::std::os::raw::c_char, *const ::std::os::raw::c_char) -> *const ::std::os::raw::c_char,
        pub last_error: unsafe extern "C" fn() -> *const ::std::os::raw::c_char,
    }
    pub static API: ::std::sync::atomic::AtomicPtr<HostApi> = ::std::sync::atomic::AtomicPtr::new(::std::ptr::null_mut());
    ::std::thread_local! {
        pub static IN_SHIM: ::std::cell::Cell<bool> = ::std::cell::Cell::new(false);
        pub static PANIC_LINE: ::std::cell::Cell<u32> = ::std::cell::Cell::new(0);
        static TEXTS: ::std::cell::RefCell<::std::vec::Vec<::std::ffi::CString>> = ::std::cell::RefCell::new(::std::vec::Vec::new());
    }
    /// The texts of a list from V2 (strs, so UTF-8), as its two words `{data, length}`.
    pub fn texts<'a, T: ::std::convert::From<&'a str>>(list: *const ::std::ffi::c_void) -> ::std::vec::Vec<T> {
        let list = list as *const usize;
        let (data, length) = unsafe { (*list as *const *const ::std::os::raw::c_char, *list.add(1)) };
        (0..length).map(|i| T::from(unsafe { ::std::ffi::CStr::from_ptr(*data.add(i)) }.to_str().unwrap())).collect()
    }
    /// A list of texts for V2, as C strings; they live until V2 has read them (`free_texts`).
    pub fn give_texts<T: ::std::convert::AsRef<str>>(list: ::std::vec::Vec<T>) -> ::std::result::Result<::std::vec::Vec<*const ::std::os::raw::c_char>, (&'static str, ::std::string::String)> {
        let texts: ::std::result::Result<::std::vec::Vec<_>, _> = list.iter().map(|s| ::std::ffi::CString::new(s.as_ref())).collect();
        let texts = texts.map_err(|_| ("V2:ConvertError", ::std::string::String::from("a returned string has a NUL byte")))?;
        let given = texts.iter().map(|s| s.as_ptr()).collect();
        TEXTS.with(|t| *t.borrow_mut() = texts);
        ::std::result::Result::Ok(given)
    }
    pub fn free_texts() {
        TEXTS.with(|t| *t.borrow_mut() = ::std::vec::Vec::new());
    }
    pub fn call(name: &str, args_json: &str) -> ::std::result::Result<::std::string::String, ::std::string::String> {
        let api = API.load(::std::sync::atomic::Ordering::SeqCst);
        if api.is_null() {
            return ::std::result::Result::Err(::std::string::String::from("V2 host API not initialized"));
        }
        let name = ::std::ffi::CString::new(name).map_err(|_| ::std::string::String::from("a name with a NUL byte"))?;
        let args = ::std::ffi::CString::new(args_json).map_err(|_| ::std::string::String::from("args_json has a NUL byte"))?;
        unsafe {
            let api = &*api;
            let r = (api.call)(api.unit, name.as_ptr(), args.as_ptr());
            if r.is_null() {
                let e = (api.last_error)();
                return ::std::result::Result::Err(if e.is_null() { ::std::string::String::new() } else { ::std::ffi::CStr::from_ptr(e).to_string_lossy().into_owned() });
            }
            ::std::result::Result::Ok(::std::ffi::CStr::from_ptr(r).to_string_lossy().into_owned())
        }
    }
    pub fn set_err(slot: *mut *mut ::std::os::raw::c_char, ty: &str, line: u32, message: &str) {
        let line = if line == 0 { ::std::string::String::new() } else { line.to_string() };
        let text = ::std::format!("{}\n{}\n{}", ty, line, message).replace('\0', "\\0");
        if let ::std::result::Result::Ok(c) = ::std::ffi::CString::new(text) {
            unsafe { *slot = c.into_raw(); }
        }
    }
    /// An `Err` as text: by its Display, else by its Debug. Of the methods `__v2_text` of a `&Shown`, a type's own
    /// comes before a trait's, and that before one that needs another `&`.
    pub struct Shown<'a, E: ?Sized>(pub &'a E);
    impl<E: ::std::fmt::Display + ?Sized> Shown<'_, E> {
        pub fn __v2_text(&self) -> ::std::string::String {
            ::std::format!("{}", self.0)
        }
    }
    pub trait Debugged {
        fn __v2_text(&self) -> ::std::string::String;
    }
    impl<E: ::std::fmt::Debug + ?Sized> Debugged for Shown<'_, E> {
        fn __v2_text(&self) -> ::std::string::String {
            ::std::format!("{:?}", self.0)
        }
    }
    pub trait Textless {
        fn __v2_text(&self) -> ::std::string::String;
    }
    impl<E: ?Sized> Textless for &Shown<'_, E> {
        fn __v2_text(&self) -> ::std::string::String {
            ::std::string::String::from("an error without a text (its type has neither Display nor Debug)")
        }
    }
    /// The name of the error type of `io::Result<T>`, say: without its paths (`Box<dyn Error>`), but `io::Error`.
    pub fn name_of<E: ?Sized>(_: &E, path: &str) -> ::std::string::String {
        let words = ::std::any::type_name::<E>().split_inclusive(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'));
        let name = words.map(|w| w.rsplit("::").next().unwrap_or(w)).collect::<::std::string::String>();
        // (An older Rust writes `dyn Error+Send`.)
        let name = name.replace(" + ", "+").replace('+', " + ");
        if name == "Error" { ::std::format!("{}Error", path) } else { name }
    }
    pub fn payload(p: &(dyn ::std::any::Any + ::std::marker::Send)) -> ::std::string::String {
        if let ::std::option::Option::Some(s) = p.downcast_ref::<&str>() {
            (*s).to_string()
        } else if let ::std::option::Option::Some(s) = p.downcast_ref::<::std::string::String>() {
            s.clone()
        } else {
            ::std::string::String::from("Box<dyn Any>")
        }
    }
}
"#;

/// The `__v2_*` functions (15.4): `__v2_init` stores the API and installs the panic hook, which
/// inside a shim prints nothing and records the panic's line in `lib.rs` (its body lines).
const TAIL: &str = r#"#[no_mangle]
pub extern "C" fn __v2_init(__v2_api: *const v2::HostApi) {
    v2::API.store(__v2_api as *mut v2::HostApi, ::std::sync::atomic::Ordering::SeqCst);
    let __v2_default = ::std::panic::take_hook();
    ::std::panic::set_hook(::std::boxed::Box::new(move |__v2_info| {
        if v2::IN_SHIM.with(|__v2_s| __v2_s.get()) {
            // The latest panic's line in lib.rs, or 0 for one elsewhere (in std).
            let __v2_line = __v2_info.location().filter(|__v2_l| __v2_l.file().ends_with("lib.rs")).map_or(0, |__v2_l| __v2_l.line());
            v2::PANIC_LINE.with(|__v2_l| __v2_l.set(__v2_line));
        } else {
            __v2_default(__v2_info)
        }
    }));
}
#[no_mangle]
pub extern "C" fn __v2_free(__v2_p: *mut ::std::os::raw::c_char) {
    if !__v2_p.is_null() {
        unsafe { ::std::mem::drop(::std::ffi::CString::from_raw(__v2_p)); }
    }
}
#[no_mangle]
pub extern "C" fn __v2_flush() -> i32 {
    match ::std::io::Write::flush(&mut ::std::io::stdout()) {
        ::std::result::Result::Ok(()) => 0,
        ::std::result::Result::Err(_) => 1,
    }
}
"#;

/// One export's shim: its arguments turned into Rust values, the call inside `catch_unwind`, the
/// result as the C ABI takes it; a panic or a bad string goes to the error slot.
fn shim(name: &str, sig: &Sig) -> String {
    // Every name the shim binds starts with `__v2`, which 15.2 reserves, and the export is called
    // by its path: a user's function, static or struct of any other name can't clash. One
    // signature for every export (15.4): the arguments come out of their `v2::Slot`s.
    let mut setup = String::new();
    let mut args = Vec::new();
    for (k, p) in sig.params.iter().enumerate() {
        let n = k + 1;
        let read = |field: &str| format!("unsafe {{ (*__v2_a.add({k})).{field} }}");
        // 15.4's rich parameters, spelled from the type as written.
        if let Some(setup_line) = rich_arg(p, k, n) {
            setup.push_str(&setup_line);
            args.push(format!("__v2_a{n}"));
            continue;
        }
        match p.ty {
            CType::Str => {
                setup.push_str(&format!(
                    "        let __v2_p{n} = {} as *const ::std::os::raw::c_char;\n        let __v2_s{n} = match unsafe {{ ::std::ffi::CStr::from_ptr(__v2_p{n}) }}.to_str() {{ ::std::result::Result::Ok(__v2_x) => __v2_x, ::std::result::Result::Err(_) => return ::std::result::Result::Err((\"V2:ConvertError\", ::std::string::String::from(\"argument {n} is not valid UTF-8\"))) }};\n",
                    read("p")
                ));
                // A `&String` is one to a `String` that lives as long as V2's text.
                let by_ref = p.spelling.starts_with('&');
                if p.spelling.ends_with("String") {
                    setup.push_str(&format!("        let __v2_s{n} = {}::std::borrow::ToOwned::to_owned(__v2_s{n});\n", if by_ref { "&" } else { "" }));
                }
                args.push(format!("__v2_s{n}"));
                continue;
            }
            CType::Int { signed: true, .. } => setup.push_str(&format!("        let __v2_a{n} = {} as {};\n", read("i"), p.spelling)),
            CType::Int { signed: false, .. } => setup.push_str(&format!("        let __v2_a{n} = {} as {};\n", read("u"), p.spelling)),
            CType::F64 => setup.push_str(&format!("        let __v2_a{n} = {};\n", read("d"))),
            CType::F32 => setup.push_str(&format!("        let __v2_a{n} = {} as f32;\n", read("d"))),
            // Bool (no other type is a parameter of an export, 15.3).
            _ => setup.push_str(&format!("        let __v2_a{n} = {} != 0;\n", read("i"))),
        }
        args.push(format!("__v2_a{n}"));
    }
    let mut call = format!("crate::{name}({})", args.join(", "));
    let mut ret_type = &*sig.ret_spelling;
    if let Some((value, error)) = ret_type.strip_prefix("Result<").and_then(|r| r.strip_suffix('>')?.split_once(", ")) {
        let alias = error.is_empty() || error.ends_with("::");
        let error = if alias { format!("&v2::name_of(&__v2_e, {error:?})") } else { format!("{error:?}") };
        setup.push_str(&format!(
            "        let __v2_k: {value} = match {call} {{\n            ::std::result::Result::Ok(__v2_k) => __v2_k,\n            ::std::result::Result::Err(__v2_e) => {{\n                use crate::v2::*;\n                set_err(__v2_err, {error}, 0, &(&Shown(&__v2_e)).__v2_text());\n                return ::std::result::Result::Ok(());\n            }}\n        }};\n"
        ));
        (call, ret_type) = ("__v2_k".to_string(), value);
    }
    if of_texts(&sig.ret_c) {
        (call, ret_type) = (format!("v2::give_texts({call})?"), "Vec<*const ::std::os::raw::c_char>");
    }
    let store = |field: &str, cast: &str| format!("        let __v2_v = {call};\n        unsafe {{ (*__v2_ret).{field} = __v2_v{cast}; }}\n        ::std::result::Result::Ok(())\n");
    let value = match sig.ret {
        // A `Vec<T>`: its pointer and length into the two words V2's result slot points at.
        CType::Ptr if sig.ret_slice => format!(
            "        let __v2_v: ::std::boxed::Box<[{item}]> = {call}.into_boxed_slice();\n        let __v2_n = __v2_v.len();\n        let __v2_d = ::std::boxed::Box::into_raw(__v2_v) as *mut {item} as usize;\n        unsafe {{\n            let __v2_w = (*__v2_ret).p as *mut usize;\n            __v2_w.write(__v2_d);\n            __v2_w.add(1).write(__v2_n);\n        }}\n        ::std::result::Result::Ok(())\n",
            item = inside(ret_type, '<', '>')
        ),
        // A struct into V2's buffer.
        CType::Struct => format!("        let __v2_v = {call};\n        unsafe {{ ::std::ptr::write_unaligned((*__v2_ret).p as *mut {ret_type}, __v2_v); }}\n        ::std::result::Result::Ok(())\n"),
        CType::Void => format!("        let () = {call};\n        ::std::result::Result::Ok(())\n"),
        CType::OwnedStr => format!(
            "        match ::std::ffi::CString::new({call}) {{ ::std::result::Result::Ok(__v2_c) => {{ unsafe {{ (*__v2_ret).p = __v2_c.into_raw() as *const ::std::ffi::c_void; }} ::std::result::Result::Ok(()) }} ::std::result::Result::Err(__v2_e) => ::std::result::Result::Err((\"V2:ConvertError\", ::std::format!(\"the returned string has a NUL byte at index {{}}\", __v2_e.nul_position()))) }}\n"
        ),
        CType::Int { signed: true, .. } | CType::Bool => store("i", " as i64"),
        CType::Int { signed: false, .. } => store("u", " as u64"),
        CType::F64 => store("d", ""),
        // F32 (text is `OwnedStr`, 15.3).
        _ => store("d", " as f64"),
    };
    // A panic's payload is forgotten, not dropped: a payload whose Drop panics would abort V2.
    format!(
        "#[no_mangle]\npub extern \"C\" fn __v2x_{name}(__v2_a: *const v2::Slot, __v2_ret: *mut v2::Slot, __v2_err: *mut *mut ::std::os::raw::c_char) {{\n    let _ = (__v2_a, __v2_ret);\n    let __v2_was = v2::IN_SHIM.with(|__v2_f| __v2_f.replace(true));\n    v2::PANIC_LINE.with(|__v2_l| __v2_l.set(0));\n    let __v2_r = ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| -> ::std::result::Result<(), (&'static str, ::std::string::String)> {{\n{setup}{value}    }}));\n    v2::IN_SHIM.with(|__v2_f| __v2_f.set(__v2_was));\n    match __v2_r {{\n        ::std::result::Result::Ok(::std::result::Result::Ok(())) => {{}}\n        ::std::result::Result::Ok(::std::result::Result::Err((__v2_t, __v2_m))) => v2::set_err(__v2_err, __v2_t, 0, &__v2_m),\n        ::std::result::Result::Err(__v2_p) => {{\n            let __v2_line = v2::PANIC_LINE.with(|__v2_l| __v2_l.replace(0));\n            v2::set_err(__v2_err, \"panic\", __v2_line, &v2::payload(&*__v2_p));\n            ::std::mem::forget(__v2_p);\n        }}\n    }}\n}}\n"
    )
}

/// A dependency a `@rust` block names in a `// crate:` line (15.7).
pub struct Crate {
    /// As `Cargo.toml`'s `[dependencies]` line, a `path` made absolute: `rand = "0.8"`.
    pub line: String,
    /// A `path` crate's folder, whose files are part of the cache key (15.6).
    pub path: Option<std::path::PathBuf>,
}

/// The `// crate: NAME = SPEC` lines of a body (15.7), `SPEC` a version string or an inline
/// table, a relative `path` from `dir` (the `.v2` file's folder); or the first line V2 can't
/// read (1-based), with why.
pub fn crates(body: &str, dir: &std::path::Path) -> Result<Vec<Crate>, (u32, String)> {
    let mut out = Vec::new();
    for (i, l) in body.lines().enumerate() {
        let Some(rest) = l.trim_start().strip_prefix("// crate:") else { continue };
        let at = i as u32 + 1;
        let table: toml::Table = toml::from_str(rest.trim()).map_err(|e| (at, e.message().to_string()))?;
        let mut entries = table.into_iter();
        let (Some((name, mut spec)), None) = (entries.next(), entries.next()) else { return Err((at, "expected one crate, as name = \"version\"".into())) };
        let mut path = None;
        match &mut spec {
            toml::Value::String(_) => {}
            toml::Value::Table(t) => {
                if let Some(toml::Value::String(p)) = t.get_mut("path") {
                    let full = dir.join(&*p);
                    *p = full.to_string_lossy().into_owned();
                    path = Some(full);
                }
            }
            _ => return Err((at, "expected a version string or a table, as Cargo.toml's [dependencies] has".into())),
        }
        let spec = match spec {
            toml::Value::Table(t) => {
                let items: Vec<String> = t.iter().map(|(k, v)| format!("{k} = {v}")).collect();
                format!("{{ {} }}", items.join(", "))
            }
            v => v.to_string(),
        };
        out.push(Crate { line: format!("{name} = {spec}"), path });
    }
    Ok(out)
}

/// The text between the first `open` and the last `close` of a type: `f64` of `&mut [f64]`.
fn inside(spelling: &str, open: char, close: char) -> &str {
    match (spelling.find(open), spelling.rfind(close)) {
        (Some(a), Some(b)) if a < b => spelling[a + 1..b].trim(),
        _ => spelling,
    }
}

/// A rich parameter's line in the shim (15.4), or `None` for one of 15.3's table: a slice from
/// V2's two words `{data, len}`, a struct read from V2's copy, a reference to it, a callback's
/// pointer transmuted.
fn rich_arg(p: &Param, k: usize, n: usize) -> Option<String> {
    let slot = format!("(*__v2_a.add({k})).p");
    let s = &*p.spelling;
    Some(if p.slice && of_texts(&p.c) {
        let item = if s.contains("String") { "::std::string::String" } else { "&str" };
        let by_ref = if s.starts_with('&') { "&" } else { "" };
        format!("        let __v2_a{n}: ::std::vec::Vec<{item}> = v2::texts(unsafe {{ {slot} }});\n        let __v2_a{n} = {by_ref}__v2_a{n};\n")
    } else if p.slice {
        // `Vec<T>` or `&Vec<T>`, else a slice.
        let vec = s.ends_with('>');
        let item = if vec { inside(s, '<', '>') } else { inside(s, '[', ']') };
        let head = format!("        let __v2_h{n} = unsafe {{ {slot} }} as *const usize;\n");
        let body = if vec && s.starts_with('&') {
            // Over V2's own items: the function only borrows them, so nothing may be dropped or freed.
            format!("let __v2_a{n} = ::std::mem::ManuallyDrop::new(unsafe {{ ::std::vec::Vec::from_raw_parts(*__v2_h{n} as *mut {item}, *__v2_h{n}.add(1), *__v2_h{n}.add(1)) }}); let __v2_a{n}: &::std::vec::Vec<{item}> = &__v2_a{n};")
        } else if vec {
            format!("let __v2_a{n}: ::std::vec::Vec<{item}> = unsafe {{ let __v2_d = *__v2_h{n} as *const {item}; (0..*__v2_h{n}.add(1)).map(|__v2_i| ::std::ptr::read(__v2_d.add(__v2_i))).collect() }};")
        } else if matches!(p.c, CTy::Ptr { konst: false, .. }) {
            format!("let __v2_a{n} = unsafe {{ ::std::slice::from_raw_parts_mut(*__v2_h{n} as *mut {item}, *__v2_h{n}.add(1)) }};")
        } else {
            format!("let __v2_a{n} = unsafe {{ ::std::slice::from_raw_parts(*__v2_h{n} as *const {item}, *__v2_h{n}.add(1)) }};")
        };
        format!("{head}        {body}\n")
    } else {
        match (&p.ty, &p.c) {
            (CType::Struct, _) => format!("        let __v2_a{n} = unsafe {{ ::std::ptr::read_unaligned({slot} as *const {s}) }};\n"),
            (CType::Ptr, CTy::Ptr { to, konst }) if matches!(**to, CTy::Struct(_)) => {
                let name = s.split_whitespace().last().unwrap_or(s).trim_start_matches('&');
                if *konst {
                    format!("        let __v2_a{n} = unsafe {{ &*({slot} as *const {name}) }};\n")
                } else {
                    format!("        let __v2_a{n} = unsafe {{ &mut *({slot} as *mut {name}) }};\n")
                }
            }
            (CType::Ptr, _) => format!("        let __v2_a{n} = unsafe {{ ::std::mem::transmute::<*const ::std::ffi::c_void, {s}>({slot}) }};\n"),
            _ => return None,
        }
    })
}

/// `__v2_free_bytes` (15.4): a `Vec` result's memory, given back once V2 has read it.
const FREE_BYTES: &str = r#"#[no_mangle]
pub extern "C" fn __v2_free_bytes(__v2_p: *mut u8, __v2_size: usize, __v2_align: usize) {
    v2::free_texts();
    if __v2_size != 0 {
        unsafe { ::std::alloc::dealloc(__v2_p, ::std::alloc::Layout::from_size_align_unchecked(__v2_size, __v2_align)); }
    }
}
"#;

/// The edition a block is compiled in, an `--edition` in the `flags` or else 2021, and the flags without it: rustc
/// takes one, and with crates it is Cargo.toml's (15.7).
pub fn edition(flags: &[String]) -> (String, Vec<String>) {
    let (mut edition, mut rest) = ("2021".to_string(), Vec::new());
    let mut flags = flags.iter();
    while let Some(flag) = flags.next() {
        match flag.strip_prefix("--edition") {
            Some("") => edition = flags.next().cloned().unwrap_or_default(),
            Some(named) if named.starts_with('=') => edition = named[1..].into(),
            _ => rest.push(flag.clone()),
        }
    }
    (edition, rest)
}

/// Library mode (15.4): `lib.rs` = the body on lines 1..N, then `mod v2`, the shims and the tail.
pub fn library(body: &str, exports: &[(&str, &Sig)], imports: &[&str], edition: &str, unlike: &[String]) -> Generated {
    let body_lines = body.lines().count() as u32;
    let nl = if body.ends_with('\n') || body.is_empty() { "" } else { "\n" };
    let mut gen = String::from(MOD_V2);
    // One function per inner `@import`, by its local name (DOCS 11.6).
    let import = |n: &str| format!("#[allow(dead_code)]\nfn {n}(args_json: &str) -> ::std::result::Result<::std::string::String, ::std::string::String> {{\n    v2::call(\"{n}\", args_json)\n}}\n");
    let import_lines = append(&mut gen, imports.iter().map(|n| (n.to_string(), import(n))));
    let shim_lines = append(&mut gen, exports.iter().enumerate().map(|(i, (name, sig))| (i, shim(name, sig))));
    gen.push_str(TAIL);
    if exports.iter().any(|(_, s)| s.ret_slice) {
        gen.push_str(FREE_BYTES);
    }
    if !unlike.is_empty() {
        let list = format!("{}\0", unlike.join("\n"));
        gen.push_str(&format!("#[no_mangle]\npub static __v2_unlike: [u8; {}] = {:?};\n", list.len(), list.as_bytes()));
    }
    // The edition 2024 wants it so; Rust 1.56 can't read it.
    if edition >= "2024" {
        gen = gen.replace("#[no_mangle]", "#[unsafe(no_mangle)]");
    }
    Generated { source: format!("{body}{nl}{gen}"), header: None, extra: Vec::new(), prelude: gen.clone(), shim_lines, import_lines, file: "lib.rs", body_line: 1, gen_line: body_lines + 1 }
}

/// Program mode (15.5): a body with `fn main` as it is; one without, inside `fn main() { … }`,
/// where its helper functions and `use` lines are legal too.
pub fn program(body: &str, has_main: bool) -> Generated {
    let nl = if body.ends_with('\n') || body.is_empty() { "" } else { "\n" };
    if has_main {
        return Generated { source: format!("{body}{nl}"), header: None, extra: Vec::new(), prelude: String::new(), shim_lines: Vec::new(), import_lines: Vec::new(), file: "main.rs", body_line: 1, gen_line: 0 };
    }
    let (head, tail) = ("fn main() {\n", "}\n");
    Generated { source: format!("{head}{body}{nl}{tail}"), header: None, extra: Vec::new(), prelude: format!("{head}\u{0}{tail}"), shim_lines: Vec::new(), import_lines: Vec::new(), file: "main.rs", body_line: 2, gen_line: 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(body: &str) -> Vec<String> {
        definitions(body).into_iter().map(|d| d.name).collect()
    }

    #[test]
    fn a_comment_holds_any_character() {
        assert_eq!(names("/* ż */ fn a() {} /* é /* 漢 */ ü */ fn b() {} // ł\nfn c() {} /* ż"), ["a", "b", "c"]);
    }

    #[test]
    fn items_at_depth_zero() {
        let body = "use std::collections::HashMap;\n#[inline]\npub fn count(limit: u32) -> u32 { if limit > 0 { 1 } else { 0 } }\nconst N: [u8; 2] = [1, 2];\nstruct S { a: i32 }\nimpl S { fn inner(&self) -> i32 { self.a } }\nmod m { pub fn hidden() {} }\nfn s(x: &'_ str) -> usize { x.len() } // fn fake() {}\n/* fn nope() { /* nested */ } */\nfn main() { let c = '{'; let s = \"}\"; let r = r#\"}\"#; }\n";
        assert_eq!(names(body), ["count", "s", "main"]);
        let d = definitions(body);
        let s = d[1].head.as_ref().unwrap();
        assert_eq!((s.params[0].ty, s.ret, d[1].unsupported.is_none()), (CType::Str, CType::Int { size: 8, signed: false }, true));
    }

    #[test]
    fn c_string_literals() {
        // Rust 1.77's C strings: `cr"C:\temp\"` is raw (its `\"` ends it), `c"…"` escapes.
        let body = "const DIR: &std::ffi::CStr = cr\"C:\\temp\\\";\nconst B: &std::ffi::CStr = c\"{\\\"\";\nfn after(x: i32) -> i32 { x }\n";
        assert_eq!(names(body), ["after"]);
    }

    #[test]
    fn types_and_heads() {
        let one = |body: &str| definitions(body).remove(0);
        let d = one("fn f(s: String) -> String { s }");
        let s = d.head.unwrap();
        assert_eq!((s.params[0].ty, s.params[0].non_null, s.ret), (CType::Str, true, CType::OwnedStr));
        assert_eq!(one("fn f(s: &mut str) {}").unsupported.as_deref(), Some("parameter 1 has unsupported type &mut str"));
        assert_eq!(one("fn f(s: &'static str) {}").unsupported.as_deref(), Some("parameter 1 has type &'static str, but V2's string lives only during the call: take &str"));
        // Lifetimes are read past, but for a parameter's `'static`; `&str` results are copied; `&String` and `&Vec<T>` are
        // references to V2's copies.
        for ok in ["fn f() -> &'static str { \"\" }", "fn f<'a, 'b: 'a>(x: &'a str, y: &'b String) -> &'a str { x }", "fn f<'a>(x: &'a Vec<i64>) -> i64 { x[0] }"] {
            let d = one(ok);
            assert!(d.head.is_ok() && d.unsupported.is_none(), "{ok}: {:?}", d.unsupported);
        }
        assert_eq!(one("fn f(s: &'static String) {}").unsupported.as_deref(), Some("parameter 1 has type &'static String, but V2's string lives only during the call: take &str"));
        assert_eq!(one("fn f(v: &'static Vec<i64>) {}").unsupported.as_deref(), Some("parameter 1 has type &'static Vec<i64>, but V2's list lives only during the call: take &Vec<i64>"));
        assert_eq!(one("fn f() -> &'static String { todo!() }").unsupported.as_deref(), Some("the result has unsupported type &'static String"));
        assert_eq!(one("fn f(s: &mut String) {}").unsupported.as_deref(), Some("parameter 1 has unsupported type &mut String"));
        assert_eq!(one("fn f(v: Vec<i32>, n: i128) {}").unsupported.as_deref(), Some("parameter 2 has unsupported type i128"));
        for (body, why) in [
            ("fn f<T>(x: T) {}", "it is generic"),
            ("fn f<'a: 'static>(x: &'a str) {}", "it is generic"),
            ("fn f<'a, T>(x: &'a T) {}", "it is generic"),
            ("pub unsafe fn f() {}", "it is unsafe"),
            ("async fn f() {}", "it is async"),
            ("fn f(x: i32) -> i32 where i32: Copy { x }", "it has a where clause"),
            // A struct's fields come first: with one that V2 can't take, `#[repr(C)]` wouldn't help.
            ("struct P { name: String }\nfn f(p: &P) {}", "parameter 1 has type P, whose field 'name' V2 can't take (numbers, bool, [T; N] and #[repr(C)] structs)"),
        ] {
            assert_eq!(one(body).unsupported.as_deref(), Some(why), "{body}");
        }
        assert!(one("pub(crate) extern \"C\" fn f(mut x: i32, _: bool) {}").head.is_ok());
        assert_eq!(one("fn f() -> ! { loop {} }").unsupported.as_deref(), Some("the result has unsupported type !"));
    }

    #[test]
    fn results_that_can_fail() {
        // `T` is the result's type, `E` or an alias's path what the shim names the error by (15.4).
        let one = |ret: &str| definitions(&format!("fn f() -> {ret} {{ todo!() }}")).remove(0);
        for (ret, ty, read) in [
            ("Result<u16, String>", CType::Int { size: 2, signed: false }, "Result<u16, String>"),
            ("std::result::Result<(), Box<dyn Fn(i32, i32) -> i32>>", CType::Void, "Result<(), Box<dyn Fn(i32, i32) -> i32>>"),
            ("Result<&'static str, &'static str>", CType::OwnedStr, "Result<&str, &'static str>"),
            ("std::io::Result<Vec<i64>>", CType::Ptr, "Result<Vec<i64>, std::io::>"),
            ("Result<'_, bool>", CType::Bool, "Result<bool, >"),
        ] {
            let d = one(ret);
            let s = d.head.unwrap();
            assert_eq!((d.unsupported, s.ret, &*s.ret_spelling), (None, ty, read), "{ret}");
        }
        for (ret, why) in [
            ("Result<Vec<char>, String>", "the result has unsupported type Vec<char>"),
            ("MyResult<i64>", "the result has unsupported type MyResult<i64>"),
            ("fn() -> Result<i64, String>", "the result has unsupported type fn() -> Result<i64, String>"),
            ("Option<i64>", "the result has type Option<i64>: return a Result (.ok_or(\"not found\") makes one), or a value that means none"),
            ("io::Result<Option<&'static str>>", "the result has type Option<&'static str>: return a Result (.ok_or(\"not found\") makes one), or a value that means none"),
        ] {
            assert_eq!(one(ret).unsupported.as_deref(), Some(why));
        }
        // A `Result` of the block's own isn't Rust's, which has its path then.
        let own = definitions("enum Result<T> { Win(T), Loss }\nfn f() -> Result<i64> { Result::Loss }\nfn g() -> std::result::Result<i64, String> { Ok(1) }");
        assert_eq!((own[0].unsupported.as_deref(), own[1].unsupported.as_deref()), (Some("the result has unsupported type Result<i64>"), None));
        let lib = library("", &[("f", &one("io::Result<i64>").head.unwrap())], &[], "2021", &[]).source;
        assert!(lib.contains("let __v2_k: i64 = match crate::f() {") && lib.contains("v2::name_of(&__v2_e, \"io::\")"), "{lib}");
    }

    #[test]
    fn rich_types() {
        // 15.3: slices, Vec, #[repr(C)] structs (in any order), references to them, callbacks.
        let body = "fn f(a: &[f64], b: &mut [Pt], c: Vec<u8>, d: Pt, e: &Pt, g: &mut Pt, h: extern \"C\" fn(i64, Pt) -> i64) -> Vec<Pt> { todo!() }\n#[derive(Clone, Copy)]\n#[repr(C)]\npub struct Pt { pub x: i32, inner: [u8; 3], w: Wide }\n#[repr(C)] struct Wide { v: f64 }\nstruct Plain { x: i32 }\nfn g(p: Plain) {}\nfn h(x: &mut [String]) {}\nfn k(f: fn(i64) -> i64) {}\nfn m(f: extern \"C\" fn(&str)) {}\nfn n() -> &'static [u8] { &[] }\n";
        let defs = definitions(body);
        let f = defs[0].head.as_ref().unwrap();
        assert!(defs[0].unsupported.is_none(), "{:?}", defs[0].unsupported);
        let p = &f.params;
        assert!(p[0].slice && matches!(p[0].c, CTy::Ptr { konst: true, .. }) && p[0].non_null);
        assert!(p[1].slice && matches!(p[1].c, CTy::Ptr { konst: false, .. }));
        assert!(p[2].slice && matches!(p[2].c, CTy::Ptr { konst: true, .. }));
        let CTy::Struct(pt) = &p[3].c else { panic!("{:?}", p[3].c) };
        assert_eq!((pt.size, pt.align, pt.fields[1].offset, pt.fields[2].offset), (16, 8, 4, 8));
        assert!(matches!(&p[4].c, CTy::Ptr { to, konst: true } if matches!(**to, CTy::Struct(_))));
        assert!(matches!(&p[5].c, CTy::Ptr { to, konst: false } if matches!(**to, CTy::Struct(_))));
        assert!(matches!(&p[6].c, CTy::Ptr { to, .. } if matches!(&**to, CTy::Func(fty) if fty.params.len() == 2)));
        assert!(f.ret_slice && matches!(&f.ret_c, CTy::Ptr { to, .. } if matches!(**to, CTy::Struct(_))));
        let why = |name: &str| defs.iter().find(|d| d.name == name).unwrap().unsupported.clone().unwrap();
        assert_eq!(why("g"), "parameter 1 has type Plain: put #[repr(C)] above it");
        assert_eq!(why("h"), "parameter 1 has unsupported type &mut [String]");
        assert_eq!(why("k"), "parameter 1: a callback must be an extern \"C\" fn");
        assert!(why("m").starts_with("parameter 1: a callback's parameter type &str"), "{}", why("m"));
        assert_eq!(why("n"), "the result has unsupported type &'static [u8]");
        // A size past isize::MAX is refused, never wrapped around (6.2's review).
        let big = definitions("#[repr(C)] pub struct Big { data: [u64; 2305843009213693952] }\npub fn first(b: &Big) -> u64 { b.data[0] }\n");
        assert_eq!(big[0].unsupported.as_deref(), Some("parameter 1 has type Big, which is too large to lay out"));
        // The shim reads each from its slot; a Vec result goes out as its two words.
        let lib = library(body, &[("f", f)], &[], "2021", &[]);
        for want in ["::std::slice::from_raw_parts(*__v2_h1 as *const f64, *__v2_h1.add(1))", "::std::slice::from_raw_parts_mut(*__v2_h2 as *mut Pt", "let __v2_a3: ::std::vec::Vec<u8>", "::std::ptr::read_unaligned((*__v2_a.add(3)).p as *const Pt)", "&*((*__v2_a.add(4)).p as *const Pt)", "&mut *((*__v2_a.add(5)).p as *mut Pt)", "::std::mem::transmute::<*const ::std::ffi::c_void, extern \"C\" fn(i64, Pt) -> i64>", "let __v2_v: ::std::boxed::Box<[Pt]>", "pub extern \"C\" fn __v2_free_bytes"] {
            assert!(lib.source.contains(want), "{want}\n{}", lib.source);
        }
        assert!(!library("fn a() {}", &[], &[], "2021", &[]).source.contains("__v2_free_bytes"), "only for a Vec result");
    }

    #[test]
    fn crate_lines() {
        let dir = std::path::Path::new("/home/me/proj");
        let c = crates("fn f() {}\n    // crate: rand = \"0.8\"\n// crate: mine = { path = \"./mine\", features = [\"x\"] }\n// not a crate: x\n", dir).unwrap();
        assert_eq!(c.iter().map(|c| c.line.as_str()).collect::<Vec<_>>(), ["rand = \"0.8\"", "mine = { path = \"/home/me/proj/./mine\", features = [\"x\"] }"]);
        assert_eq!(c[1].path.as_deref(), Some(dir.join("./mine").as_path()));
        assert_eq!(crates("\n// crate: rand 0.8\n", dir).err().unwrap().0, 2);
        assert!(crates("// crate: a = 1\n", dir).err().unwrap().1.starts_with("expected a version string or a table"));
        assert!(crates("// crate: a = \"1\"\n// crate: b = \"1\", c = \"2\"\n", dir).is_err());
    }

    #[test]
    fn a_program_without_main_is_wrapped() {
        let g = program("println!(\"hi\");", false);
        assert_eq!(g.source, "fn main() {\nprintln!(\"hi\");\n}\n");
        assert_eq!(g.body_line, 2);
    }
}
