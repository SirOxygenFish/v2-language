//! Go blocks (INTERNALS 15.3-15.5, roadmap 6.3): signature extraction from the body's text, the
//! generated module of a run's Go library (one package per block, and `main` with the C-ABI
//! wrappers: Go's runtime loads once per process) and the program wrapper.
//!
//! Text analysis only, no toolchain: a small tokenizer finds each top-level `func`, its
//! parameters (`a, b int` share a type) and results (a last `error` is the error result), and
//! the block's `type S struct { … }`s; the types are lowered to what a compiled export takes.

use std::collections::HashMap;
use std::rc::Rc;

use super::c::Def;
use crate::ffi::types::{CTy, CType, FnTy, Param, Sig, StructDef};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum K<'a> {
    /// An identifier, a keyword or a number.
    Ident(&'a str),
    /// A string, a raw string or a rune.
    Literal,
    Punct(char),
}

#[derive(Clone, Copy, Debug)]
struct T<'a> {
    kind: K<'a>,
    lo: usize,
    hi: usize,
    /// The body line the token starts on (1-based): Go ends a statement at a line break.
    line: u32,
}

/// The body's tokens (15.3); comments are dropped.
fn tokenize(src: &str) -> Vec<T<'_>> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut line = 1u32;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let (start, at) = (i, line);
        if src[i..].starts_with("//") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if src[i..].starts_with("/*") {
            i += 2;
            while i < b.len() && !src[i..].starts_with("*/") {
                if b[i] == b'\n' {
                    line += 1;
                }
                i += 1;
            }
            i = (i + 2).min(b.len());
            continue;
        }
        if c == b'`' {
            i += 1;
            while i < b.len() && b[i] != b'`' {
                if b[i] == b'\n' {
                    line += 1;
                }
                i += 1;
            }
            i = (i + 1).min(b.len());
            out.push(T { kind: K::Literal, lo: start, hi: i, line: at });
            continue;
        }
        if c == b'"' || c == b'\'' {
            i += 1;
            while i < b.len() && b[i] != c && b[i] != b'\n' {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 1).min(b.len());
            out.push(T { kind: K::Literal, lo: start, hi: i, line: at });
            continue;
        }
        let ch = src[i..].chars().next().expect("in bounds");
        if ch == '_' || ch.is_alphanumeric() {
            let len: usize = src[i..].chars().take_while(|c| *c == '_' || c.is_alphanumeric()).map(char::len_utf8).sum();
            out.push(T { kind: K::Ident(&src[i..i + len]), lo: i, hi: i + len, line: at });
            i += len;
            continue;
        }
        out.push(T { kind: K::Punct(ch), lo: i, hi: i + ch.len_utf8(), line: at });
        i += ch.len_utf8();
    }
    out
}

/// The index after the bracket group that opens at `open`.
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

