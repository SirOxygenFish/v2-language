//! Generated sources and C-ABI shims (INTERNALS 15.4, 15.5).
//!
//! Generated text is position-independent: no `.v2` path, no absolute line number, no runtime
//! value, so moving a block or editing the lines above it keeps its cache key. `#line` names the
//! body `__v2_body` and the generated tail `__v2_gen`, which diagnostics are mapped from (15.7).
//!
//! Also what the scans of Zig, Go and Rust bodies (15.3) share: their tokens, their structs'
//! layouts, and the parameters and results made of the types they read.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::rc::Rc;

use crate::ffi::cdecl::{own_name, vector_type};
use crate::ffi::types::{CTy, CType, FnTy, Param, Sig, StructDef};

/// A unit's generated files: the source, `v2.h` (library mode), the text that isn't the body
/// (for the cache key's `prelude`), and which `__v2_gen` lines belong to which export.
pub struct Generated {
    pub source: String,
    pub header: Option<String>,
    /// Other files of the build folder, by path in it: a Go program's `go.mod`, C's and C++'s `v2_gen.h`.
    pub extra: Vec<(String, String)>,
    pub prelude: String,
    /// `(first, last, export index)`: 1-based `__v2_gen` lines of each shim.
    pub shim_lines: Vec<(u32, u32, usize)>,
    /// `(first, last, local name)`: Rust's per-import functions, by `__v2_gen` line (C's are in
    /// `v2.h`).
    pub import_lines: Vec<(u32, u32, String)>,
    /// The source's file name in the build folder.
    pub file: &'static str,
    /// Rust, which has no `#line`: the source line of body line 1, and of `__v2_gen`'s line 1 (0:
    /// none). C names both with `#line`.
    pub body_line: u32,
    pub gen_line: u32,
}

/// Appends `pieces` to the generated part, each given with its import's name or its export's index,
/// and returns that after the first and the last line of the piece there (1-based).
pub fn append<N>(gen: &mut String, pieces: impl Iterator<Item = (N, String)>) -> Vec<(u32, u32, N)> {
    let mut last = gen.lines().count() as u32;
    pieces
        .map(|(name, text)| {
            let first = last + 1;
            last += text.lines().count() as u32;
            gen.push_str(&text);
            (first, last, name)
        })
        .collect()
}

/// A token's kind in a Zig, Go or Rust body.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum K<'a> {
    /// An identifier or a keyword; in Zig and Go a number too.
    Ident(&'a str),
    /// Zig's `@name`: a builtin call such as `@import`.
    Builtin,
    /// A string of any kind, a char or a rune; also Zig's `@"…"` name and Rust's number.
    Literal,
    /// Rust's `'a`.
    Lifetime,
    /// Rust's `->`.
    Arrow,
    Punct(char),
}

#[derive(Clone, Copy, Debug)]
pub struct T<'a> {
    pub kind: K<'a>,
    pub lo: usize,
    pub hi: usize,
    /// The body line the token starts on (1-based): Go ends a statement at a line break.
    pub line: u32,
}

/// Adds the token at `lo..hi` of `src`, with its line.
pub fn push<'a>(toks: &mut Vec<T<'a>>, src: &str, kind: K<'a>, lo: usize, hi: usize) {
    let (from, line) = toks.last().map_or((0, 1), |t| (t.lo, t.line));
    toks.push(T { kind, lo, hi, line: line + src[from..lo].matches('\n').count() as u32 });
}

