//! Rust blocks: signature extraction and generated sources (INTERNALS 15.3-15.5).
//!
//! A small tokenizer feeds a depth-0 item walk for `fn` heads; types are matched as token lists
//! (`&'a str` is `&str`). The generated `lib.rs` holds the body on lines 1..N (Rust has no
//! `#line`), then `mod v2`, one `catch_unwind` shim per export and the `__v2_*` functions.

use super::c::Def;
use super::shims::Generated;
use crate::ffi::types::{CTy, CType, Param, Sig};

#[derive(Clone, Copy, Debug, PartialEq)]
enum K<'a> {
    Ident(&'a str),
    Lifetime,
    Literal,
    Punct(char),
    Arrow,
}

#[derive(Clone, Copy, Debug)]
struct T<'a> {
    kind: K<'a>,
    lo: usize,
    hi: usize,
}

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
            while i < b.len() {
                if src[i..].starts_with("/*") {
                    depth += 1;
                    i += 2;
                } else if src[i..].starts_with("*/") {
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
            out.push(T { kind: K::Ident(&src[lo..i]), lo, hi: i });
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
                out.push(T { kind: K::Literal, lo, hi: i });
                continue;
            }
        }
        if c == b'"' || ((c == b'b' || c == b'c') && b.get(i + 1) == Some(&b'"')) {
            i += if c == b'"' { 1 } else { 2 };
            while i < b.len() && b[i] != b'"' {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 1).min(b.len());
            out.push(T { kind: K::Literal, lo, hi: i });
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
                out.push(T { kind: K::Literal, lo, hi: i });
            } else {
                i = start;
                while i < b.len() && (b[i] == b'_' || b[i].is_ascii_alphanumeric()) {
                    i += 1;
                }
                out.push(T { kind: K::Lifetime, lo, hi: i });
            }
            continue;
        }
        if c == b'_' || c.is_ascii_alphabetic() || c >= 0x80 {
            while i < b.len() && (b[i] == b'_' || b[i].is_ascii_alphanumeric() || b[i] >= 0x80) {
                i += 1;
            }
            out.push(T { kind: K::Ident(&src[lo..i]), lo, hi: i });
            continue;
        }
        if c.is_ascii_digit() {
            while i < b.len() && (b[i] == b'_' || b[i] == b'.' || b[i].is_ascii_alphanumeric()) {
                i += 1;
            }
            out.push(T { kind: K::Literal, lo, hi: i });
            continue;
        }
        if src[i..].starts_with("->") {
            i += 2;
            out.push(T { kind: K::Arrow, lo, hi: i });
            continue;
        }
        let ch = src[i..].chars().next().unwrap_or(' ');
        i += ch.len_utf8();
        out.push(T { kind: K::Punct(ch), lo, hi: i });
    }
    out
}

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
                if let Some(def) = function(body, &toks, &item) {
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

/// An item's tokens (before its `{`) as a `fn` head, if it is one.
fn function(body: &str, toks: &[T<'_>], item: &[usize]) -> Option<Def> {
    let at = |k: usize| toks[item[k]].kind;
    let fn_at = (0..item.len()).find(|&k| at(k) == K::Ident("fn"))?;
    let name = match item.get(fn_at + 1).map(|&k| toks[k].kind) {
        Some(K::Ident(n)) => n.to_string(),
        _ => return None,
    };
    let line = body[..toks[item[fn_at + 1]].lo].matches('\n').count() as u32 + 1;
    let def = |head: Result<Sig, String>, unsupported: Option<String>| Some(Def { name: name.clone(), head, unsupported, is_static: false, is_inline: false, line });
    // Qualifiers: `pub`, `pub(…)`, `const`, `extern "C"`; anything else (`unsafe`, `async`) makes
    // the head unreadable.
    let mut k = 0;
    while k < fn_at {
        match at(k) {
            K::Ident("pub") if matches!(item.get(k + 1).map(|&x| toks[x].kind), Some(K::Punct('('))) => {
                k += 1;
                // Skip the group's tokens, which `definitions` added whole.
                let mut depth = 0usize;
                while k < fn_at {
                    match at(k) {
                        K::Punct('(') => depth += 1,
                        K::Punct(')') => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    k += 1;
                }
            }
            K::Ident("pub") | K::Ident("const") => {}
            K::Ident("extern") if matches!(item.get(k + 1).map(|&x| toks[x].kind), Some(K::Literal)) => k += 1,
            _ => return def(Err("its signature cannot be read".into()), None),
        }
        k += 1;
    }
    let mut k = fn_at + 2;
    if !matches!(item.get(k).map(|&x| toks[x].kind), Some(K::Punct('('))) {
        // `fn f<T>(…)`: generics.
        return def(Err("its signature cannot be read".into()), None);
    }
    let open = k;
    let mut depth = 0usize;
    while k < item.len() {
        match at(k) {
            K::Punct('(') => depth += 1,
            K::Punct(')') => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        k += 1;
    }
    let close = k;
    let params_toks: Vec<usize> = item[open + 1..close.min(item.len())].to_vec();
    let rest: Vec<usize> = item.get(close + 1..).map(<[usize]>::to_vec).unwrap_or_default();
    if rest.iter().any(|&x| toks[x].kind == K::Ident("where")) {
        return def(Err("its signature cannot be read".into()), None);
    }
    let ret_toks: &[usize] = match rest.first().map(|&x| toks[x].kind) {
        None => &[],
        Some(K::Arrow) => &rest[1..],
        Some(_) => return def(Err("its signature cannot be read".into()), None),
    };
    let mut params = Vec::new();
    let mut unsupported = None;
    for (n, p) in split_commas(toks, &params_toks).into_iter().enumerate() {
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
        // V2's string lives only during the call, so a parameter that claims it for longer (a
        // `&'static str`, which the function could keep) can't be given one (15.3).
        let named_lifetime = ty.iter().any(|&x| toks[x].kind == K::Lifetime && &body[toks[x].lo..toks[x].hi] != "'_");
        let ctype = match rust_type(toks, ty, false) {
            Some(CType::Str) if named_lifetime => {
                unsupported.get_or_insert(format!("parameter {} has type {spelling}, but V2's string lives only during the call: take &str", n + 1));
                CType::Void
            }
            Some(t) => t,
            None => {
                unsupported.get_or_insert(format!("parameter {} has unsupported type {spelling}", n + 1));
                CType::Void
            }
        };
        params.push(Param { ty: ctype, non_null: ctype == CType::Str, char_buffer: false, name: pname.map(Into::into), spelling: spelling.into(), c: CTy::from_ctype(ctype) });
    }
    let ret_spelling = if ret_toks.is_empty() { "()".to_string() } else { text(body, toks, ret_toks) };
    let ret = match rust_type(toks, ret_toks, true) {
        Some(t) => t,
        None => {
            if unsupported.is_none() {
                unsupported = Some(format!("the result has unsupported type {ret_spelling}"));
            }
            CType::Void
        }
    };
    let sig = Sig { name: name.as_str().into(), ret, ret_spelling: ret_spelling.into(), params, ret_c: CTy::from_ctype(ret), variadic: false, link: None };
    def(Ok(sig), unsupported)
}

/// The tokens of a parameter list split at depth-0 commas (counting `()`, `[]`, `<>`).
fn split_commas(toks: &[T<'_>], list: &[usize]) -> Vec<Vec<usize>> {
    let mut out = vec![Vec::new()];
    let mut depth = 0i32;
    for &x in list {
        match toks[x].kind {
            K::Punct('(' | '[' | '<') => depth += 1,
            K::Punct(')' | ']' | '>') => depth -= 1,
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

/// The source text of some tokens, its whitespace collapsed: `&'a mut str`.
fn text(body: &str, toks: &[T<'_>], ids: &[usize]) -> String {
    let (Some(&a), Some(&b)) = (ids.first(), ids.last()) else { return String::new() };
    body[toks[a].lo..toks[b].hi].split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 15.3's Rust column: the lowered type, or `None` when unsupported. `result`: `&str` is a
/// parameter type only; `String` comes back as a heap copy (`OwnedStr`).
fn rust_type(toks: &[T<'_>], ty: &[usize], result: bool) -> Option<CType> {
    let kinds: Vec<K<'_>> = ty.iter().map(|&x| toks[x].kind).filter(|k| *k != K::Lifetime).collect();
    match kinds.as_slice() {
        [] if result => Some(CType::Void),
        [K::Punct('('), K::Punct(')')] if result => Some(CType::Void),
        [K::Ident(w)] => Some(match *w {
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
            "String" if result => CType::OwnedStr,
            "String" => CType::Str,
            _ => return None,
        }),
        [K::Punct('&'), K::Ident("str")] if !result => Some(CType::Str),
        _ => None,
    }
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
        match p.ty {
            CType::Str => {
                setup.push_str(&format!(
                    "        let __v2_p{n} = {} as *const ::std::os::raw::c_char;\n        let __v2_s{n} = match unsafe {{ ::std::ffi::CStr::from_ptr(__v2_p{n}) }}.to_str() {{ ::std::result::Result::Ok(__v2_x) => __v2_x, ::std::result::Result::Err(_) => return ::std::result::Result::Err((\"V2:MarshalError\", ::std::string::String::from(\"argument {n} is not valid UTF-8\"))) }};\n",
                    read("p")
                ));
                args.push(if &*p.spelling == "String" { format!("::std::borrow::ToOwned::to_owned(__v2_s{n})") } else { format!("__v2_s{n}") });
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
    let call = format!("crate::{name}({})", args.join(", "));
    let store = |field: &str, cast: &str| format!("        let __v2_v = {call};\n        unsafe {{ (*__v2_ret).{field} = __v2_v{cast}; }}\n        ::std::result::Result::Ok(())\n");
    let value = match sig.ret {
        CType::Void => format!("        {call};\n        ::std::result::Result::Ok(())\n"),
        CType::OwnedStr => format!(
            "        match ::std::ffi::CString::new({call}) {{ ::std::result::Result::Ok(__v2_c) => {{ unsafe {{ (*__v2_ret).p = __v2_c.into_raw() as *const ::std::ffi::c_void; }} ::std::result::Result::Ok(()) }} ::std::result::Result::Err(__v2_e) => ::std::result::Result::Err((\"V2:MarshalError\", ::std::format!(\"the returned string has a NUL byte at index {{}}\", __v2_e.nul_position()))) }}\n"
        ),
        CType::Int { signed: true, .. } | CType::Bool => store("i", " as i64"),
        CType::Int { signed: false, .. } => store("u", " as u64"),
        CType::F64 => store("d", ""),
        // F32 (a `&str` result is refused, 15.3).
        _ => store("d", " as f64"),
    };
    // A panic's payload is forgotten, not dropped: a payload whose Drop panics would abort V2.
    format!(
        "#[no_mangle]\npub extern \"C\" fn __v2x_{name}(__v2_a: *const v2::Slot, __v2_ret: *mut v2::Slot, __v2_err: *mut *mut ::std::os::raw::c_char) {{\n    let _ = (__v2_a, __v2_ret);\n    let __v2_was = v2::IN_SHIM.with(|__v2_f| __v2_f.replace(true));\n    v2::PANIC_LINE.with(|__v2_l| __v2_l.set(0));\n    let __v2_r = ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| -> ::std::result::Result<(), (&'static str, ::std::string::String)> {{\n{setup}{value}    }}));\n    v2::IN_SHIM.with(|__v2_f| __v2_f.set(__v2_was));\n    match __v2_r {{\n        ::std::result::Result::Ok(::std::result::Result::Ok(())) => {{}}\n        ::std::result::Result::Ok(::std::result::Result::Err((__v2_t, __v2_m))) => v2::set_err(__v2_err, __v2_t, 0, &__v2_m),\n        ::std::result::Result::Err(__v2_p) => {{\n            let __v2_line = v2::PANIC_LINE.with(|__v2_l| __v2_l.replace(0));\n            v2::set_err(__v2_err, \"panic\", __v2_line, &v2::payload(&*__v2_p));\n            ::std::mem::forget(__v2_p);\n        }}\n    }}\n}}\n"
    )
}

/// Library mode (15.4): `lib.rs` = the body on lines 1..N, then `mod v2`, the shims and the tail.
pub fn library(body: &str, exports: &[(&str, &Sig)], imports: &[&str]) -> Generated {
    let body_lines = body.lines().count() as u32;
    let nl = if body.ends_with('\n') || body.is_empty() { "" } else { "\n" };
    let mut gen = String::from(MOD_V2);
    // One function per inner `@import`, by its local name (DOCS 11.6).
    let mut import_lines = Vec::new();
    for n in imports {
        let w = format!("#[allow(dead_code)]\nfn {n}(args_json: &str) -> ::std::result::Result<::std::string::String, ::std::string::String> {{\n    v2::call(\"{n}\", args_json)\n}}\n");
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
    Generated { source: format!("{body}{nl}{gen}"), header: None, prelude: gen.clone(), shim_lines, import_lines, file: "lib.rs", body_line: 1, gen_line: body_lines + 1 }
}

/// Program mode (15.5): a body with `fn main` as it is; one without, inside `fn main() { … }`,
/// where its helper functions and `use` lines are legal too.
pub fn program(body: &str, has_main: bool) -> Generated {
    let nl = if body.ends_with('\n') || body.is_empty() { "" } else { "\n" };
    if has_main {
        return Generated { source: format!("{body}{nl}"), header: None, prelude: String::new(), shim_lines: Vec::new(), import_lines: Vec::new(), file: "main.rs", body_line: 1, gen_line: 0 };
    }
    let (head, tail) = ("fn main() {\n", "}\n");
    Generated { source: format!("{head}{body}{nl}{tail}"), header: None, prelude: format!("{head}\u{0}{tail}"), shim_lines: Vec::new(), import_lines: Vec::new(), file: "main.rs", body_line: 2, gen_line: 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(body: &str) -> Vec<String> {
        definitions(body).into_iter().map(|d| d.name).collect()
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
    fn types_and_heads() {
        let one = |body: &str| definitions(body).remove(0);
        let d = one("fn f(s: String) -> String { s }");
        let s = d.head.unwrap();
        assert_eq!((s.params[0].ty, s.params[0].non_null, s.ret), (CType::Str, true, CType::OwnedStr));
        assert_eq!(one("fn f(s: &mut str) {}").unsupported.as_deref(), Some("parameter 1 has unsupported type &mut str"));
        assert_eq!(one("fn f(s: &'static str) {}").unsupported.as_deref(), Some("parameter 1 has type &'static str, but V2's string lives only during the call: take &str"));
        assert_eq!(one("fn f() -> &'static str { \"\" }").unsupported.as_deref(), Some("the result has unsupported type &'static str"));
        assert_eq!(one("fn f(v: Vec<i32>, n: i128) {}").unsupported.as_deref(), Some("parameter 1 has unsupported type Vec<i32>"));
        assert!(one("fn f<T>(x: T) {}").head.is_err());
        assert!(one("unsafe fn f() {}").head.is_err());
        assert!(one("async fn f() {}").head.is_err());
        assert!(one("fn f(x: i32) -> i32 where i32: Copy { x }").head.is_err());
        assert!(one("pub(crate) extern \"C\" fn f(mut x: i32, _: bool) {}").head.is_ok());
        assert_eq!(one("fn f() -> ! { loop {} }").unsupported.as_deref(), Some("the result has unsupported type !"));
    }

    #[test]
    fn a_program_without_main_is_wrapped() {
        let g = program("println!(\"hi\");", false);
        assert_eq!(g.source, "fn main() {\nprintln!(\"hi\");\n}\n");
        assert_eq!(g.body_line, 2);
    }
}