/// Whether the token at `i` starts a statement: the first one, or the first on its line after a
/// token that ends one (Go's line-break rule), or after a `;`.
fn starts_statement(toks: &[T<'_>], i: usize) -> bool {
    let Some(prev) = i.checked_sub(1).map(|p| &toks[p]) else { return true };
    prev.kind == K::Punct(';') || (prev.line < toks[i].line && matches!(prev.kind, K::Ident(_) | K::Literal | K::Punct(')' | ']' | '}')))
}

/// The tokens between `from` and `to` split at depth-0 commas.
fn split_commas(toks: &[T<'_>], from: usize, to: usize) -> Vec<Vec<usize>> {
    let mut out = vec![Vec::new()];
    let mut depth = 0i32;
    for (x, t) in toks.iter().enumerate().take(to).skip(from) {
        match t.kind {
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

/// Some tokens as Go text, spaced as gofmt spaces them (`[]float64`, `func(int64, bool) int64`,
/// `map[string]int`): built from the tokens, so a comment or a line break inside a type never
/// reaches a message or the generated code (15.3).
fn text(body: &str, toks: &[T<'_>], ids: &[usize]) -> String {
    let word = |k: K<'_>| matches!(k, K::Ident(_) | K::Literal);
    let kind = |n: usize| ids.get(n).map(|&x| toks[x].kind);
    let mut out = String::new();
    let mut prev: Option<K<'_>> = None;
    // `[` levels open (an array's length is an expression: `[2 * 3]int`), and whether the last
    // `<-` followed `chan` (`chan<- int`, but `<-chan int`).
    let (mut brackets, mut send_only) = (0usize, false);
    for (n, &x) in ids.iter().enumerate() {
        let t = toks[x];
        // A trailing comma: one line has no use for it.
        if t.kind == K::Punct(',') && matches!(kind(n + 1), Some(K::Punct(')' | ']' | '}'))) {
            continue;
        }
        if let Some(p) = prev {
            let operand = |k: K<'_>| word(k) || matches!(k, K::Punct(')' | ']'));
            let binary = |k: K<'_>, before: K<'_>, after: Option<K<'_>>| brackets > 0 && matches!(k, K::Punct('*' | '+' | '-' | '/' | '%')) && operand(before) && after.is_some_and(|a| word(a) || a == K::Punct('('));
            let space = (word(p) && word(t.kind))
                || matches!(p, K::Punct(',' | ';'))
                || (p == K::Punct(')') && (word(t.kind) || matches!(t.kind, K::Punct('(' | '[' | '*'))))
                || (p == K::Ident("chan") && t.kind != K::Punct('<'))
                || (p == K::Punct('-') && send_only && word(t.kind))
                || (p == K::Punct('{') && t.kind != K::Punct('}'))
                || (t.kind == K::Punct('}') && p != K::Punct('{'))
                || binary(t.kind, p, kind(n + 1))
                || (n >= 2 && binary(p, toks[ids[n - 2]].kind, Some(t.kind)));
            if space {
                out.push(' ');
            }
            if t.kind == K::Punct('-') && p == K::Punct('<') {
                send_only = out.trim_end().ends_with("chan<");
            }
        }
        match t.kind {
            K::Punct('[') => brackets += 1,
            K::Punct(']') => brackets = brackets.saturating_sub(1),
            _ => {}
        }
        prev = Some(t.kind);
        out.push_str(&body[t.lo..t.hi]);
    }
    out
}

/// 15.3's Go numbers and `bool` (64-bit: `int`, `uint` and `uintptr` are 8 bytes).
fn scalar(w: &str) -> Option<CType> {
    Some(match w {
        "int8" => CType::Int { size: 1, signed: true },
        "uint8" | "byte" => CType::Int { size: 1, signed: false },
        "int16" => CType::Int { size: 2, signed: true },
        "uint16" => CType::Int { size: 2, signed: false },
        "int32" | "rune" => CType::Int { size: 4, signed: true },
        "uint32" => CType::Int { size: 4, signed: false },
        "int" | "int64" => CType::Int { size: 8, signed: true },
        "uint" | "uint64" | "uintptr" => CType::Int { size: 8, signed: false },
        "float32" => CType::F32,
        "float64" => CType::F64,
        "bool" => CType::Bool,
        _ => return None,
    })
}

/// A Go integer literal: `10`, `1_000`, `0x10`, `0o10`, `0b10`, and `010`, which is octal.
fn go_int(text: &str) -> Option<usize> {
    let t = text.replace('_', "");
    let (digits, radix) = match t.as_bytes() {
        [b'0', b'x' | b'X', ..] => (&t[2..], 16),
        [b'0', b'o' | b'O', ..] => (&t[2..], 8),
        [b'0', b'b' | b'B', ..] => (&t[2..], 2),
        [b'0', _, ..] => (&t[1..], 8),
        _ => (&t[..], 10),
    };
    usize::from_str_radix(digits, radix).ok()
}

/// A depth-0 `type S struct { … }` of the body: its fields' names and type tokens, or why V2
/// can't lay it out (an embedded or a blank field).
struct GoStruct {
    fields: Result<Vec<(String, Vec<usize>)>, String>,
}

/// The body's structs, read once, and the layouts made of them (Go's rules on 64-bit Linux,
/// which are C's for these fields: each at its alignment, the size rounded up).
struct Structs<'s, 'a> {
    toks: &'s [T<'a>],
    items: HashMap<String, GoStruct>,
    made: HashMap<String, Rc<StructDef>>,
}

/// Every depth-0 `type NAME struct { … }`, alone or in a `type ( … )` group.
fn structs(toks: &[T<'_>]) -> HashMap<String, GoStruct> {
    let kind = |k: usize| toks.get(k).map(|t| t.kind);
    let mut out = HashMap::new();
    let read = |k: usize, out: &mut HashMap<String, GoStruct>| -> Option<usize> {
        // `NAME struct {` (a generic `NAME[T any] struct` isn't one V2 can lay out).
        let (Some(K::Ident(name)), Some(K::Ident("struct")), Some(K::Punct('{'))) = (kind(k), kind(k + 1), kind(k + 2)) else { return None };
        let end = group_end(toks, k + 2);
        out.insert(name.to_string(), GoStruct { fields: struct_fields(toks, k + 3, end.saturating_sub(1)) });
        Some(end)
    };
    let mut i = 0;
    while i < toks.len() {
        match toks[i].kind {
            K::Ident("type") if kind(i + 1) == Some(K::Punct('(')) => {
                let end = group_end(toks, i + 1);
                let last = end.saturating_sub(1);
                let mut k = i + 2;
                while k < last {
                    if let Some(e) = read(k, &mut out) {
                        k = e;
                        continue;
                    }
                    // Another spec (`ID int`, `Page[T any] struct { … }`, `X = struct { … }`):
                    // passed over whole, its brackets with what's in them, to the next spec (a
                    // line break that ends a statement, or a `;`).
                    let mut j = k + 1;
                    while j < last && toks[j].kind != K::Punct(';') && !starts_statement(toks, j) {
                        j = if matches!(toks[j].kind, K::Punct('(' | '[' | '{')) { group_end(toks, j) } else { j + 1 };
                    }
                    k = if j < last && toks[j].kind == K::Punct(';') { j + 1 } else { j };
                }
                i = end;
                continue;
            }
            K::Ident("type") => {
                if let Some(end) = read(i + 1, &mut out) {
                    i = end;
                    continue;
                }
            }
            K::Punct('(' | '[' | '{') => {
                i = group_end(toks, i);
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// A struct's fields between `from` and `to`, one declaration per line (or per `;`): `X, Y
/// float64`, a tag after the type; an embedded field (a type alone) or a blank one is refused.
fn struct_fields(toks: &[T<'_>], from: usize, to: usize) -> Result<Vec<(String, Vec<usize>)>, String> {
    let mut out = Vec::new();
    let mut k = from;
    while k < to {
        // One declaration: to the end of its line (groups included) or a `;`.
        let line = toks[k].line;
        let mut decl = Vec::new();
        while k < to && toks[k].line == line && toks[k].kind != K::Punct(';') {
            let e = if matches!(toks[k].kind, K::Punct('(' | '[' | '{')) { group_end(toks, k).min(to) } else { k + 1 };
            decl.extend(k..e);
            k = e;
        }
        if k < to && toks[k].kind == K::Punct(';') {
            k += 1;
        }
        // A tag at the end: not part of the type.
        if decl.len() > 1 && decl.last().is_some_and(|&x| toks[x].kind == K::Literal) {
            decl.pop();
        }
        if decl.is_empty() {
            continue;
        }
        // `X, Y float64`: every name before the type.
        let mut idents = Vec::new();
        let mut j = 0;
        while let Some(K::Ident(n)) = decl.get(j).map(|&x| toks[x].kind) {
            idents.push(n.to_string());
            if decl.get(j + 1).map(|&x| toks[x].kind) != Some(K::Punct(',')) {
                j += 1;
                break;
            }
            j += 2;
        }
        let ty = decl[j.min(decl.len())..].to_vec();
        // A type alone (`Pt`, `*Pt`, `pkg.T`) is an embedded field.
        let embedded = ty.is_empty() || idents.is_empty() || toks[ty[0]].kind == K::Punct('.');
        if embedded {
            return Err("which has an embedded field".into());
        }
        if idents.iter().any(|n| n == "_") {
            return Err("which has a blank (_) field".into());
        }
        for n in idents {
            out.push((n, ty.clone()));
        }
    }
    Ok(out)
}

impl Structs<'_, '_> {
    /// `name`'s layout; `Err("")` for a type that isn't a struct of the body, else why it can't
    /// be one.
    fn layout(&mut self, name: &str, depth: usize) -> Result<Rc<StructDef>, String> {
        if let Some(d) = self.made.get(name) {
            return Ok(d.clone());
        }
        let Some(s) = self.items.get(name) else { return Err(String::new()) };
        let fields = s.fields.clone().map_err(|why| format!("type {name}, {why}"))?;
        if depth > 16 {
            return Err(format!("type {name}, which holds itself"));
        }
        let mut out = Vec::new();
        for (field, ty) in fields {
            let c = self.field_type(&ty, depth).map_err(|why| if why.is_empty() { format!("type {name}, whose field {field} has a type V2 can't lay out") } else { why })?;
            out.push((Rc::from(field.as_str()), c));
        }
        // A struct of no size has no libffi type (16.8): refused, as Rust's and Zig's are.
        let def = StructDef::new(name.into(), out).ok_or_else(|| format!("type {name}, which is too large to lay out"))?;
        if def.size == 0 {
            return Err(format!("type {name}, which has no fields"));
        }
        let def = Rc::new(def);
        self.made.insert(name.to_string(), def.clone());
        Ok(def)
    }

    /// A field's type: a number, `bool`, `[N]T` (N > 0) or another struct of the body.
    fn field_type(&mut self, ty: &[usize], depth: usize) -> Result<CTy, String> {
        let kinds: Vec<K<'_>> = ty.iter().map(|&x| self.toks[x].kind).collect();
        match kinds.as_slice() {
            [K::Ident(w)] => match scalar(w) {
                Some(t) => Ok(CTy::from_ctype(t)),
                None => self.layout(w, depth + 1).map(CTy::Struct),
            },
            [K::Punct('['), K::Ident(n), K::Punct(']'), _, ..] => match go_int(n) {
                Some(n) if n > 0 => Ok(CTy::Array(Rc::new(self.field_type(&ty[3..], depth)?), n)),
                _ => Err(String::new()),
            },
            _ => Err(String::new()),
        }
    }

    /// A slice's item type: a number, `bool` or a struct of the body.
    fn item(&mut self, w: &str) -> Result<CTy, String> {
        match scalar(w) {
            Some(t) => Ok(CTy::from_ctype(t)),
            None => self.layout(w, 0).map(CTy::Struct),
        }
    }
}

/// A Go type of 15.3's table.
enum Gt {
    Scalar(CType),
    Text,
    /// `[]T`: its item type.
    Slice(CTy),
    Struct(Rc<StructDef>),
    /// `*S`.
    Ptr(Rc<StructDef>),
    /// `func(A…) R`.
    Fn(Rc<FnTy>),
}

/// A type's tokens as 15.3's table reads them: `Ok(None)` for one it doesn't have, `Err` with why
/// one can't be taken.
fn classify(body: &str, st: &mut Structs<'_, '_>, ty: &[usize]) -> Result<Option<Gt>, String> {
    let toks = st.toks;
    let kinds: Vec<K<'_>> = ty.iter().map(|&x| toks[x].kind).collect();
    let layout = |st: &mut Structs<'_, '_>, w: &str| match st.layout(w, 0) {
        Ok(d) => Ok(Some(d)),
        Err(e) if e.is_empty() => Ok(None),
        Err(e) => Err(e),
    };
    Ok(Some(match kinds.as_slice() {
        [K::Ident("string")] => Gt::Text,
        [K::Ident(w)] => match scalar(w) {
            Some(t) => Gt::Scalar(t),
            None => match layout(st, w)? {
                Some(d) => Gt::Struct(d),
                None => return Ok(None),
            },
        },
        [K::Punct('['), K::Punct(']'), K::Ident(w)] if *w != "string" => match st.item(w) {
            Ok(item) => Gt::Slice(item),
            Err(e) if e.is_empty() => return Ok(None),
            Err(e) => return Err(e),
        },
        [K::Punct('*'), K::Ident(w)] if scalar(w).is_none() => match layout(st, w)? {
            Some(d) => Gt::Ptr(d),
            None => return Ok(None),
        },
        [K::Ident("func"), K::Punct('('), ..] => return callback(body, st, ty).map(Some),
        _ => return Ok(None),
    }))
}

/// `func(A…) R`: `A` and `R` numbers or `bool`, `R` absent for none (15.3).
fn callback(body: &str, st: &mut Structs<'_, '_>, ty: &[usize]) -> Result<Gt, String> {
    let toks = st.toks;
    let close = group_end(toks, ty[1]);
    let mut params = Vec::new();
    for (_, p) in name_types(toks, ty[1] + 1, close - 1) {
        let c = match p.iter().map(|&x| toks[x].kind).collect::<Vec<_>>().as_slice() {
            [K::Ident(w)] => scalar(w).map(CTy::from_ctype),
            _ => None,
        };
        let c = c.ok_or_else(|| format!("a callback's parameter type {} isn't a number or bool", text(body, toks, &p)))?;
        params.push(Param { ty: CType::Void, spelling: text(body, toks, &p).into(), name: None, non_null: false, char_buffer: false, c, decl: None, slice: false });
    }
    let mut rest: Vec<usize> = ty.iter().copied().filter(|&x| x >= close).collect();
    // `(R)` and `(r R)` are `R`; `()` is no result.
    if let (Some(&open), Some(&last)) = (rest.first(), rest.last()) {
        if toks[open].kind == K::Punct('(') && group_end(toks, open) == last + 1 {
            let results = name_types(toks, open + 1, last);
            if results.len() <= 1 {
                rest = results.into_iter().next().map(|(_, t)| t).unwrap_or_default();
            }
        }
    }
    let ret = match rest.iter().map(|&x| toks[x].kind).collect::<Vec<_>>().as_slice() {
        [] => CTy::Void,
        [K::Ident(w)] if scalar(w).is_some() => CTy::from_ctype(scalar(w).expect("checked")),
        _ => return Err(format!("a callback's result type {} isn't a number or bool", text(body, toks, &rest))),
    };
    Ok(Gt::Fn(Rc::new(FnTy { ret, params, variadic: false })))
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

/// Whether a parameter entry is `name Type` (not an unnamed type such as `[]int`, `map[…]…`,
/// `pkg.Type` or `func(…)`).
fn named_entry(toks: &[T<'_>], e: &[usize]) -> bool {
    // `pkg.Type` is a type; `xs ...int` a name and a variadic type.
    let qualified = toks[e[1.min(e.len() - 1)]].kind == K::Punct('.') && e.get(2).map(|&x| toks[x].kind) != Some(K::Punct('.'));
    e.len() >= 2 && matches!(toks[e[0]].kind, K::Ident(w) if !matches!(w, "map" | "chan" | "func" | "struct" | "interface")) && !qualified
}

/// A parameter or result list's `(name, type tokens)`: `a, b int` gives both names the type.
fn name_types(toks: &[T<'_>], from: usize, to: usize) -> Vec<(Option<String>, Vec<usize>)> {
    let entries = split_commas(toks, from, to);
    if !entries.iter().any(|e| named_entry(toks, e)) {
        return entries.into_iter().map(|e| (None, e)).collect();
    }
    let mut out = Vec::new();
    let mut pending = Vec::new();
    for e in entries {
        let K::Ident(name) = toks[e[0]].kind else { continue };
        if e.len() == 1 {
            pending.push(name.to_string());
            continue;
        }
        let ty = e[1..].to_vec();
        for p in pending.drain(..) {
            out.push((Some(p), ty.clone()));
        }
        out.push((Some(name.to_string()), ty));
    }
    out
}

/// A `func` at statement start: its definition, and where the walk goes on.
fn function(body: &str, st: &mut Structs<'_, '_>, at: usize) -> (Option<Def>, usize) {
    let toks = st.toks;
    let kind = |k: usize| toks.get(k).map(|t| t.kind);
    // The end of the declaration: past its body's `{…}`, a type's braces (`struct {`,
    // `interface {`) passed over.
    let end_of = |from: usize| -> (Option<usize>, usize) {
        let mut j = from;
        while j < toks.len() {
            match toks[j].kind {
                K::Punct('(' | '[') => j = group_end(toks, j),
                K::Punct('{') if matches!(kind(j.wrapping_sub(1)), Some(K::Ident("struct" | "interface"))) => j = group_end(toks, j),
                K::Punct('{') => return (Some(j), group_end(toks, j)),
                _ if j > from && starts_statement(toks, j) => return (None, j),
                _ => j += 1,
            }
        }
        (None, toks.len())
    };
    // A method (`func (r T) m(…)`) is no top-level function.
    let Some(K::Ident(name)) = kind(at + 1) else { return (None, end_of(at + 1).1) };
    let (body_open, next) = end_of(at + 2);
    // A declaration without a body (one written in assembly) defines nothing V2 can call, and
    // Go can't call `init` or `_`.
    let Some(body_open) = body_open else { return (None, next) };
    if matches!(name, "init" | "_") {
        return (None, next);
    }
    let name = name.to_string();
    let line = toks[at + 1].line;
    let def = |head: Result<Sig, String>, unsupported: Option<String>| Some(Def { name: name.clone(), head, unsupported, rich: true, is_static: false, is_inline: false, line });
    // Generics: `func f[T any](…)`.
    if kind(at + 2) != Some(K::Punct('(')) {
        return (def(Err("its signature cannot be read".into()), None), next);
    }
    let close = group_end(toks, at + 2);
    let mut params = Vec::new();
    let mut unsupported = None;
    for (n, (pname, ty)) in name_types(toks, at + 3, close - 1).into_iter().enumerate() {
        let spelling = text(body, toks, &ty);
        let mut param = Param { ty: CType::Ptr, non_null: true, char_buffer: false, name: pname.map(Into::into), spelling: spelling.clone().into(), c: CTy::Void, decl: None, slice: false };
        match classify(body, st, &ty) {
            Ok(Some(Gt::Scalar(t))) => {
                param.ty = t;
                param.non_null = false;
                param.c = CTy::from_ctype(t);
            }
            Ok(Some(Gt::Text)) => {
                param.ty = CType::Str;
                param.c = CTy::from_ctype(CType::Str);
            }
            // A Go slice shares its items with the caller: always copied back.
            Ok(Some(Gt::Slice(item))) => {
                param.c = CTy::Ptr { to: Rc::new(item), konst: false };
                param.slice = true;
            }
            Ok(Some(Gt::Struct(d))) => {
                param.ty = CType::Struct;
                param.c = CTy::Struct(d);
            }
            Ok(Some(Gt::Ptr(d))) => param.c = CTy::Ptr { to: Rc::new(CTy::Struct(d)), konst: false },
            Ok(Some(Gt::Fn(f))) => param.c = CTy::Ptr { to: Rc::new(CTy::Func(f)), konst: false },
            Ok(None) => {
                unsupported.get_or_insert(format!("parameter {} has unsupported type {spelling}", n + 1));
            }
            Err(why) => {
                unsupported.get_or_insert(rich_why(&format!("parameter {}", n + 1), &spelling, &why));
            }
        }
        params.push(param);
    }
    // Results: none, `T`, `(T)`, `(T, error)`, `error`, named ones.
    let results: Vec<Vec<usize>> = if kind(close) == Some(K::Punct('(')) && group_end(toks, close) == body_open {
        name_types(toks, close + 1, body_open - 1).into_iter().map(|(_, t)| t).collect()
    } else if close < body_open {
        vec![(close..body_open).collect()]
    } else {
        Vec::new()
    };
    let mut values: Vec<&Vec<usize>> = results.iter().collect();
    let errors = values.last().is_some_and(|t| matches!(t.iter().map(|&x| toks[x].kind).collect::<Vec<_>>().as_slice(), [K::Ident("error")]));
    if errors {
        values.pop();
    }
    let (mut ret_c, mut ret_slice) = (None, false);
    let ret = match values.as_slice() {
        [] => CType::Void,
        [t] => match classify(body, st, t) {
            Ok(Some(Gt::Scalar(s))) => s,
            Ok(Some(Gt::Text)) => CType::OwnedStr,
            Ok(Some(Gt::Slice(item))) => {
                ret_c = Some(CTy::Ptr { to: Rc::new(item), konst: true });
                ret_slice = true;
                CType::Ptr
            }
            Ok(Some(Gt::Struct(d))) => {
                ret_c = Some(CTy::Struct(d));
                CType::Struct
            }
            other => {
                if unsupported.is_none() {
                    let spelling = text(body, toks, t);
                    unsupported = Some(match other {
                        Err(why) => rich_why("the result", &spelling, &why),
                        _ => format!("the result has unsupported type {spelling}"),
                    });
                }
                CType::Void
            }
        },
        _ => {
            unsupported.get_or_insert(format!("it returns {} values; return one (and an error)", values.len()));
            CType::Void
        }
    };
    let ret_c = ret_c.unwrap_or_else(|| CTy::from_ctype(ret));
    // The results as Go writes them: `int64`, `(int64, error)`, `error` (15.4's shim reads it).
    let value = values.first().map(|t| text(body, toks, t)).unwrap_or_default();
    let ret_spelling = match (errors, value.is_empty()) {
        (true, true) => "error".to_string(),
        (true, false) => format!("({value}, error)"),
        (false, _) => value,
    };
    let sig = Sig { name: name.as_str().into(), ret, ret_spelling: ret_spelling.into(), params, ret_c, variadic: false, link: None, ret_slice };
    (def(Ok(sig), unsupported), next)
}

/// The type a result's value has in `ret_spelling`, and whether an `error` follows it.
fn results(spelling: &str) -> (&str, bool) {
    if spelling == "error" {
        return ("", true);
    }
    match spelling.strip_prefix('(').and_then(|s| s.strip_suffix(", error)")) {
        Some(v) => (v, true),
        None => (spelling, false),
    }
}

/// The body's top-level functions (15.3): each `func` that starts a statement at depth 0.
pub fn definitions(body: &str) -> Vec<Def> {
    let toks = tokenize(body);
    let items = structs(&toks);
    let mut st = Structs { toks: &toks, items, made: HashMap::new() };
    let mut defs = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        match toks[i].kind {
            K::Ident("func") if starts_statement(&toks, i) => {
                let (def, next) = function(body, &mut st, i);
                defs.extend(def);
                i = next.max(i + 1);
                continue;
            }
            K::Punct('(' | '[' | '{') => {
                i = group_end(&toks, i);
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    defs
}

/// A number's or `bool`'s C type in a callback's trampoline; `bool` crosses as a byte.
fn c_name(t: &CTy) -> &'static str {
    match t {
        CTy::Bool => "uint8_t",
        CTy::Int { size: 1, signed: true, .. } => "int8_t",
        CTy::Int { size: 1, signed: false, .. } => "uint8_t",
        CTy::Int { size: 2, signed: true, .. } => "int16_t",
        CTy::Int { size: 2, signed: false, .. } => "uint16_t",
        CTy::Int { size: 4, signed: true, .. } => "int32_t",
        CTy::Int { size: 4, signed: false, .. } => "uint32_t",
        CTy::Int { signed: true, .. } => "int64_t",
        CTy::Int { signed: false, .. } => "uint64_t",
        CTy::F32 => "float",
        CTy::F64 => "double",
        _ => "void",
    }
}

/// The type a callback's function pointer has: `bool` is C's `_Bool`.
fn c_real(t: &CTy) -> &'static str {
    if *t == CTy::Bool { "_Bool" } else { c_name(t) }
}

/// The Go type package `rt` gives a callback's C type (`int64_t` is `int64`).
fn rt_name(t: &CTy) -> &'static str {
    match t {
        CTy::Bool => "bool",
        CTy::Int { size: 1, signed: true, .. } => "int8",
        CTy::Int { size: 1, signed: false, .. } => "uint8",
        CTy::Int { size: 2, signed: true, .. } => "int16",
        CTy::Int { size: 2, signed: false, .. } => "uint16",
        CTy::Int { size: 4, signed: true, .. } => "int32",
        CTy::Int { size: 4, signed: false, .. } => "uint32",
        CTy::Int { signed: true, .. } => "int64",
        CTy::Int { signed: false, .. } => "uint64",
        CTy::F32 => "float32",
        CTy::F64 => "float64",
        _ => "",
    }
}

/// Callback `t` of block `i` (15.4): a C trampoline that calls V2's function pointer (cgo can't
/// call one itself), and the Go function of package `rt` that calls the trampoline.
fn trampoline(i: usize, t: usize, f: &FnTy) -> (String, String) {
    let name = format!("__v2_cb_{i}_{t}");
    let params: Vec<String> = f.params.iter().enumerate().map(|(k, p)| format!(", {} a{k}", c_name(&p.c))).collect();
    let real: Vec<&str> = f.params.iter().map(|p| c_real(&p.c)).collect();
    let args: Vec<String> = (0..f.params.len()).map(|k| format!("a{k}")).collect();
    let call = format!("(({} (*)({}))f)({})", c_real(&f.ret), if real.is_empty() { "void".to_string() } else { real.join(", ") }, args.join(", "));
    let ret = if f.ret == CTy::Void { format!("{call};") } else { format!("return {call};") };
    let c = format!("static {} {name}(const void* f{}) {{ {ret} }}\n", c_name(&f.ret), params.concat());
    let mut go_params = vec!["f unsafe.Pointer".to_string()];
    go_params.extend(f.params.iter().enumerate().map(|(k, p)| format!("a{k} {}", rt_name(&p.c))));
    let mut go_args = vec!["f".to_string()];
    go_args.extend(f.params.iter().enumerate().map(|(k, p)| if p.c == CTy::Bool { format!("cbool(a{k})") } else { format!("C.{}(a{k})", c_name(&p.c)) }));
    let c_call = format!("C.{name}({})", go_args.join(", "));
    let (go_ret, body) = match &f.ret {
        CTy::Void => (String::new(), c_call),
        CTy::Bool => (" bool".to_string(), format!("return {c_call} != 0")),
        r => (format!(" {}", rt_name(r)), format!("return {}({c_call})", rt_name(r))),
    };
    let go = format!("func Cb{i}_{t}({}){go_ret} {{\n\t{body}\n}}\n", go_params.join(", "));
    (c, go)
}

/// A Go closure of the callback's own type, over V2's function pointer in slot `j`.
fn callback_closure(i: usize, n: usize, t: usize, j: usize, f: &FnTy, spelling: &str) -> String {
    // The result type as written, after the parameters' `)`: `int64`, `(int64)`, `(r int64)`.
    let mut depth = 0;
    let close = spelling.char_indices().find(|&(_, c)| {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        c == ')' && depth == 0
    });
    let mut ret = close.map_or("", |(k, _)| spelling[k + 1..].trim());
    if let Some(inner) = ret.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
        ret = inner.trim().rsplit(' ').next().unwrap_or("");
    }
    let params: Vec<String> = f.params.iter().enumerate().map(|(k, p)| format!("__v2x{k} {}", p.spelling)).collect();
    let mut args = vec![format!("__v2f{n}")];
    args.extend(f.params.iter().enumerate().map(|(k, p)| if p.c == CTy::Bool { format!("__v2x{k}") } else { format!("{}(__v2x{k})", rt_name(&p.c)) }));
    let call = format!("__v2rt.Cb{i}_{t}({})", args.join(", "));
    let body = match &f.ret {
        CTy::Void => call,
        CTy::Bool => format!("return {call}"),
        _ => format!("return {ret}({call})"),
    };
    let ret = if ret.is_empty() { String::new() } else { format!(" {ret}") };
    format!("\t__v2f{n} := __v2rt.Ptr(__v2a, {j})\n\t__v2a{n} := func({}){ret} {{\n\t\t{body}\n\t}}\n", params.join(", "))
}

/// Export `k`'s shim in block `i`'s package (15.4), which `main`'s C-ABI wrapper calls: each
/// argument read from V2's slots as the type the function declares, through package `rt`, so the
/// shim names no Go builtin the block may declare for itself (`copy`, `len`, `any`); `rt.Catch`,
/// deferred, turns a panic into the error slot.
fn shim(i: usize, k: usize, name: &str, sig: &Sig, cbs: &mut Vec<(String, String)>) -> String {
    let mut setup = String::new();
    let mut after = String::new();
    let mut args = Vec::new();
    for (j, p) in sig.params.iter().enumerate() {
        let n = j + 1;
        let s = &*p.spelling;
        if p.slice {
            let item = s.trim_start_matches("[]");
            setup.push_str(&format!("\t__v2a{n} := __v2rt.Slice[{item}](__v2a, {j})\n"));
            // A slice shares its items: V2's list gets the function's changes back.
            after.push_str(&format!("\t__v2rt.Back(__v2a, {j}, __v2a{n})\n"));
            args.push(format!("__v2a{n}"));
            continue;
        }
        match (p.ty, &p.c) {
            (CType::Struct, _) => setup.push_str(&format!("\t__v2a{n} := *(*{s})(__v2rt.Ptr(__v2a, {j}))\n")),
            (CType::Ptr, CTy::Ptr { to, .. }) if matches!(**to, CTy::Struct(_)) => {
                let t = s.trim_start_matches('*');
                setup.push_str(&format!("\t__v2p{n} := (*{t})(__v2rt.Ptr(__v2a, {j}))\n\t__v2a{n} := *__v2p{n}\n"));
                after.push_str(&format!("\t*__v2p{n} = __v2a{n}\n"));
                args.push(format!("&__v2a{n}"));
                continue;
            }
            (CType::Ptr, CTy::Ptr { to, .. }) => {
                let CTy::Func(f) = &**to else { unreachable!("15.3: a pointer parameter is a struct's or a callback") };
                let t = cbs.len();
                cbs.push(trampoline(i, t, f));
                setup.push_str(&callback_closure(i, n, t, j, f, s));
            }
            (CType::Str, _) => setup.push_str(&format!("\t__v2a{n} := __v2rt.Str(__v2a, {j})\n")),
            (CType::Int { signed: true, .. }, _) => setup.push_str(&format!("\t__v2a{n} := {s}(__v2rt.I64(__v2a, {j}))\n")),
            (CType::Int { signed: false, .. }, _) => setup.push_str(&format!("\t__v2a{n} := {s}(__v2rt.U64(__v2a, {j}))\n")),
            (CType::F64 | CType::F32, _) => setup.push_str(&format!("\t__v2a{n} := {s}(__v2rt.F64(__v2a, {j}))\n")),
            // Bool (no other type is a parameter of an export, 15.3).
            _ => setup.push_str(&format!("\t__v2a{n} := __v2rt.Bool(__v2a, {j})\n")),
        }
        args.push(format!("__v2a{n}"));
    }
    let call = format!("{name}({})", args.join(", "));
    let (value, errors) = results(&sig.ret_spelling);
    let failed = format!("\tif __v2err != nil {{\n\t\t__v2rt.Fail(__v2e, __v2err, {i})\n\t\treturn\n\t}}\n");
    let mut body = match (sig.ret == CType::Void, errors) {
        (true, false) => format!("\t{call}\n{after}"),
        (true, true) => format!("\t__v2err := {call}\n{after}{failed}"),
        (false, false) => format!("\t__v2v := {call}\n{after}"),
        (false, true) => format!("\t__v2v, __v2err := {call}\n{after}{failed}"),
    };
    body.push_str(&match sig.ret {
        CType::Void => String::new(),
        CType::Bool => "\t__v2rt.SetBool(__v2r, __v2v)\n".into(),
        CType::Int { signed: true, .. } => "\t__v2rt.SetI64(__v2r, int64(__v2v))\n".into(),
        CType::Int { signed: false, .. } => "\t__v2rt.SetU64(__v2r, uint64(__v2v))\n".into(),
        CType::F64 | CType::F32 => "\t__v2rt.SetF64(__v2r, float64(__v2v))\n".into(),
        CType::OwnedStr => "\t__v2rt.SetStr(__v2r, __v2e, __v2v)\n".into(),
        CType::Struct => format!("\t*(*{value})(__v2rt.Out(__v2r)) = __v2v\n"),
        // A slice: copied into C memory, its pointer and length into V2's two words.
        _ => "\t__v2rt.SetSlice(__v2r, __v2v)\n".into(),
    });
    format!("func V2__x{k}(__v2a, __v2r, __v2e __v2unsafe.Pointer) {{\n\tdefer __v2rt.Catch(__v2e, {i})\n{setup}{body}}}\n")
}

/// A unit's files in the run's Go library (15.4): `u<i>/body.go`, the body in package `u<i>`
/// behind a `//line` directive, and `u<i>/v2.go`, the generated part; and its callbacks' parts of
/// package `rt`.
pub struct Unit {
    pub body: String,
    pub generated: String,
    /// `(first, last, export index)`: `v2.go`'s lines of each shim.
    pub shim_lines: Vec<(u32, u32, usize)>,
    /// `(first, last, local name)`: `v2.go`'s lines of each per-import function.
    pub import_lines: Vec<(u32, u32, String)>,
    /// The C trampolines of its callbacks, and their Go functions, for package `rt`.
    pub trampolines: String,
    pub callbacks: String,
}

/// The body with a `package` clause it may have (from a Go file) blanked, lines kept.
fn without_package(body: &str) -> String {
    let toks = tokenize(body);
    match toks.first() {
        Some(t) if t.kind == K::Ident("package") => {
            let line = t.line as usize;
            body.split('\n').enumerate().map(|(i, l)| if i + 1 == line { "" } else { l }).collect::<Vec<_>>().join("\n")
        }
        _ => body.to_string(),
    }
}

/// The line the `//line` directive gives the empty line after it; the body's line k is reported
/// as `LINE_BASE + k`, which every mapping takes back (15.4, 15.7). A cgo preamble the body
/// starts with must not join the directive's comment group: Go 1.27 groups comments by their
/// real lines (the empty line parts them), Go 1.21 by the directive's (a jump past the
/// directive's own line parts them).
pub const LINE_BASE: u32 = 5;

/// Unit `i` of the run's Go library: its package's two files, the body behind a `//line`
/// directive and an empty line (`LINE_BASE`).
pub fn unit(i: usize, body: &str, exports: &[(&str, &Sig)], imports: &[&str]) -> Unit {
    let body_file = format!("package u{i}\n\n//line __v2_body_{i}:{LINE_BASE}:1\n\n{}", without_package(body));
    let mut cbs = Vec::new();
    let mut tail = String::new();
    let mut import_spans = Vec::new();
    let mut shim_spans = Vec::new();
    for n in imports {
        let w = format!("func {n}(argsJSON string) (string, error) {{\n\treturn __v2rt.Call(__v2api, \"{n}\", argsJSON)\n}}\n");
        import_spans.push((tail.lines().count() as u32, w.lines().count() as u32, n.to_string()));
        tail.push_str(&w);
    }
    for (k, (name, sig)) in exports.iter().enumerate() {
        let s = shim(i, k, name, sig, &mut cbs);
        shim_spans.push((tail.lines().count() as u32, s.lines().count() as u32, k));
        tail.push_str(&s);
    }
    let head = format!("package u{i}\n\nimport (\n\t__v2rt \"v2go/rt\"\n\t__v2unsafe \"unsafe\"\n)\n\nvar __v2api __v2unsafe.Pointer\n\n// V2__init stores the host API (15.4).\nfunc V2__init(p __v2unsafe.Pointer) {{ __v2api = p }}\n\nvar _ = __v2rt.Gone\n\n");
    let base = head.lines().count() as u32 + 1;
    let shim_lines = shim_spans.into_iter().map(|(at, len, k)| (base + at, base + at + len - 1, k)).collect();
    let import_lines = import_spans.into_iter().map(|(at, len, n)| (base + at, base + at + len - 1, n)).collect();
    let (trampolines, callbacks) = cbs.into_iter().unzip::<String, String, Vec<String>, Vec<String>>();
    Unit { body: body_file, generated: format!("{head}{tail}"), shim_lines, import_lines, trampolines: trampolines.concat(), callbacks: callbacks.concat() }
}

/// Package `rt` of the run's Go library (15.4): V2's side of every block's shims, in a package of
/// its own so a block's declarations can't shadow what it uses; the C that calls into V2 (the
/// host API, each callback's trampoline); and SIGPIPE.
pub fn rt(trampolines: &str, callbacks: &str) -> String {
    RT.replace("TRAMPOLINES\n", trampolines).replace("CALLBACKS\n", callbacks).replace("LINE_BASE", &LINE_BASE.to_string())
}

const RT: &str = r#"package rt

/*
#include <poll.h>
#include <stdint.h>
#include <stdlib.h>
typedef struct { uint64_t unit; const char* (*call)(uint64_t, const char*, const char*); const char* (*last_error)(void); void (*fatal)(uint64_t, const char*, size_t); } host_api;
static const char* v2_call(const void* api, const char* name, const char* args) { const host_api* h = api; return h->call(h->unit, name, args); }
static const char* v2_last_error(const void* api) { const host_api* h = api; return h->last_error(); }
static int out_gone(void) {
	struct pollfd p[2] = {{1, 0, 0}, {2, 0, 0}};
	if (poll(p, 2, 0) <= 0) return 0;
	return (p[0].revents & POLLERR) || (p[1].revents & POLLERR);
}
TRAMPOLINES
*/
import "C"

import (
	"errors"
	"fmt"
	"os"
	"os/signal"
	"runtime"
	"strings"
	"sync/atomic"
	"syscall"
	"unsafe"
)

var gone int32

// SIGPIPE comes here, not to Go's default, which ends the process when a write to stdout or
// stderr finds its reader gone, past V2's exit steps: the write fails with EPIPE, as V2's own
// does, and once stdout's or stderr's reader is gone __v2_flush says so (15.4, 16.7).
func init() {
	ch := make(chan os.Signal, 1)
	signal.Notify(ch, syscall.SIGPIPE)
	go func() {
		for range ch {
			if C.out_gone() != 0 {
				atomic.StoreInt32(&gone, 1)
			}
		}
	}()
}

// Gone is 1 once a Go write found stdout's or stderr's reader gone.
func Gone() int32 { return atomic.LoadInt32(&gone) }

func arg(a unsafe.Pointer, k int) unsafe.Pointer { return unsafe.Add(a, k*8) }

func I64(a unsafe.Pointer, k int) int64          { return *(*int64)(arg(a, k)) }
func U64(a unsafe.Pointer, k int) uint64         { return *(*uint64)(arg(a, k)) }
func F64(a unsafe.Pointer, k int) float64        { return *(*float64)(arg(a, k)) }
func Bool(a unsafe.Pointer, k int) bool          { return *(*int64)(arg(a, k)) != 0 }
func Str(a unsafe.Pointer, k int) string         { return C.GoString(*(**C.char)(arg(a, k))) }
func Ptr(a unsafe.Pointer, k int) unsafe.Pointer { return *(*unsafe.Pointer)(arg(a, k)) }

// Slice is a copy of V2's list {data, len} in slot k; Back copies the function's changes back.
func Slice[T any](a unsafe.Pointer, k int) []T {
	h := (*[2]uintptr)(Ptr(a, k))
	out := make([]T, h[1])
	if h[1] > 0 {
		copy(out, unsafe.Slice((*T)(unsafe.Pointer(h[0])), h[1]))
	}
	return out
}

func Back[T any](a unsafe.Pointer, k int, xs []T) {
	h := (*[2]uintptr)(Ptr(a, k))
	if h[1] > 0 {
		copy(unsafe.Slice((*T)(unsafe.Pointer(h[0])), h[1]), xs)
	}
}

func SetI64(r unsafe.Pointer, v int64)   { *(*int64)(r) = v }
func SetU64(r unsafe.Pointer, v uint64)  { *(*uint64)(r) = v }
func SetF64(r unsafe.Pointer, v float64) { *(*float64)(r) = v }
func SetBool(r unsafe.Pointer, v bool) {
	if v {
		*(*int64)(r) = 1
	}
}

// Out is the buffer V2 gave for a struct result.
func Out(r unsafe.Pointer) unsafe.Pointer { return *(*unsafe.Pointer)(r) }

// SetStr: a copy in C memory, which V2 frees with __v2_free; a NUL byte is V2's MarshalError.
func SetStr(r, e unsafe.Pointer, v string) {
	if i := strings.IndexByte(v, 0); i >= 0 {
		set(e, "V2:MarshalError", 0, fmt.Sprintf("the returned string has a NUL byte at index %d", i))
		return
	}
	*(**C.char)(r) = C.CString(v)
}

// SetSlice: a copy in C memory, its pointer and length into the two words r points at; V2 frees
// it with __v2_free_bytes.
func SetSlice[T any](r unsafe.Pointer, xs []T) {
	n := len(xs)
	var d unsafe.Pointer
	if n > 0 {
		var zero T
		d = C.malloc(C.size_t(n) * C.size_t(unsafe.Sizeof(zero)))
		copy(unsafe.Slice((*T)(d), n), xs)
	}
	w := (*[2]uintptr)(Out(r))
	w[0] = uintptr(d)
	w[1] = uintptr(n)
}

func set(e unsafe.Pointer, ty string, line int, msg string) {
	l := ""
	if line > 0 {
		l = fmt.Sprint(line)
	}
	*(**C.char)(e) = C.CString(ty + "\n" + l + "\n" + strings.ReplaceAll(msg, "\x00", "\\0"))
}

func ident(c byte) bool {
	return c == '_' || c >= '0' && c <= '9' || c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c >= 0x80
}

// own is text without V2's package name for block i: `*Odd`, not `*u0.Odd` or `*v2go/u0.Odd`.
func own(text string, i int) string {
	text = strings.ReplaceAll(text, fmt.Sprintf("v2go/u%d.", i), "")
	pkg := fmt.Sprintf("u%d.", i)
	var b strings.Builder
	for j := 0; j < len(text); j++ {
		next := j + len(pkg)
		if strings.HasPrefix(text[j:], pkg) && (j == 0 || !ident(text[j-1])) && next < len(text) && ident(text[next]) && (text[next] < '0' || text[next] > '9') {
			j = next - 1
			continue
		}
		b.WriteByte(text[j])
	}
	return b.String()
}

// Fail stores a non-nil last error result in the error slot: its Go type, its text.
func Fail(e unsafe.Pointer, err error, i int) {
	set(e, own(fmt.Sprintf("%T", err), i), 0, own(err.Error(), i))
}

// Catch, deferred by every shim, turns a panic on the calling goroutine into the error slot, at
// the innermost line of block i's body, which Go counts from LINE_BASE + 1 (15.4).
func Catch(e unsafe.Pointer, i int) {
	x := recover()
	if x == nil {
		return
	}
	file := fmt.Sprintf("__v2_body_%d", i)
	line := 0
	pcs := make([]uintptr, 64)
	frames := runtime.CallersFrames(pcs[:runtime.Callers(2, pcs)])
	for {
		f, more := frames.Next()
		if strings.HasSuffix(f.File, file) && (len(f.File) == len(file) || f.File[len(f.File)-len(file)-1] == '/') {
			line = f.Line - LINE_BASE
			break
		}
		if !more {
			break
		}
	}
	set(e, "panic", line, own(fmt.Sprint(x), i))
}

// Call calls a route of the block's (15.9): the result's JSON text, or the error V2 gave.
func Call(api unsafe.Pointer, name, args string) (string, error) {
	if api == nil {
		return "", errors.New("V2 host API not initialized")
	}
	n := C.CString(name)
	defer C.free(unsafe.Pointer(n))
	j := C.CString(args)
	defer C.free(unsafe.Pointer(j))
	r := C.v2_call(api, n, j)
	if r == nil {
		return "", errors.New(C.GoString(C.v2_last_error(api)))
	}
	return C.GoString(r), nil
}

func cbool(b bool) C.uint8_t {
	if b {
		return 1
	}
	return 0
}

CALLBACKS
"#;

/// `main.go` of the run's Go library: per unit `i`, `__v2_init_<i>` and each export's
/// `__v2x_<i>_<k>`, calling the unit's package; the library's `__v2_free`, `__v2_free_bytes` and
/// `__v2_flush`, which reports a stdout or stderr whose reader went away (16.7).
pub fn main_go(units: &[(usize, usize)]) -> String {
    let imports: String = units.iter().map(|(i, _)| format!("\t__v2u{i} \"v2go/u{i}\"\n")).collect();
    let mut out = format!("package main\n\n// #include <stdlib.h>\nimport \"C\"\n\nimport (\n\t\"unsafe\"\n\n\t__v2rt \"v2go/rt\"\n{imports})\n\n");
    for &(i, count) in units {
        out.push_str(&format!("//export __v2_init_{i}\nfunc __v2_init_{i}(p unsafe.Pointer) {{ __v2u{i}.V2__init(p) }}\n\n"));
        for k in 0..count {
            out.push_str(&format!("//export __v2x_{i}_{k}\nfunc __v2x_{i}_{k}(a, r, e unsafe.Pointer) {{ __v2u{i}.V2__x{k}(a, r, e) }}\n\n"));
        }
    }
    out.push_str("//export __v2_free\nfunc __v2_free(p unsafe.Pointer) { C.free(p) }\n\n//export __v2_free_bytes\nfunc __v2_free_bytes(p unsafe.Pointer, size, align C.size_t) { C.free(p) }\n\n//export __v2_flush\nfunc __v2_flush() C.int { return C.int(__v2rt.Gone()) }\n\nfunc main() {}\n");
    out
}

/// A module's `go.mod` (15.4, 15.5): its name, Go 1.21, the blocks' `// require:` lines.
pub fn go_mod(module: &str, requires: &[String]) -> String {
    let mut out = format!("module {module}\n\ngo 1.21\n");
    if !requires.is_empty() {
        out.push_str("\nrequire (\n");
        for r in requires {
            out.push_str(&format!("\t{r}\n"));
        }
        out.push_str(")\n");
    }
    out
}

/// The `// require: module version` lines of a body (15.7), or the first one V2 can't read
/// (1-based), with why.
pub fn requires(body: &str) -> Result<Vec<String>, (u32, String)> {
    let mut out = Vec::new();
    for (i, l) in body.lines().enumerate() {
        let Some(rest) = l.trim_start().strip_prefix("// require:") else { continue };
        let words: Vec<&str> = rest.split_whitespace().collect();
        match words.as_slice() {
            [module, version] if version.starts_with('v') && !module.contains(['"', '(', ')']) && !version.contains(['"', '(', ')']) => out.push(format!("{module} {version}")),
            _ => return Err((i as u32 + 1, "expected a module and its version, as in // require: github.com/google/uuid v1.6.0".into())),
        }
    }
    Ok(out)
}

/// Program mode (15.5): `main.go` = `package main`, then the body behind `//line __v2_body:…` and
/// an empty line, as a library's unit (`LINE_BASE`); a body without
/// `func main` keeps its imports at the top and the rest goes inside `func main() { … }`, its
/// lines re-synced by a second `//line`.
pub fn program(body: &str, has_main: bool) -> String {
    let body = without_package(body);
    if has_main {
        return format!("package main\n\n//line __v2_body:{LINE_BASE}:1\n\n{body}\n");
    }
    // The leading import declarations: `import "x"`, `import f "x"`, `import ( … )`.
    let toks = tokenize(&body);
    let mut last_line = 0;
    let mut i = 0;
    while i < toks.len() && toks[i].kind == K::Ident("import") && starts_statement(&toks, i) {
        let mut j = i + 1;
        if matches!(toks.get(j).map(|t| t.kind), Some(K::Ident(_) | K::Punct('.'))) {
            j += 1;
        }
        match toks.get(j).map(|t| t.kind) {
            Some(K::Literal) => j += 1,
            Some(K::Punct('(')) => j = group_end(&toks, j),
            _ => break,
        }
        last_line = toks[j - 1].line;
        i = j;
    }
    let lines: Vec<&str> = body.split('\n').collect();
    let (imports, rest) = lines.split_at((last_line as usize).min(lines.len()));
    let imports = if imports.is_empty() { String::new() } else { format!("{}\n", imports.join("\n")) };
    format!("package main\n\n//line __v2_body:{LINE_BASE}:1\n\n{imports}func main() {{\n//line __v2_body:{}:1\n\n{}\n}}\n", last_line + LINE_BASE, rest.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(body: &str) -> Vec<String> {
        definitions(body).into_iter().map(|d| d.name).collect()
    }

    #[test]
    fn functions_at_statement_start() {
        // Comments, strings, raw strings and runes hide what's in them; a method, a function
        // literal, a function inside a function, `init` and `_` aren't top-level functions.
        let body = "import \"strings\"\n// func fake() {}\nvar s = \"func nope() {\"\nvar r = `\nfunc raw() {\n`\nvar c = '{'\nvar lit = func(x int) int { return x }\nfunc add(a, b int64) int64 {\n\tinner := func() {}\n\tinner()\n\treturn a + b\n}\ntype S struct{ X int64 }\nfunc (s S) Method() int64 { return s.X }\n/* func block() {} */\nfunc shout(s string) string {\n\treturn strings.ToUpper(s)\n}\nfunc init() {}\nfunc _() {}\n";
        assert_eq!(names(body), ["add", "shout"]);
        let d = definitions(body);
        assert_eq!((d[0].line, d[1].line), (9, 17));
        let add = d[0].head.as_ref().unwrap();
        assert_eq!(add.params.len(), 2);
        assert_eq!(add.params[0].ty, CType::Int { size: 8, signed: true });
    }

    #[test]
    fn types_and_results() {
        let one = |body: &str| definitions(body).remove(0);
        let s = one("func f(a int8, b uint16, c rune, d uintptr, e float32, g bool, h string, k byte) float64 { return 0 }").head.unwrap();
        let tys: Vec<CType> = s.params.iter().map(|p| p.ty).collect();
        assert_eq!(tys, [CType::Int { size: 1, signed: true }, CType::Int { size: 2, signed: false }, CType::Int { size: 4, signed: true }, CType::Int { size: 8, signed: false }, CType::F32, CType::Bool, CType::Str, CType::Int { size: 1, signed: false }]);
        assert_eq!(s.ret, CType::F64);
        let e = one("func f(s string) (n int, err error) { return 0, nil }").head.unwrap();
        assert_eq!((e.ret, &*e.ret_spelling), (CType::Int { size: 8, signed: true }, "(int, error)"));
        assert_eq!(results(&e.ret_spelling), ("int", true));
        let only = one("func f() error { return nil }").head.unwrap();
        assert_eq!((only.ret, &*only.ret_spelling), (CType::Void, "error"));
        assert_eq!(one("func f() string { return \"\" }").head.unwrap().ret, CType::OwnedStr);
        assert_eq!(one("func f(m map[string]int) {}").unsupported.as_deref(), Some("parameter 1 has unsupported type map[string]int"));
        assert_eq!(one("func f(xs ...int) {}").unsupported.as_deref(), Some("parameter 1 has unsupported type ...int"));
        assert_eq!(one("func f() (int, int) { return 1, 2 }").unsupported.as_deref(), Some("it returns 2 values; return one (and an error)"));
        assert_eq!(one("func f(xs []string) {}").unsupported.as_deref(), Some("parameter 1 has unsupported type []string"));
        assert!(one("func f[T any](x T) T { return x }").head.is_err());
    }

    #[test]
    fn rich_types() {
        let body = "type (\n\tPt struct {\n\t\tX, Y float64 `json:\"x\"`\n\t\tTag  [2]uint8\n\t}\n\tPlain struct {\n\t\tPt\n\t}\n\tBlank struct {\n\t\t_ int32\n\t\tX int32\n\t}\n\tEmpty struct{}\n)\nfunc f(a []float64, b []Pt, c Pt, d *Pt, g func(int64, bool) int64) []Pt { return nil }\nfunc h(p Plain) {}\nfunc k(cb func(string)) {}\nfunc m(b Blank) {}\nfunc e(x Empty) {}\nfunc n(cb func(a, b int64) int64) {}\n";
        let defs = definitions(body);
        let f = defs[0].head.as_ref().unwrap();
        assert!(defs[0].unsupported.is_none(), "{:?}", defs[0].unsupported);
        let p = &f.params;
        assert!(p[0].slice && p[1].slice);
        let CTy::Struct(pt) = &p[2].c else { panic!("{:?}", p[2].c) };
        assert_eq!((pt.size, pt.fields.len(), pt.fields[2].offset), (24, 3, 16));
        assert!(matches!(&p[3].c, CTy::Ptr { to, .. } if matches!(**to, CTy::Struct(_))));
        assert!(matches!(&p[4].c, CTy::Ptr { to, .. } if matches!(&**to, CTy::Func(fty) if fty.params.len() == 2)));
        assert!(f.ret_slice);
        let why = |name: &str| defs.iter().find(|d| d.name == name).unwrap().unsupported.clone();
        assert_eq!(why("h").unwrap(), "parameter 1 has type Plain, which has an embedded field");
        assert!(why("k").unwrap().starts_with("parameter 1: a callback's parameter type string"), "{:?}", why("k"));
        assert_eq!(why("m").unwrap(), "parameter 1 has type Blank, which has a blank (_) field");
        assert_eq!(why("e").unwrap(), "parameter 1 has type Empty, which has no fields");
        // `a, b int64` in a callback's type: both int64.
        assert!(why("n").is_none(), "{:?}", why("n"));
        // The shims read each from its slot through package rt; a callback gets a trampoline.
        let u = unit(0, body, &[("f", f)], &["mean"]);
        for want in [
            "func V2__x0(__v2a, __v2r, __v2e __v2unsafe.Pointer) {\n\tdefer __v2rt.Catch(__v2e, 0)\n",
            "__v2a1 := __v2rt.Slice[float64](__v2a, 0)",
            "__v2a2 := __v2rt.Slice[Pt](__v2a, 1)",
            "__v2a3 := *(*Pt)(__v2rt.Ptr(__v2a, 2))",
            "__v2p4 := (*Pt)(__v2rt.Ptr(__v2a, 3))",
            "*__v2p4 = __v2a4",
            "__v2a5 := func(__v2x0 int64, __v2x1 bool) int64 {\n\t\treturn int64(__v2rt.Cb0_0(__v2f5, int64(__v2x0), __v2x1))",
            "__v2rt.Back(__v2a, 1, __v2a2)",
            "func mean(argsJSON string) (string, error) {\n\treturn __v2rt.Call(__v2api, \"mean\", argsJSON)",
            "__v2rt.SetSlice(__v2r, __v2v)",
        ] {
            assert!(u.generated.contains(want), "{want}\n{}", u.generated);
        }
        // The block's own package names no builtin and imports no "C".
        for not in ["copy(", "make(", "len(", "recover(", " any", "import \"C\""] {
            assert!(!u.generated.contains(not), "{not}\n{}", u.generated);
        }
        assert_eq!(u.trampolines, "static int64_t __v2_cb_0_0(const void* f, int64_t a0, uint8_t a1) { return ((int64_t (*)(int64_t, _Bool))f)(a0, a1); }\n");
        assert_eq!(u.callbacks, "func Cb0_0(f unsafe.Pointer, a0 int64, a1 bool) int64 {\n\treturn int64(C.__v2_cb_0_0(f, C.int64_t(a0), cbool(a1)))\n}\n");
        assert!(rt(&u.trampolines, &u.callbacks).contains("static int64_t __v2_cb_0_0(") && rt(&u.trampolines, &u.callbacks).contains("func Cb0_0("));
        // An empty line after the directive keeps it out of a cgo preamble the body starts with.
        assert!(u.body.starts_with("package u0\n\n//line __v2_body_0:5:1\n\ntype ("));
        assert!(rt("", "").contains("line = f.Line - 5\n"));
        assert!(main_go(&[(0, 1), (3, 2)]).contains("//export __v2x_3_1\nfunc __v2x_3_1(a, r, e unsafe.Pointer) { __v2u3.V2__x1(a, r, e) }"));
    }

    #[test]
    fn what_the_review_found() {
        // 6.3's review. A `NAME struct {` inside another spec of a `type ( … )` group (a generic
        // struct's field, an interface's method) is no struct of the block: the real one keeps its
        // layout, or Go would write past V2's copy.
        let defs = definitions("type Meta struct {\n\tVersion int32\n\tCount   int64\n}\ntype (\n\tPage[T any] struct {\n\t\tItems []T\n\t\tMeta  struct{ Total int32 }\n\t}\n\tV interface { Visit(Meta struct{ A int8 }) }\n\tID int\n)\nfunc f(m Meta) {}\n");
        let CTy::Struct(m) = &defs[0].head.as_ref().unwrap().params[0].c else { panic!() };
        assert_eq!((m.size, m.fields.iter().map(|f| &*f.name).collect::<Vec<_>>()), (16, vec!["Version", "Count"]));
        // Go's integer literals: `010` is octal.
        let defs = definitions("type R struct {\n\tA [010]uint8\n\tB [0x10]uint8\n\tC [0b11]uint8\n\tD [1_0]uint8\n}\nfunc f(r R) {}\n");
        let CTy::Struct(r) = &defs[0].head.as_ref().unwrap().params[0].c else { panic!() };
        assert_eq!(r.size, 8 + 16 + 3 + 10);
        // gofmt's spacing in messages; a callback's result written `(R)` or `(r R)`.
        let why = |b: &str| definitions(b).remove(0).unsupported.unwrap();
        assert_eq!(why("func b(ch chan<- int) {}"), "parameter 1 has unsupported type chan<- int");
        assert_eq!(why("func b(ch <-chan *int) {}"), "parameter 1 has unsupported type <-chan *int");
        assert_eq!(why("func d(s struct{ A int; B int }) {}"), "parameter 1 has unsupported type struct{ A int; B int }");
        assert_eq!(why("func f(x [2*3]int) {}"), "parameter 1 has unsupported type [2 * 3]int");
        assert_eq!(why("func f(x interface{M()}) {}"), "parameter 1 has unsupported type interface{ M() }");
        assert_eq!(why("func f(x []*int) {}"), "parameter 1 has unsupported type []*int");
        for ok in ["func ff(f func(int64) (int64)) int64 { return f(1) }", "func ff(f func(int64) (r int64)) int64 { return f(1) }", "func ff(f func(int64) ()) {}"] {
            assert!(definitions(ok)[0].unsupported.is_none(), "{ok}");
        }
        let u = unit(0, "func ff(f func(int64) (r int64)) int64 { return f(1) }", &[("ff", &definitions("func ff(f func(int64) (r int64)) int64 { return f(1) }")[0].head.clone().unwrap())], &[]);
        assert!(u.generated.contains("__v2a1 := func(__v2x0 int64) int64 {"), "{}", u.generated);
    }

    #[test]
    fn types_come_from_tokens() {
        // A comment or a line break inside a type reaches neither a message nor a shim.
        let defs = definitions("func apply(\n\tf func(\n\t\ta int64, // the running total\n\t\tb int64,\n\t) int64,\n\tx int64,\n) int64 {\n\treturn f(x, 1)\n}\nfunc m(x map[string]/* odd */int) {}\n");
        let ap = defs[0].head.as_ref().unwrap();
        assert_eq!(&*ap.params[0].spelling, "func(a int64, b int64) int64");
        assert_eq!(defs[1].unsupported.as_deref(), Some("parameter 1 has unsupported type map[string]int"));
    }

    #[test]
    fn programs_keep_their_imports_first() {
        assert_eq!(program("package main\nfunc main() {}\n", true), "package main\n\n//line __v2_body:5:1\n\n\nfunc main() {}\n\n");
        let g = program("import (\n\t\"fmt\"\n)\nimport s \"strings\"\nfmt.Println(s.ToUpper(\"x\"))", false);
        assert_eq!(g, "package main\n\n//line __v2_body:5:1\n\nimport (\n\t\"fmt\"\n)\nimport s \"strings\"\nfunc main() {\n//line __v2_body:9:1\n\nfmt.Println(s.ToUpper(\"x\"))\n}\n");
        assert_eq!(program("x := 1\n_ = x", false), "package main\n\n//line __v2_body:5:1\n\nfunc main() {\n//line __v2_body:5:1\n\nx := 1\n_ = x\n}\n");
        assert_eq!(requires("// require: github.com/google/uuid v1.6.0\n").unwrap(), ["github.com/google/uuid v1.6.0"]);
        assert_eq!(requires("\n// require: uuid\n").unwrap_err().0, 2);
    }
}