/// The index after the bracket group that opens at `open` (`()`, `[]` and `{}` counted together).
pub fn group_end(toks: &[T<'_>], open: usize) -> usize {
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

/// The brackets of Zig's and Go's types: the opening ones, then the closing ones.
pub const BRACKETS: (&str, &str) = ("([{", ")]}");

/// The position in `list` of the bracket that closes the one at `open`, `brackets` counted together.
pub fn matching(toks: &[T<'_>], list: &[usize], open: usize, brackets: (&str, &str)) -> Option<usize> {
    let mut depth = 0usize;
    for (k, &x) in list.iter().enumerate().skip(open) {
        match toks[x].kind {
            K::Punct(c) if brackets.0.contains(c) => depth += 1,
            K::Punct(c) if brackets.1.contains(c) => {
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

/// The tokens of a list split at the commas outside `brackets`.
pub fn split_commas(toks: &[T<'_>], list: &[usize], brackets: (&str, &str)) -> Vec<Vec<usize>> {
    let mut out = vec![Vec::new()];
    let mut depth = 0i32;
    for &x in list {
        match toks[x].kind {
            K::Punct(c) if brackets.0.contains(c) => depth += 1,
            K::Punct(c) if brackets.1.contains(c) => depth -= 1,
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

/// A Zig or Go struct's fields and their types' tokens, or why V2 can't lay it out.
pub type Fields = Result<Vec<(String, Vec<usize>)>, String>;

/// The structs of a Zig or Go body, read once, and the layouts made of them: C's rules (16.8:
/// each field at its alignment, the size rounded up), which an `extern struct` follows, and Go on
/// 64-bit Linux for these fields.
pub struct Structs<'s, 'a> {
    pub toks: &'s [T<'a>],
    pub items: HashMap<String, Fields>,
    pub made: HashMap<String, Rc<StructDef>>,
    /// The language's numbers and `bool`.
    pub scalar: fn(&str) -> Option<CType>,
    /// The number an array's length is written as.
    pub length: fn(&str) -> Option<usize>,
}

impl Structs<'_, '_> {
    /// `name`'s layout; `Err("")` for a type that isn't a struct of the body, else why it can't
    /// be one.
    fn layout(&mut self, name: &str, depth: usize) -> Result<Rc<StructDef>, String> {
        if let Some(d) = self.made.get(name) {
            return Ok(d.clone());
        }
        let Some(fields) = self.items.get(name) else { return Err(String::new()) };
        let fields = fields.clone().map_err(|why| format!("type {name}, {why}"))?;
        if depth > 16 {
            return Err(format!("type {name}, which holds itself"));
        }
        let mut out = Vec::new();
        for (field, ty) in fields {
            let c = self.field_type(&ty, depth).map_err(|why| if why.is_empty() { format!("type {name}, whose field {field} has a type V2 can't lay out") } else { why })?;
            out.push((Rc::from(field.as_str()), c));
        }
        lay_out(&mut self.made, name, out)
    }

    /// A struct of the body by value or behind a pointer; `Ok(None)` for a type that isn't one.
    pub fn named(&mut self, w: &str) -> Result<Option<Rc<StructDef>>, String> {
        match self.layout(w, 0) {
            Ok(d) => Ok(Some(d)),
            Err(e) if e.is_empty() => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// A field's type: a number, `bool`, `[N]T` (N > 0) or another struct of the body.
    fn field_type(&mut self, ty: &[usize], depth: usize) -> Result<CTy, String> {
        let kinds: Vec<K<'_>> = ty.iter().map(|&x| self.toks[x].kind).collect();
        match kinds.as_slice() {
            [K::Ident(w)] => match (self.scalar)(w) {
                Some(t) => Ok(CTy::from_ctype(t)),
                None => self.layout(w, depth + 1).map(CTy::Struct),
            },
            [K::Punct('['), K::Ident(n), K::Punct(']'), _, ..] => match (self.length)(n) {
                Some(n) if n > 0 => Ok(CTy::Array(Rc::new(self.field_type(&ty[3..], depth)?), n)),
                _ => Err(String::new()),
            },
            _ => Err(String::new()),
        }
    }

    /// A slice's item type: a number, `bool` or a struct of the body.
    pub fn item(&mut self, w: &str) -> Result<CTy, String> {
        match (self.scalar)(w) {
            Some(t) => Ok(CTy::from_ctype(t)),
            None => self.layout(w, 0).map(CTy::Struct),
        }
    }
}

/// The layout of struct `name` with these fields, kept in `made`, or why it can't have one.
pub fn lay_out(made: &mut HashMap<String, Rc<StructDef>>, name: &str, fields: Vec<(Rc<str>, CTy)>) -> Result<Rc<StructDef>, String> {
    let def = StructDef::new(name.into(), fields).ok_or_else(|| format!("type {name}, which is too large to lay out"))?;
    // A struct of no size has no libffi type (16.8).
    if def.size == 0 {
        return Err(format!("type {name}, which has no fields"));
    }
    let def = Rc::new(def);
    made.insert(name.to_string(), def.clone());
    Ok(def)
}

/// What a type is to V2 (15.3's tables).
pub enum Kind {
    Void,
    /// A number or `bool`.
    Scalar(CType),
    /// A string; `mutable`: one the function may write (Zig's `[]u8`), which V2's can't be.
    Text { mutable: bool },
    /// `&[T]`, `[]T`, `Vec<T>`: its items' type; `mutable`: what the function writes is copied back.
    Slice { item: CTy, mutable: bool },
    /// A struct by value.
    Struct(Rc<StructDef>),
    /// `&S` or `*S`; `true`: what the function writes is copied back.
    Ptr(Rc<StructDef>, bool),
    /// A callback.
    Fn(Rc<FnTy>),
}

/// Parameter `n` (1-based) of a head: `spelling` is its type as written, `kind` what that is
/// (`Ok(None)`: not in 15.3's table; `Err`: why it can't be taken). `unsupported` keeps the first
/// type of the head that V2 can't take.
pub fn param(name: Option<String>, spelling: &str, n: usize, kind: Result<Option<Kind>, String>, unsupported: &mut Option<String>) -> Param {
    let mut p = Param { ty: CType::Ptr, non_null: true, char_buffer: false, name: name.map(Into::into), spelling: spelling.into(), c: CTy::Void, decl: None, slice: false };
    match kind {
        Ok(Some(Kind::Scalar(t))) => {
            p.ty = t;
            p.non_null = false;
            p.c = CTy::from_ctype(t);
        }
        Ok(Some(Kind::Text { mutable: false })) => {
            p.ty = CType::Str;
            p.c = CTy::from_ctype(CType::Str);
        }
        Ok(Some(Kind::Slice { item, mutable })) => {
            p.c = CTy::Ptr { to: Rc::new(item), konst: !mutable };
            p.slice = true;
        }
        Ok(Some(Kind::Struct(d))) => {
            p.ty = CType::Struct;
            p.c = CTy::Struct(d);
        }
        Ok(Some(Kind::Ptr(d, mutable))) => p.c = CTy::Ptr { to: Rc::new(CTy::Struct(d)), konst: !mutable },
        Ok(Some(Kind::Fn(f))) => p.c = CTy::Ptr { to: Rc::new(CTy::Func(f)), konst: false },
        other => {
            let why = other.err().unwrap_or_default();
            unsupported.get_or_insert_with(|| rich_why(&format!("parameter {n}"), spelling, &why));
        }
    }
    p
}

/// A head's result, as `param`: its `ret`, `ret_c` and `ret_slice` in a `Sig`; a string comes back
/// as a heap copy (`OwnedStr`). `whole` is its type as written, `value` that without Zig's `E!`.
pub fn result(whole: &str, value: &str, kind: Result<Option<Kind>, String>, unsupported: &mut Option<String>) -> (CType, CTy, bool) {
    let ret = match kind {
        Ok(Some(Kind::Void)) => CType::Void,
        Ok(Some(Kind::Scalar(t))) => t,
        Ok(Some(Kind::Text { .. })) => CType::OwnedStr,
        Ok(Some(Kind::Slice { item, .. })) => return (CType::Ptr, CTy::Ptr { to: Rc::new(item), konst: true }, true),
        Ok(Some(Kind::Struct(d))) => return (CType::Struct, CTy::Struct(d), false),
        other => {
            let (spelling, why) = other.err().map_or((whole, String::new()), |why| (value, why));
            unsupported.get_or_insert_with(|| rich_why("the result", spelling, &why));
            CType::Void
        }
    };
    (ret, CTy::from_ctype(ret), false)
}

/// Why a rich type can't be taken, for `parameter 1` or `the result`: `parameter 1 has type
/// Span: put #[repr(C)] above it`.
fn rich_why(what: &str, spelling: &str, why: &str) -> String {
    if why.is_empty() {
        format!("{what} has unsupported type {spelling}")
    } else if why.starts_with("type ") {
        format!("{what} has {why}")
    } else {
        format!("{what}: {why}")
    }
}

/// `v2.h` for C (15.4): the headers every unit has, the export macros, the host API, and one
/// function per inner `@import`, named by its local name (DOCS 11.6).
pub fn v2_h(imports: &[&str]) -> String {
    let wrappers: String = imports.iter().map(|n| format!("static inline const char* {n}(const char* args_json) {{ return v2_call(\"{n}\", args_json); }}\n")).collect();
    let base = r#"/* Generated by V2 for one compiled block (INTERNALS 15.4). */
#ifndef V2_H
#define V2_H
#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>
#include <stdio.h>
#ifndef __cplusplus
#include <stdbool.h>
#endif
#ifdef __cplusplus
#define V2_EXTERN_C extern "C"
#else
#define V2_EXTERN_C
#endif
#define V2_EXPORT __attribute__((visibility("default")))
typedef union v2_slot {
    int64_t i;
    uint64_t u;
    double d;
    const void* p;
} v2_slot;
typedef struct v2_host_api {
    uint64_t unit;
    const char* (*call)(uint64_t unit, const char* route, const char* args_json);
    const char* (*last_error)(void);
} v2_host_api;
static const v2_host_api* v2__api;
static inline const char* v2_call(const char* name, const char* args_json) {
    return v2__api ? v2__api->call(v2__api->unit, name, args_json) : NULL;
}
static inline const char* v2_last_error(void) {
    return v2__api ? v2__api->last_error() : "V2 host API not initialized";
}
"#;
    format!("{base}{wrappers}#endif\n")
}

/// C++'s headers and helpers before the shims (15.4): the error slot's text for what was thrown, and a
/// `std::string` result as a `malloc` copy (one holding a NUL byte is a ConvertError). After a struct whose `;` is missing at
/// the block's end, `namespace` makes the compiler say so, there; the headers' `extern` doesn't.
const CPP_HELPERS: &str = r#"namespace {}
#include <exception>
#include <typeinfo>
#include <cstdlib>
#include <cstring>
#if defined(__GNUC__) || defined(__clang__)
// <cxxabi.h>'s own declaration, without the header: it would also declare `namespace abi`,
// which a block may use as a name (15.2 reserves only v2_, V2_ and __v2).
namespace __cxxabiv1 {
extern "C" char* __cxa_demangle(const char* mangled, char* buffer, size_t* length, int* status);
}
#endif
static inline char* __v2_error(const char* type, const char* message) {
    size_t t = std::strlen(type), m = std::strlen(message);
    char* p = static_cast<char*>(std::malloc(t + m + 3));
    if (p) {
        std::memcpy(p, type, t);
        p[t] = '\n';
        p[t + 1] = '\n';
        std::memcpy(p + t + 2, message, m + 1);
    }
    return p;
}
static inline char* __v2_exception(const std::type_info& type, const char* message) {
#if defined(__GNUC__) || defined(__clang__)
    int status = 0;
    char* readable = __cxxabiv1::__cxa_demangle(type.name(), nullptr, nullptr, &status);
    char* slot = __v2_error(readable ? readable : type.name(), message);
    std::free(readable);
    return slot;
#else
    return __v2_error(type.name(), message);
#endif
}
// For the exception being caught. (A block that can throw a std::string has included its header.)
static inline char* __v2_caught() {
    try {
        throw;
    } catch (const std::exception& e) {
        return __v2_exception(typeid(e), e.what());
    } catch (const char* text) {
        if (text) return __v2_error("const char*", text);
#if defined(_GLIBCXX_STRING) || defined(_LIBCPP_STRING)
    } catch (const std::string& text) {
        return __v2_error("std::string", text.c_str());
#endif
    } catch (...) {
    }
    return __v2_error("unknown", "unknown C++ exception");
}
static inline char* __v2_owned(char* p, char**) {
    return p;
}
"#;

/// The type of a function's result (0) or of a parameter (from 1), only for a block that takes a callback: by its name
/// it might be another one (a type of the struct that the callback stands in, a function called as a struct is).
const CPP_PART: &str = "template <int K, class A, class... B> struct __v2_nth : __v2_nth<K - 1, B...> {};\ntemplate <class A, class... B> struct __v2_nth<0, A, B...> { typedef A type; };\ntemplate <int K, class R, class... A> typename __v2_nth<K, R, A...>::type* __v2_part(R (*)(A...));\ntemplate <int K, class R, class... A> typename __v2_nth<K, R, A...>::type* __v2_part(R (*)(A..., ...));\n";

/// The `std::string` half of C++'s helpers, only for a block whose exports take or return a
/// string (`<string>` alone costs a C++ build about 50 ms).
const CPP_STRING_HELPERS: &str = r#"#include <string>
static inline char* __v2_owned(const std::string& s, char** v2_err) {
    size_t nul = s.find('\0');
    if (nul != std::string::npos) {
        std::string m = "the returned string has a NUL byte at index " + std::to_string(nul);
        *v2_err = __v2_error("V2:ConvertError", m.c_str());
        return nullptr;
    }
    char* p = static_cast<char*>(std::malloc(s.size() + 1));
    if (p) {
        std::memcpy(p, s.c_str(), s.size() + 1);
    }
    return p;
}
"#;

/// The `std::vector` part, only for a block whose exports take or return one: made of a list's items, V2's copy of
/// them (`{data, length}`), written back into that, and given as two such words, whose items V2 frees.
const CPP_VECTOR_HELPERS: &str = r#"#include <new>
template <class V, class T = typename V::value_type> static inline V __v2_items(const void* p) {
    const T* d = *static_cast<const T* const*>(p);
    return V(d, d + static_cast<const size_t*>(p)[1]);
}
template <class V> static inline void __v2_back(const V& v, const void* p, const char* longer, char** v2_err) {
    if (v.size() != static_cast<const size_t*>(p)[1]) {
        *v2_err = __v2_error("V2:ConvertError", longer);
        return;
    }
    typedef typename V::value_type T;
    T* d = *static_cast<T* const*>(p);
    for (size_t i = 0; i < v.size(); i++) ::new ((void*)(d + i)) T(v[i]);
}
static inline void* __v2_room(size_t n, size_t size, const void* p) {
    void* d = n ? std::malloc(size) : nullptr;
    if (n && !d) throw std::bad_alloc();
    *static_cast<void**>(const_cast<void*>(p)) = d;
    static_cast<size_t*>(const_cast<void*>(p))[1] = n;
    return d;
}
template <class T> static inline void __v2_give(const std::vector<T>& v, const void* p, char**) {
    T* d = static_cast<T*>(__v2_room(v.size(), v.size() * sizeof(T), p));
    for (size_t i = 0; i < v.size(); i++) ::new ((void*)(d + i)) T(v[i]);
}
"#;

/// `__v2_give` for strings: the pointers and then the texts, in one block.
const CPP_STRINGS_GIVEN: &str = r#"static inline void __v2_give(const std::vector<std::string>& v, const void* p, char** v2_err) {
    size_t size = v.size() * sizeof(char*);
    for (const std::string& s : v) {
        if (s.find('\0') != std::string::npos) {
            *v2_err = __v2_error("V2:ConvertError", "a returned string has a NUL byte");
            return;
        }
        size += s.size() + 1;
    }
    char** d = static_cast<char**>(__v2_room(v.size(), size, p));
    char* at = reinterpret_cast<char*>(d + v.size());
    for (size_t i = 0; i < v.size(); i++) {
        d[i] = static_cast<char*>(std::memcpy(at, v[i].c_str(), v[i].size() + 1));
        at += v[i].size() + 1;
    }
}
"#;

/// Whether an export's type is a `std::vector`, and of strings.
fn vectors(sig: &Sig) -> impl Iterator<Item = &str> {
    sig.params.iter().filter(|p| p.slice).map(|p| &*p.spelling).chain(sig.ret_slice.then_some(&*sig.ret_spelling))
}

/// A C++ parameter `std::vector<T>&`, whose items go back into V2's copy.
fn written_back(p: &Param) -> bool {
    p.slice && matches!(p.c, CTy::Ptr { konst: false, .. })
}

/// The vector made of parameter `k`'s items.
fn items(p: &Param, k: usize) -> String {
    let v = vector_type(&p.spelling);
    format!("__v2_items<{v}{}>(v2_a[{k}].p)", if v.ends_with("string>") { ", const char*" } else { "" })
}

/// The shims' arguments: each from its `v2_slot` (15.4), as the lowered type; a rich one
/// (15.3) cast to its own type, spelled from its declaration: a pointer from the slot, a struct
/// from the memory it points at, a C++ reference to what it points at.
fn slot_args(sig: &Sig, cpp: bool) -> Vec<String> {
    sig.params
        .iter()
        .enumerate()
        .map(|(k, p)| match (p.ty, &p.decl) {
            _ if written_back(p) => format!("v2_{k}"),
            _ if p.slice => items(p, k),
            (CType::Ptr, Some(d)) if p.spelling.ends_with('&') && d.ends_with("* @") => format!("*({})(void*)v2_a[{k}].p", d.replace('@', "")),
            (CType::Ptr, Some(d)) => format!("({})(void*)v2_a[{k}].p", d.replace('@', "")),
            // (Moved in C++, where a struct may have no copies.)
            (CType::Struct, Some(d)) => format!("{}*({})(void*)v2_a[{k}].p", if cpp { format!("({})", d.replace('@', "&&")) } else { String::new() }, d.replace('@', "(*)")),
            // A number of a rich head as its own type: a C++ enum takes no int (15.4).
            (CType::Int { .. } | CType::F32 | CType::F64 | CType::Bool, Some(d)) => format!("({})({})", d.replace('@', ""), slot_value(p.ty, k)),
            _ => slot_value(p.ty, k),
        })
        .collect()
}

/// A parameter of 15.3's table from its slot, as the lowered type: the exact-width names, so a typedef of the body
/// never has to be visible to the generated code.
fn slot_value(ty: CType, k: usize) -> String {
    match ty {
        CType::Int { size, signed: true } => format!("(int{}_t)v2_a[{k}].i", size * 8),
        CType::Int { size, signed: false } => format!("(uint{}_t)v2_a[{k}].u", size * 8),
        CType::F64 => format!("v2_a[{k}].d"),
        CType::F32 => format!("(float)v2_a[{k}].d"),
        CType::Bool => format!("(v2_a[{k}].i != 0)"),
        // Str (OwnedStr is never a parameter of an export, 15.3).
        _ => format!("(const char*)v2_a[{k}].p"),
    }
}

/// The statement that stores the call's result in `*v2_r` (15.4); `owned` wraps an owned
/// string's call (C++'s `__v2_owned`).
fn store_result(sig: &Sig, call: &str, owned: &str) -> String {
    let cpp = !owned.is_empty();
    match sig.ret {
        // A struct into the buffer V2 put in the result slot; a pointer as it is (15.4).
        CType::Struct if cpp => format!("const auto& v2_res = {call};\n    std::memcpy((void*)v2_r->p, (const void*)&v2_res, sizeof v2_res);"),
        CType::Struct => format!("__typeof__({call}) v2_res = {call};\n    memcpy((void*)v2_r->p, &v2_res, sizeof v2_res);"),
        CType::Ptr if sig.ret_slice => format!("__v2_give({call}, v2_r->p, v2_err);"),
        CType::Ptr => format!("v2_r->p = (const void*)({call});"),
        CType::Void => format!("{call};"),
        CType::Int { signed: true, .. } => format!("v2_r->i = (int64_t){call};"),
        CType::Int { signed: false, .. } => format!("v2_r->u = (uint64_t){call};"),
        CType::F32 | CType::F64 => format!("v2_r->d = (double){call};"),
        CType::Bool if cpp => format!("v2_r->i = (bool)({call}) ? 1 : 0;"),
        CType::Bool => format!("v2_r->i = {call} ? 1 : 0;"),
        CType::OwnedStr if !owned.is_empty() => format!("v2_r->p = {owned}({call}, v2_err);"),
        _ => format!("v2_r->p = {call};"),
    }
}

/// The types V2 read in the text for an export, held against the compiler's own (16.8): a `packed` behind a macro,
/// another definition under an `#if` or in a header, and a flag such as `-fshort-enums` show only there. One line
/// each, which doesn't compile when they differ and ends with what V2 then does without (`Generated::unlike`): the
/// type's name, or the function (`f()`) where it has none of its own; and that function. `seen`: what is checked
/// already.
fn layouts(sig: &Sig, cpp: bool, seen: &mut HashSet<String>) -> String {
    let mut out = String::new();
    let whole = format!("{}()", sig.name);
    // Gives the type at `at` a name, so that the expressions stay short along a chain of structs; that name's.
    let mut check = |name: &str, key: String, holds: String, at: &str| {
        if !seen.insert(format!("{name} {key} {holds}")) {
            return None;
        }
        let n = seen.len();
        let it = format!("(*(__v2t{n}*)0)");
        let _ = writeln!(out, "typedef __typeof__{at} __v2t{n}; typedef char __v2c{n}[{} ? 1 : -1]; /* {name} for {}() */", holds.replace('@', &it), sig.name);
        Some(it)
    };
    // What V2 would do without for a type written so.
    let named = |spelling: &str| own_name(spelling).filter(|_| !spelling.contains(['(', '[', '<'])).unwrap_or_else(|| whole.clone());
    // The types to look at, each with that, what it is (as written, or its struct, `.` and the field) and an
    // expression of it: C++ knows a struct that stands in another one only by its field.
    let spelled = |t, s: &str| (!s.contains(['(', '[', '&'])).then(|| (t, named(s), s.to_string(), format!("(*({s}*)0)")));
    // Not a text (a `const char*` or C++'s string), nor a number of C's own by value: the shim converts it, whatever a
    // macro made of its name. But an int result that the compiler has wider would lose its upper bits.
    let checked = |t, spelling: &str| match t {
        CType::Str | CType::OwnedStr => false,
        CType::Int { .. } | CType::F32 | CType::F64 | CType::Bool => own_name(spelling).is_some(),
        _ => true,
    };
    let mut todo: Vec<(&CTy, String, String, String)> = Vec::new();
    for p in sig.params.iter().filter(|p| checked(p.ty, &p.spelling)) {
        todo.extend(p.decl.as_ref().map(|d| (&p.c, named(&p.spelling), d.replace('@', "").trim().to_string(), format!("(*({})0)", d.replace('@', "(*)")))));
    }
    if !sig.ret_slice {
        todo.extend(spelled(&sig.ret_c, &sig.ret_spelling).filter(|_| checked(sig.ret, &sig.ret_spelling)));
    } else if !vector_type(&sig.ret_spelling).ends_with("string>") {
        let v = vector_type(&sig.ret_spelling);
        todo.push((&sig.ret_c, whole.clone(), v.to_string(), format!("(*({v}::value_type**)0)")));
    }
    while let Some((t, name, what, at)) = todo.pop() {
        match t.get() {
            CTy::Func(f) => {
                let part = |k: usize| format!("(*__v2_part<{k}>{at})");
                let result = if cpp {
                    todo.extend(f.params.iter().enumerate().map(|(k, p)| (&p.c, named(&p.spelling), p.spelling.to_string(), part(k + 1))));
                    part(0)
                } else {
                    // In C the names mean the same everywhere, and a call of it (never made) has its result's type.
                    let params: Vec<_> = f.params.iter().map(|p| spelled(&p.c, &p.spelling)).collect();
                    let values: Vec<&str> = params.iter().map(|p| p.as_ref().map_or("0", |(.., at)| at)).collect();
                    let call = format!("({at}({}))", values.join(", "));
                    todo.extend(params.into_iter().flatten());
                    call
                };
                if f.ret != CTy::Void {
                    todo.push((&f.ret, whole.clone(), f.ret.spelling(), result));
                }
            }
            // (One without fields has no value that could be wrong; its size is 0 in C and 1 in C++.)
            CTy::Struct(d) if d.fields.is_empty() => {}
            CTy::Struct(d) => {
                let own = if d.name.contains('{') { name } else { d.name.to_string() };
                let mut holds = format!("sizeof@ == {}{}", d.size, if cpp { " && __is_trivially_copyable(__typeof__@)" } else { "" });
                for f in &d.fields {
                    let size = f.ty.size_align().map_or(0, |(size, _)| size);
                    let _ = write!(holds, " && __builtin_offsetof(__typeof__@, {0}) == {1} && sizeof(@.{0}) == {size}", f.name, f.offset);
                }
                // C++ can have two structs of one name, each in another struct.
                let key = if cpp { format!("{what} {own}") } else { own.clone() };
                if let Some(at) = check(&own, key, holds, &at) {
                    todo.extend(d.fields.iter().map(|f| (&f.ty, own.clone(), format!("{own}.{}", f.name), format!("({at}.{})", f.name))));
                }
            }
            t => {
                // (A pointer's size only where its type is a name: C writes the others with a `*`.)
                let size = t.size_align().filter(|_| !matches!(t, CTy::Ptr { .. }) || own_name(&what).as_deref() == Some(&*what));
                if let Some((size, _)) = size {
                    // (8: a float's class, for gcc and clang.)
                    let float = u8::from(matches!(t, CTy::F32 | CTy::F64));
                    check(&name, at.clone(), format!("sizeof@ == {size} && (__builtin_classify_type@ == 8) == {float}"), &at);
                }
                if let CTy::Ptr { to, .. } | CTy::Array(to, _) = t {
                    todo.push((to, name, what, format!("(*{at})")));
                }
            }
        }
    }
    out
}

/// The start of `v2_gen.h`, the generated tail of a C or C++ unit: its lines are `__v2_gen`'s, and the compiler gives no
/// warning about them, so a block's own `-Werror` never meets V2's code. (A file of its own: in the unit, `# 1 "__v2_gen" 3`
/// says the same, but gcc 11 warns about such a line under `-pedantic`, whatever a pragma says.)
const TAIL: &str = "#pragma GCC system_header\n#line 1 \"__v2_gen\"\n";

impl Generated {
    /// The type that line `n` of the generated tail checks (`layouts`), with the function that needs it.
    pub fn check(&self, n: u32) -> Option<(&str, &str)> {
        let line = self.extra.first()?.1.strip_prefix(TAIL)?.lines().nth((n as usize).checked_sub(1)?)?;
        line.strip_suffix(" */")?.rsplit_once("/* ")?.1.rsplit_once(" for ")
    }

    /// The types that the compiler has otherwise than V2 read them, from what it said: those of the checks that
    /// don't compile, when nothing else is wrong.
    pub fn unlike(&self, output: &str) -> Vec<(&str, &str)> {
        let errors = output.lines().filter_map(super::parse_gcc_line).filter(|(.., severity, _)| severity.ends_with("error"));
        errors.map(|(generated, n, ..)| self.check(n).filter(|_| generated)).collect::<Option<_>>().unwrap_or_default()
    }

    /// The export whose wrapper has the line.
    pub fn shim_at(&self, n: u32) -> Option<usize> {
        self.shim_lines.iter().find(|(lo, hi, _)| (*lo..=*hi).contains(&n)).map(|&(.., i)| i)
    }

    /// The exports whose wrappers don't compile, each with the compiler's reason: an error on a line of one, or in a
    /// header that one led to, which gcc says before that error (`__v2_gen:82:19:   required from here`) and clang after it.
    pub fn refused(&self, output: &str) -> Vec<(usize, String)> {
        let (mut found, mut led, mut error) = (Vec::new(), None, None);
        for line in output.lines() {
            let n = line.strip_prefix("__v2_gen:").and_then(|l| l.split(':').next()?.parse().ok());
            let wrapper = n.filter(|&n| self.check(n).is_none()).and_then(|n| self.shim_at(n));
            match (wrapper, line.split_once("error: ")) {
                (Some(i), Some((_, why))) => found.push((i, why.to_string())),
                (None, Some((at, why))) if !at.starts_with("__v2_") => match led.take() {
                    Some(i) => found.push((i, why.to_string())),
                    None => error = Some(why),
                },
                (Some(i), None) => match error.take() {
                    Some(why) => found.push((i, why.to_string())),
                    None => led = Some(i),
                },
                _ => {}
            }
        }
        found
    }
}

/// A C shim (15.4): one signature for every export, `void __v2x_f(const v2_slot* v2_a, v2_slot*
/// v2_r, char** v2_err)`, so V2 calls it without libffi; the arguments come out of their slots
/// as the lowered types, and the result goes into `*v2_r`.
fn c_shim(name: &str, sig: &Sig) -> String {
    // (`&`: an older C would take a name that another part of an `#if` has for a function to come.)
    let call = format!("(&{name})({})", slot_args(sig, false).join(", "));
    let store = store_result(sig, &call, "");
    format!("V2_EXTERN_C V2_EXPORT void __v2x_{name}(const v2_slot* v2_a, v2_slot* v2_r, char** v2_err) {{\n    (void)v2_a;\n    (void)v2_r;\n    (void)v2_err;\n    {store}\n}}\n")
}

/// A C++ shim (15.4): `c_shim`'s signature, the call inside `try`. A `std::string` parameter is
/// built from its `const char*` by C++'s own conversion, an owned result goes through
/// `__v2_owned` (a `char*` as it is, a `std::string` copied into a `malloc` buffer), so either
/// definition of an `#ifdef` pair (15.2) gets the right one; an exception becomes the error
/// slot's text, and `*v2_r` stays the zero V2 gave it. A `std::vector<T>&` is a local, whose items
/// go back into V2's copy after the call.
fn cpp_shim(name: &str, sig: &Sig) -> String {
    let call = format!("{name}({})", slot_args(sig, true).join(", "));
    let mut store = store_result(sig, &call, "__v2_owned");
    for (k, p) in sig.params.iter().enumerate().filter(|(_, p)| written_back(p)) {
        let which = crate::ffi::call::which_arg(sig, k);
        store = format!("auto v2_{k} = {};\n        {store}\n        __v2_back(v2_{k}, v2_a[{k}].p, \"{which}: after the call it has another number of items: return it instead\", v2_err);", items(p, k));
    }
    format!(
        "V2_EXTERN_C V2_EXPORT void __v2x_{name}(const v2_slot* v2_a, v2_slot* v2_r, char** v2_err) {{\n    (void)v2_a;\n    (void)v2_r;\n    try {{\n        {store}\n    }} catch (...) {{\n        *v2_err = __v2_caught();\n    }}\n}}\n"
    )
}

/// Library mode (15.4): `unit.c` with the body, one shim per export and the `__v2_*` functions; for C++ `unit.cpp`,
/// its headers and helpers first, and shims with `try`. `unlike`: the types that V2 does without (`layouts`), which
/// the library names for the runs that find it in the cache.
pub fn library(body: &str, exports: &[(&str, &Sig)], imports: &[&str], cpp: bool, unlike: &[String]) -> Generated {
    let mut gen = String::from(if cpp { CPP_HELPERS } else { "" });
    // An owned result or a C++ string parameter, on either side of an `#ifdef` pair (15.2).
    if cpp && exports.iter().any(|(_, s)| s.ret == CType::OwnedStr || s.ret_spelling.contains("std::string") || s.params.iter().any(|p| p.non_null && p.ty == CType::Str || p.spelling.contains("std::string"))) {
        gen.push_str(CPP_STRING_HELPERS);
    }
    let vectors: Vec<&str> = exports.iter().filter(|_| cpp).flat_map(|(_, s)| vectors(s)).collect();
    if !vectors.is_empty() {
        gen.push_str(CPP_VECTOR_HELPERS);
        gen.push_str(if vectors.iter().any(|v| v.contains("string>")) { CPP_STRINGS_GIVEN } else { "" });
        gen.push_str("V2_EXTERN_C V2_EXPORT void __v2_free_bytes(void* p, size_t, size_t) {\n    std::free(p);\n}\n");
    }
    let shim = if cpp { cpp_shim } else { c_shim };
    let mut seen = HashSet::new();
    let checks: Vec<String> = exports.iter().map(|(_, sig)| layouts(sig, cpp, &mut seen)).collect();
    if checks.iter().any(|c| c.contains("__v2_part<")) {
        gen.push_str(CPP_PART);
    }
    let shim_lines = append(&mut gen, exports.iter().zip(checks).enumerate().map(|(i, ((name, sig), checks))| (i, checks + &shim(name, sig))));
    if !unlike.is_empty() {
        let _ = writeln!(gen, "V2_EXTERN_C V2_EXPORT const char __v2_unlike[] = \"{}\";", unlike.join("\n").replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n"));
    }
    gen.push_str("V2_EXTERN_C V2_EXPORT void __v2_init(const v2_host_api* api) {\n    v2__api = api;\n}\n");
    gen.push_str("V2_EXTERN_C V2_EXPORT void __v2_free(char* p) {\n    free(p);\n}\n");
    // C++ also flushes std::cout, whose own buffer an unsynced stream (sync_with_stdio(false))
    // keeps apart from C's stdout (DOCS 4.6).
    // C++'s `std::cout` reports a failed write (a reader that went away) by its badbit, which
    // the host learns from the result; C's stdout is the C runtime's, which the host checks.
    // Only a block that included <iostream> (its guard: libstdc++, libc++, MSVC) can have used
    // std::cout; the header alone costs a build about 25 ms.
    let flush = if cpp {
        "    int failed = 0;\n#if defined(_GLIBCXX_IOSTREAM) || defined(_LIBCPP_IOSTREAM) || defined(_IOSTREAM_)\n    std::cout.flush();\n    failed = std::cout.bad() ? 1 : 0;\n    std::cout.clear(std::cout.rdstate() & ~std::ios::badbit);\n#endif\n    fflush(NULL);\n    return failed;\n"
    } else {
        "    fflush(NULL);\n    return 0;\n"
    };
    gen.push_str(&format!("V2_EXTERN_C V2_EXPORT int __v2_flush(void) {{\n{flush}}}\n"));
    let head = "#include \"v2.h\"\n#line 1 \"__v2_body\"\n";
    let tail = format!("{TAIL}{gen}");
    let header = v2_h(imports);
    // (An empty line first: a body's last one may end with a `\`.)
    let source = format!("{head}{body}\n\n#include \"v2_gen.h\"\n");
    let file = if cpp { "unit.cpp" } else { "unit.c" };
    Generated { prelude: format!("{header}\u{0}{head}\u{0}{tail}"), source, header: Some(header), extra: vec![("v2_gen.h".into(), tail)], shim_lines, import_lines: Vec::new(), file, body_line: 0, gen_line: 0 }
}

/// The top-level `#include` lines of a body without `main`, by 1-based line (15.5): read from
/// the tokens, so one in a comment, a string, a raw string (C++) or inside braces (an
/// initializer's X-macro) stays where it is.
fn include_lines(body: &str, cpp: bool) -> Vec<(u32, &str)> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    for t in crate::ffi::cdecl::tokenize_in(body, cpp) {
        match t.kind {
            crate::ffi::cdecl::CT::Punct('{') => depth += 1,
            crate::ffi::cdecl::CT::Punct('}') => depth = depth.saturating_sub(1),
            crate::ffi::cdecl::CT::Preproc if depth == 0 => {
                let text = &body[t.lo..t.hi];
                // A directive spanning lines (`\` continuations) isn't an `#include` V2 moves.
                if text[1..].trim_start().starts_with("include") && !text.contains('\n') {
                    out.push((body[..t.lo].matches('\n').count() as u32 + 1, text));
                }
            }
            _ => {}
        }
    }
    out
}

/// Program mode (15.5): a body with `main` as it is; one without, wrapped in a `main` with the
/// usual headers and its own `#include` lines kept at the top, each at its own line.
/// `file` is `unit.c` or `unit.cpp`: the language the compiler reads it as.
pub fn c_program(body: &str, has_main: bool, file: &'static str) -> Generated {
    let nl = if body.ends_with('\n') { "" } else { "\n" };
    if has_main {
        let head = "#line 1 \"__v2_body\"\n";
        return Generated { source: format!("{head}{body}{nl}"), header: None, extra: Vec::new(), prelude: head.to_string(), shim_lines: Vec::new(), import_lines: Vec::new(), file, body_line: 0, gen_line: 0 };
    }
    let includes = include_lines(body, file == "unit.cpp");
    let mut head = String::from("#include <stdio.h>\n#include <stdlib.h>\n#include <string.h>\n");
    for (line, text) in &includes {
        head.push_str(&format!("#line {line} \"__v2_body\"\n{}\n", text.trim_start()));
    }
    head.push_str("int main(void) {\n#line 1 \"__v2_body\"\n");
    let blanked: String = body.lines().enumerate().map(|(i, l)| if includes.iter().any(|(n, _)| *n == i as u32 + 1) { "\n".to_string() } else { format!("{l}\n") }).collect();
    let tail = "return 0;\n}\n";
    // The prelude leaves the include lines out: they are part of the body, which the key has.
    let prelude = format!("{}\u{0}{tail}", "#include <stdio.h>\n#include <stdlib.h>\n#include <string.h>\nint main(void) {\n#line 1 \"__v2_body\"\n");
    Generated { source: format!("{head}{blanked}{tail}"), header: None, extra: Vec::new(), prelude, shim_lines: Vec::new(), import_lines: Vec::new(), file, body_line: 0, gen_line: 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi::types::Param;

    fn sig(name: &str, ret: CType, params: &[CType]) -> Sig {
        Sig {
            name: name.into(),
            ret,
            ret_spelling: "".into(),
            params: params.iter().map(|&ty| Param { ty, spelling: "".into(), name: None, non_null: false, char_buffer: false, c: crate::ffi::types::CTy::from_ctype(ty), decl: None, slice: false }).collect(),
            ret_c: crate::ffi::types::CTy::from_ctype(ret),
            variadic: false,
            link: None,
            ret_slice: false,
        }
    }

    /// The lines of `__v2_gen`.
    fn own(g: &Generated) -> &str {
        g.extra[0].1.strip_prefix(TAIL).unwrap()
    }

    #[test]
    fn a_library_unit_holds_the_body_shims_and_tail() {
        let hyp = sig("hypot3", CType::F64, &[CType::F64, CType::F64, CType::F64]);
        let hello = sig("hello", CType::Void, &[]);
        let g = library("double hypot3(double x, double y, double z) { return 0; }", &[("hypot3", &hyp), ("hello", &hello)], &[], false, &[]);
        // (No `# 1 "…"`, which gcc 11 warns about under -pedantic.)
        assert_eq!(g.source, "#include \"v2.h\"\n#line 1 \"__v2_body\"\ndouble hypot3(double x, double y, double z) { return 0; }\n\n#include \"v2_gen.h\"\n");
        // One signature for every shim (15.4): the arguments come out of their slots as the
        // lowered types, the result goes into `*v2_r`.
        assert!(own(&g).starts_with("V2_EXTERN_C V2_EXPORT void __v2x_hypot3(const v2_slot* v2_a, v2_slot* v2_r, char** v2_err) {\n    (void)v2_a;\n    (void)v2_r;\n    (void)v2_err;\n    v2_r->d = (double)(&hypot3)(v2_a[0].d, v2_a[1].d, v2_a[2].d);\n}\n"), "{}", own(&g));
        assert!(own(&g).contains("V2_EXPORT void __v2x_hello(const v2_slot* v2_a, v2_slot* v2_r, char** v2_err) {\n    (void)v2_a;\n    (void)v2_r;\n    (void)v2_err;\n    (&hello)();\n}\n"));
        assert_eq!(g.shim_lines, [(1, 6, 0), (7, 12, 1)]);
        // Each type's way in and out.
        let int = |size, signed| CType::Int { size, signed };
        let mixed = sig("m", int(4, false), &[int(1, true), int(8, false), CType::F32, CType::Bool, CType::Str]);
        let unit = library("", &[("m", &mixed)], &[], false, &[]);
        assert!(own(&unit).contains("    v2_r->u = (uint64_t)(&m)((int8_t)v2_a[0].i, (uint64_t)v2_a[1].u, (float)v2_a[2].d, (v2_a[3].i != 0), (const char*)v2_a[4].p);\n"), "{}", own(&unit));
        assert!(v2_h(&[]).contains("typedef union v2_slot {\n    int64_t i;\n    uint64_t u;\n    double d;\n    const void* p;\n} v2_slot;\n"));
        assert!(!g.prelude.contains("hypot3(double x"), "the body isn't part of the prelude");
        // Position-independent: the same body gives the same prelude.
        assert_eq!(g.prelude, library("double hypot3(double a, double b, double c) { return 1; }", &[("hypot3", &hyp), ("hello", &hello)], &[], false, &[]).prelude);
    }

    #[test]
    fn a_cpp_unit_catches_exceptions_and_copies_strings() {
        let mut greet = sig("greet", CType::OwnedStr, &[CType::Str]);
        greet.ret_spelling = "std::string".into();
        greet.params[0].non_null = true;
        let raw = sig("raw", CType::OwnedStr, &[CType::Str]);
        let hello = sig("hello", CType::Void, &[]);
        let g = library("std::string greet(const std::string& n) { return n; }", &[("greet", &greet), ("raw", &raw), ("hello", &hello)], &[], true, &[]);
        assert_eq!(g.file, "unit.cpp");
        assert!(own(&g).contains("    try {\n        v2_r->p = __v2_owned(greet((const char*)v2_a[0].p), v2_err);\n    } catch (...) {\n        *v2_err = __v2_caught();\n    }\n}\n"), "{}", own(&g));
        // A char* result is the function's own malloc'd string: __v2_owned's char* overload.
        assert!(own(&g).contains("        v2_r->p = __v2_owned(raw((const char*)v2_a[0].p), v2_err);\n"));
        assert!(own(&g).contains("int __v2_flush(void) {\n    int failed = 0;\n#if defined(_GLIBCXX_IOSTREAM)"));
        assert!(own(&g).contains("#include <string>\n"), "a string export brings <string>");
        let plain = sig("plain", CType::Int { size: 4, signed: true }, &[CType::Int { size: 4, signed: true }]);
        assert!(!own(&library("int plain(int x) { return x; }", &[("plain", &plain)], &[], true, &[])).contains("<string>"), "no string export, no <string>");
        assert!(own(&g).contains("    try {\n        hello();\n    }"));
        // The shims' lines are counted after the helpers, in `__v2_gen`.
        let helpers = (CPP_HELPERS.lines().count() + CPP_STRING_HELPERS.lines().count()) as u32;
        assert_eq!(g.shim_lines[0].0, helpers + 1);
        // C's unit is unchanged by C++'s (its cache keys stay).
        assert!(!own(&library("int f(void) { return 0; }", &[], &[], false, &[])).contains("try"));
    }

    #[test]
    fn the_compiler_checks_the_types_v2_read() {
        let body = "typedef int word;\nstruct s { word n; double at[2]; };\nint f(const struct s* p, word* w) { }\nstruct s g(int (*c)(struct s* v)) { }\nint plain(int* xs, char* text) { }\nint again(int* xs) { }\n";
        let defs = super::super::c::definitions(body, crate::ffi::cdecl::Dialect::C, &[]);
        let sigs: Vec<(&str, &Sig)> = defs.iter().map(|d| (&*d.name, d.head.as_ref().unwrap())).collect();
        let g = library(body, &sigs, &[], false, &[]);
        let tail = own(&g);
        // One line each for a typedef, a struct, its fields and their items (once), and for a callback's result, whose
        // name V2 doesn't keep. C's own types count only where they are pointed at, and for each function: one compiler run
        // names them all.
        let checks: Vec<&str> = tail.lines().filter_map(|l| l.strip_prefix("typedef __typeof__")?.rsplit_once("/* ")?.1.strip_suffix(" */")).collect();
        assert_eq!(checks, ["word for f()", "struct s for f()", "struct s for f()", "struct s for f()", "struct s for f()", "g() for g()", "plain() for plain()", "plain() for plain()", "again() for again()"], "{tail}");
        assert!(tail.contains("sizeof(*(__v2t2*)0) == 24 && __builtin_offsetof(__typeof__(*(__v2t2*)0), n) == 0 && sizeof((*(__v2t2*)0).n) == 4 && __builtin_offsetof(__typeof__(*(__v2t2*)0), at) == 8 && sizeof((*(__v2t2*)0).at) == 16 ? 1 : -1]"), "{tail}");
        // What the compiler refused says which types those are, unless something else is wrong too.
        let line = |what: &str| tail.lines().position(|l| l.contains(what)).unwrap() + 1;
        let (word, s, wrap) = (line("/* word for"), line("/* struct s for"), line("__v2x_f"));
        let said = |n: usize, severity: &str| format!("__v2_gen:{n}:9: {severity}: size of array is negative\n");
        assert_eq!(g.unlike(&said(word, "error")), [("word", "f()")]);
        assert_eq!(g.unlike(&(said(wrap, "warning") + &said(s, "error") + &said(word, "error"))), [("struct s", "f()"), ("word", "f()")]);
        assert_eq!(g.unlike(&(said(word, "error") + &said(wrap, "error"))), []);
        assert_eq!(g.unlike(&(said(word, "error") + "__v2_body:1:1: error: expected ';'\n")), []);
        assert_eq!(g.unlike("ld: cannot find -lnosuch\n"), []);
        // And whose wrappers it refused, with the reason: on a line of theirs, or in a header, where gcc says before the
        // error what led there and clang after it.
        assert_eq!(g.refused(&(said(word, "error") + &said(wrap, "warning") + &said(wrap, "error"))), [(0, "size of array is negative".to_string())]);
        let (g_, plain) = (line("__v2x_g"), line("__v2x_plain"));
        let gcc = format!("/usr/a.h: In instantiation of 'x':\n__v2_gen:{g_}:19:   required from here\n   72 | y\n/usr/a.h:5:7: error: use of deleted function\n");
        let clang = format!("/usr/a.h:5:7: error: call to deleted constructor\n__v2_gen:{plain}:9: note: in instantiation of 'x' requested here\n");
        assert_eq!(g.refused(&(gcc.clone() + &clang)), [(1, "use of deleted function".to_string()), (2, "call to deleted constructor".to_string())]);
        assert_eq!(g.refused(&(clang + &gcc)), [(2, "call to deleted constructor".to_string()), (1, "use of deleted function".to_string())]);
        assert_eq!(g.refused("__v2_body:1:1: error: expected ';'\n/usr/a.h:5:7: error: no\n"), []);
        // C++ asks a callback for its types (`__v2_part`), only where there is one.
        let cpp = |head: &str| {
            let defs = super::super::c::definitions(&format!("struct s {{ int n; }};\n{head} {{ }}"), crate::ffi::cdecl::Dialect::Cpp, &[]);
            own(&library("", &[("f", defs[0].head.as_ref().unwrap())], &[], true, &[])).to_string()
        };
        assert!(cpp("int f(int (*c)(s* v))").contains("(*__v2_part<1>(*(*(int ( * (*) ) ( s * v ))0)))"), "{}", cpp("int f(int (*c)(s* v))"));
        assert!(!cpp("int f(s* v)").contains("__v2_part"));
    }

    #[test]
    fn a_program_without_main_is_wrapped() {
        let g = c_program("#include <math.h>\nprintf(\"%d\", 6 * 7);\n", false, "unit.c");
        assert_eq!(g.source, "#include <stdio.h>\n#include <stdlib.h>\n#include <string.h>\n#line 1 \"__v2_body\"\n#include <math.h>\nint main(void) {\n#line 1 \"__v2_body\"\n\nprintf(\"%d\", 6 * 7);\nreturn 0;\n}\n");
        let g = c_program("int main(void) { return 3; }", true, "unit.c");
        assert_eq!(g.source, "#line 1 \"__v2_body\"\nint main(void) { return 3; }\n");
    }
}
