//! The C declaration parser (INTERNALS 16.3).
//!
//! Reads `extern` bodies (a list of prototypes) at parse time, and single definition heads (`;`
//! optional). Errors carry byte offsets into the text; the caller turns them into `SyntaxError`
//! spans. The C++ dialect, for `@cpp` definition heads (15.3), adds `std::string`,
//! `const std::string&`, `[[…]]`, `noexcept` and `extern "C"`. Definition heads of compiled
//! blocks arrive with roadmap 2.3 (C) and 2.4 (C++).

use std::collections::HashMap;
use std::rc::Rc;

use super::types::{CTy, CType, FnTy, Later, Param, Sig, StructDef, CHAR_SIGNED, LONG_SIZE, PTR_SIZE};

/// A declaration V2 can't read, at bytes `lo..hi` of the text, with an optional note.
#[derive(Debug, PartialEq)]
pub struct CdeclError {
    pub message: String,
    pub lo: usize,
    pub hi: usize,
    pub note: Option<(String, usize, usize)>,
}

impl CdeclError {
    fn new(message: impl Into<String>, lo: usize, hi: usize) -> CdeclError {
        CdeclError { message: message.into(), lo, hi, note: None }
    }
}

/// C, or C with the additions of 16.3's C++ dialect.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dialect {
    C,
    Cpp,
}

/// A function of an `extern` body, with the bytes of its name.
pub type Located = (Sig, usize, usize);

/// A declarator's name with its bytes, if it has one, and its type.
type Declared = (Option<(Rc<str>, usize, usize)>, CTy);

/// An `extern` body read at parse time (16.1, 16.3): its functions with the byte range of each
/// name, or, when it has preprocessor lines (`#include`, 16.11), those lines alone: the body is
/// read when the statement first runs, after the headers.
#[derive(Debug, Default)]
pub struct ExternBody {
    pub sigs: Vec<(Sig, usize, usize)>,
    pub preproc: Vec<String>,
}

/// Every declaration of an `extern` body: prototypes (each ends with `;`), struct, union and enum
/// definitions, typedefs (16.3).
pub fn parse_extern(text: &str) -> Result<ExternBody, CdeclError> {
    let toks = tokenize(text);
    let preproc: Vec<String> = toks.iter().filter(|t| t.kind == CT::Preproc).map(|t| text[t.lo..t.hi].to_string()).collect();
    if !preproc.is_empty() {
        return Ok(ExternBody { sigs: Vec::new(), preproc });
    }
    let mut p = P::with_mode(text, Mode::Extern, Tables::default());
    Ok(ExternBody { sigs: p.extern_items()?, preproc })
}

/// A body with `#include` lines, read once the headers are (16.11): the headers' functions (what
/// V2 can't read is skipped, a name declared again keeps its first declaration), then the body's
/// own declarations, read as `parse_extern` reads them with the headers' types known.
pub fn parse_with_header(header: &str, body: &str) -> Result<(Vec<Sig>, Vec<Located>), CdeclError> {
    let mut h = P::with_mode(header, Mode::Header, Tables::default());
    let found = h.header_items();
    let mut b = P::with_mode(body, Mode::Extern, std::mem::take(&mut h.tables));
    let mut own = b.extern_items()?;
    // A function the header gave a symbol (`__asm__`) keeps it when the body declares it again.
    for (sig, ..) in own.iter_mut().filter(|(s, ..)| s.link.is_none()) {
        sig.link = found.iter().find(|h| h.name == sig.name).and_then(|h| h.link.clone());
    }
    Ok((found, own))
}

/// A compiled C/C++ definition head with 16.8's types (15.3): read as an `extern` declaration,
/// with the typedefs, structs and enums of `before` (the body above it, read in header mode).
/// Each parameter keeps its declaration as written with `@` for its name (`Param.decl`).
pub fn parse_rich_head(before: &str, head: &str, dialect: Dialect) -> Result<Sig, String> {
    let cpp = dialect == Dialect::Cpp;
    let mut h = P::with_mode_in(before, Mode::Header, Tables::default(), cpp);
    h.cpp = cpp;
    h.header_items();
    let mut p = P::with_mode_in(head, Mode::Extern, std::mem::take(&mut h.tables), cpp);
    p.cpp = cpp;
    p.decls = true;
    p.rich_head().map_err(|e| e.message)
}

/// Whether `name` is one of V2's own typedef names (`LONG`, `size_t`, 16.3).
pub fn builtin_typedef(name: &str) -> bool {
    typedef(name).is_some()
}

/// The typedef names `before` (a body above a head) defines (15.3): its own `typedef long LONG;`
/// is C's, not V2's.
pub fn typedef_names(before: &str, dialect: Dialect) -> Vec<Rc<str>> {
    let mut h = P::with_mode_in(before, Mode::Header, Tables::default(), dialect == Dialect::Cpp);
    h.cpp = dialect == Dialect::Cpp;
    h.header_items();
    h.tables.typedefs.into_keys().collect()
}

/// One definition head or prototype (`;` optional), for compiled C/C++ functions (15.3).
pub fn parse_definition_head(text: &str, dialect: Dialect) -> Result<Sig, CdeclError> {
    let mut p = P::new(text, dialect)?;
    if p.at_end() {
        return Err(p.err_here("expected a C prototype, like \"int add(int a, int b)\""));
    }
    let (sig, _, _) = p.proto()?;
    if matches!(p.peek(), Some(CT::Punct(','))) {
        return Err(p.err_here("declare one function per declaration"));
    }
    if matches!(p.peek(), Some(CT::Punct(';'))) {
        p.pos += 1;
    }
    if !p.at_end() {
        p.check_unreadable(p.pos)?;
        return Err(p.err_here("expected the end of the prototype"));
    }
    Ok(sig)
}

// ---------------------------------------------------------------------------------------------
// Tokens

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum CT<'a> {
    Ident(&'a str),
    Int,
    Punct(char),
    Ellipsis,
    ColonColon,
    Literal,
    Preproc,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Tok<'a> {
    pub kind: CT<'a>,
    pub lo: usize,
    pub hi: usize,
}

/// Comments dropped; a preprocessor line, with its `\` continuations, is one token (15.3).
pub(crate) fn tokenize(src: &str) -> Vec<Tok<'_>> {
    tokenize_in(src, false)
}

/// `tokenize`, with C++'s raw strings when `cpp` (3.8: `R"d(…)d"`, its prefixes `u8R`, `uR`,
/// `UR` and `LR`, a delimiter of at most 16 characters), so a brace or quote inside one is text.
pub(crate) fn tokenize_in(src: &str, cpp: bool) -> Vec<Tok<'_>> {
    let b = src.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0;
    let mut line_start = true;
    while i < b.len() {
        let c = b[i];
        if c == b'\n' {
            line_start = true;
            i += 1;
            continue;
        }
        if c == b' ' || c == b'\t' || c == b'\r' {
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
            i = src[i + 2..].find("*/").map(|k| i + 2 + k + 2).unwrap_or(b.len());
            continue;
        }
        let lo = i;
        if c == b'#' && line_start {
            // A `\` at a line's end continues the directive on the next line.
            while i < b.len() && (b[i] != b'\n' || src[lo..i].trim_end_matches('\r').ends_with('\\')) {
                i += 1;
            }
            toks.push(Tok { kind: CT::Preproc, lo, hi: i });
            continue;
        }
        line_start = false;
        if c == b'_' || c.is_ascii_alphabetic() {
            while i < b.len() && (b[i] == b'_' || b[i].is_ascii_alphanumeric()) {
                i += 1;
            }
            if cpp && matches!(&src[lo..i], "R" | "u8R" | "uR" | "UR" | "LR") && b.get(i) == Some(&b'"') {
                if let Some(end) = raw_string_end(src, i + 1) {
                    i = end;
                    toks.push(Tok { kind: CT::Literal, lo, hi: i });
                    continue;
                }
            }
            toks.push(Tok { kind: CT::Ident(&src[lo..i]), lo, hi: i });
        } else if c.is_ascii_digit() {
            // A `'` between a number's characters is a digit separator (`1'000'000`, 3.8).
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.' || (b[i] == b'\'' && b.get(i + 1).is_some_and(u8::is_ascii_alphanumeric))) {
                i += 1;
            }
            toks.push(Tok { kind: CT::Int, lo, hi: i });
        } else if src[i..].starts_with("...") {
            i += 3;
            toks.push(Tok { kind: CT::Ellipsis, lo, hi: i });
        } else if src[i..].starts_with("::") {
            i += 2;
            toks.push(Tok { kind: CT::ColonColon, lo, hi: i });
        } else if c == b'"' || c == b'\'' {
            i += 1;
            while i < b.len() && b[i] != c && b[i] != b'\n' {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 1).min(b.len());
            toks.push(Tok { kind: CT::Literal, lo, hi: i });
        } else {
            let ch = src[i..].chars().next().unwrap_or(' ');
            i += ch.len_utf8();
            toks.push(Tok { kind: CT::Punct(ch), lo, hi: i });
        }
    }
    toks
}

/// The end of a C++ raw string whose delimiter starts at `start` (just past `R"`): after `)`,
/// the delimiter and `"`; `None` when the delimiter is not one (no `(` within 16 characters, or
/// a space, `\` or `)` in it), so the text is read as usual.
fn raw_string_end(src: &str, start: usize) -> Option<usize> {
    let open = src[start..].bytes().take(17).position(|c| c == b'(')?;
    let delim = &src[start..start + open];
    if delim.bytes().any(|c| matches!(c, b' ' | b'\\' | b')' | b'\t' | b'\n')) {
        return None;
    }
    let close = format!("){delim}\"");
    let body = start + open + 1;
    Some(src[body..].find(&close).map_or(src.len(), |k| body + k + close.len()))
}

// ---------------------------------------------------------------------------------------------
// Types

/// The base type before pointers.
#[derive(Clone, Debug)]
enum Base {
    Void,
    Bool,
    Int { size: u8, signed: bool, plain_char: bool },
    F32,
    F64,
    /// A typedef that is itself a pointer (`HANDLE`, `LPSTR`) or `const char*` (`LPCSTR`).
    PtrTypedef(CType),
    /// An unknown identifier: valid only before `*`.
    Opaque(String),
    Struct,
    Enum,
    /// C++ `std::string` (`&` in `Specs::reference`).
    CppString,
    Unsupported(String),
    /// `extern` and headers (16.8): a typedef's type, or a struct defined here.
    Named(CTy),
    /// `extern` and headers: `struct tm` or `union u` without fields here: its definition if one
    /// was read, else opaque.
    Tag(&'static str, Rc<str>),
}

/// How a text is read (16.3): a compiled block's definition head, an `extern` body, or the
/// output of the C preprocessor for `#include` (16.11), where what V2 can't read is skipped.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Head,
    Extern,
    Header,
}

/// The typedefs and struct definitions read so far (16.8), and what comes with them.
#[derive(Default)]
struct Tables {
    /// Each typedef's type, and whether it is `const` (`typedef const double cdouble;`).
    typedefs: HashMap<Rc<str>, (CTy, bool)>,
    structs: HashMap<Rc<str>, Rc<StructDef>>,
    /// The struct tags used before their definition (16.8).
    later: HashMap<Rc<str>, Rc<Later>>,
    /// Each enum's integer type; `None` for one whose values V2 couldn't work out.
    enums: HashMap<Rc<str>, Option<CTy>>,
    /// The enumerators read so far, for the values of later ones.
    enumerators: HashMap<Rc<str>, i128>,
    /// Typedef names and tags (`struct rec`) defined twice, differently (under `#if` and
    /// `#else`): V2 can't tell which one C builds (15.3).
    several: std::collections::HashSet<Rc<str>>,
    /// Tags whose definition was refused, with why (a header skips it): a use by value says so.
    refused: HashMap<Rc<str>, String>,
}

impl Tables {
    /// `name`'s second definition, as `old` and `new`: different, it has several (15.3).
    fn again<T: PartialEq>(&mut self, name: &str, old: Option<&T>, new: &T) {
        if old.is_some_and(|o| o != new) {
            self.several.insert(name.into());
        }
    }
}

/// The message for a type defined twice, differently (15.3).
fn several(name: &str) -> String {
    format!("{name} has several definitions (under #if and #else), so V2 can't tell which one C builds: define it once")
}

/// A struct named before its fields, whose fields are read by now: the struct (16.8).
fn settle(t: CTy) -> CTy {
    match &t {
        CTy::Later(l) => l.def.get().cloned().unwrap_or(t),
        _ => t,
    }
}

/// A layout `#pragma pack` sets, from the token it comes before: `Some(n)` packs to `n` bytes.
type Pack = (usize, Option<usize>);

fn typedef(name: &str) -> Option<Base> {
    let int = |size: u8, signed: bool| Some(Base::Int { size, signed, plain_char: false });
    match name {
        "int8_t" => int(1, true),
        "uint8_t" => int(1, false),
        "int16_t" => int(2, true),
        "uint16_t" => int(2, false),
        "int32_t" => int(4, true),
        "uint32_t" => int(4, false),
        "int64_t" => int(8, true),
        "uint64_t" => int(8, false),
        "size_t" | "uintptr_t" => int(PTR_SIZE, false),
        "ssize_t" | "intptr_t" | "ptrdiff_t" => int(PTR_SIZE, true),
        "BOOL" | "INT" | "LONG" | "HRESULT" => int(4, true),
        "DWORD" | "UINT" | "ULONG" => int(4, false),
        "BYTE" | "UCHAR" => int(1, false),
        "CHAR" => Some(Base::Int { size: 1, signed: CHAR_SIGNED, plain_char: true }),
        "WORD" | "USHORT" => int(2, false),
        "SHORT" => int(2, true),
        "LONGLONG" => int(8, true),
        "ULONGLONG" | "DWORD64" => int(8, false),
        "SIZE_T" | "WPARAM" | "UINT_PTR" | "ULONG_PTR" | "DWORD_PTR" => int(PTR_SIZE, false),
        "LPARAM" | "LRESULT" | "INT_PTR" | "LONG_PTR" => int(PTR_SIZE, true),
        "HANDLE" | "HWND" | "HMODULE" | "HINSTANCE" | "LPVOID" | "LPCVOID" | "LPWSTR" | "LPCWSTR" | "LPSTR" => {
            Some(Base::PtrTypedef(CType::Ptr))
        }
        "LPCSTR" => Some(Base::PtrTypedef(CType::Str)),
        _ => None,
    }
}

const QUALS: &[&str] = &["const", "volatile", "restrict", "__restrict", "__restrict__"];
const CALLCONV: &[&str] = &["__cdecl", "_cdecl", "__stdcall", "_stdcall", "__fastcall", "_fastcall", "WINAPI", "WINAPIV", "APIENTRY", "CALLBACK"];
const IGNORED: &[&str] = &[
    "extern", "static", "inline", "__inline", "__inline__", "__extension__", "WINBASEAPI", "WINUSERAPI", "_Noreturn", "__noreturn__",
    "_Nullable", "_Nonnull", "_Null_unspecified", "__nullable", "__nonnull",
];
pub(crate) const INT_WORDS: &[&str] = &["signed", "unsigned", "char", "short", "int", "long"];
/// C keywords that are not type words: never a function name.
pub(crate) const C_KEYWORDS: &[&str] = &[
    "auto", "break", "case", "continue", "default", "do", "else", "for", "goto", "if", "register", "return", "sizeof",
    "switch", "typedef", "while", "_Alignas", "_Alignof", "_Atomic", "_Generic", "_Noreturn", "_Static_assert",
    "_Thread_local",
];
/// C++17's keywords beyond C's (also never a function's name, 15.3).
pub(crate) const CPP_KEYWORDS: &[&str] = &[
    "alignas", "alignof", "and", "and_eq", "asm", "bitand", "bitor", "bool", "catch", "char16_t", "char32_t",
    "char8_t", "class", "compl", "concept", "consteval", "constexpr", "constinit", "const_cast", "co_await",
    "co_return", "co_yield", "decltype", "delete", "dynamic_cast", "explicit", "export", "false", "friend",
    "mutable", "namespace", "new", "noexcept", "not", "not_eq", "nullptr", "operator", "or", "or_eq", "private",
    "protected", "public", "reinterpret_cast", "requires", "static_assert", "static_cast", "template", "this",
    "thread_local", "throw", "true", "try", "typeid", "typename", "using", "virtual", "wchar_t", "xor", "xor_eq",
];
const UNSUPPORTED: &[&str] = &["wchar_t", "char16_t", "char32_t", "__int128", "_Complex"];

struct P<'a> {
    src: &'a str,
    toks: Vec<Tok<'a>>,
    pos: usize,
    cpp: bool,
    mode: Mode,
    tables: Tables,
    /// The `#pragma pack` lines, in order (16.8).
    packs: Vec<Pack>,
    /// Reading a typedef: V2's own typedef names are names it can give.
    naming: bool,
    /// A compiled head's parameters keep their declarations (`Param.decl`).
    decls: bool,
}

/// Specifiers read before a declarator: the base type, whether `const` appeared, the type's
/// spelling without ignored words, and the bytes of the base type's own tokens (for errors).
struct Specs {
    base: Base,
    is_const: bool,
    spelling: String,
    lo: usize,
    hi: usize,
}

/// A word that is part of a type, so never a K&R parameter name.
fn type_word(w: &str) -> bool {
    keyword_type(w) || typedef(w).is_some()
}

/// A C keyword that is part of a type. A typedef can name V2's own typedef names (`LONG`,
/// `size_t`) again: a header's `typedef long LONG;` is C's (16.8).
fn keyword_type(w: &str) -> bool {
    INT_WORDS.contains(&w) || QUALS.contains(&w) || UNSUPPORTED.contains(&w) || matches!(w, "void" | "bool" | "_Bool" | "float" | "double" | "struct" | "union" | "enum")
}

impl<'a> P<'a> {
    fn new(src: &'a str, dialect: Dialect) -> Result<P<'a>, CdeclError> {
        Ok(P { src, toks: tokenize(src), pos: 0, cpp: dialect == Dialect::Cpp, mode: Mode::Head, tables: Tables::default(), packs: Vec::new(), naming: false, decls: false })
    }

    /// An `extern` body or a header: preprocessor lines (a header's line markers) dropped, but
    /// what `#pragma pack` lines set kept.
    fn with_mode(src: &'a str, mode: Mode, tables: Tables) -> P<'a> {
        P::with_mode_in(src, mode, tables, false)
    }

    /// `with_mode`, the text tokenized as C++ (raw strings) when `cpp`.
    fn with_mode_in(src: &'a str, mode: Mode, tables: Tables, cpp: bool) -> P<'a> {
        let mut toks = Vec::new();
        let mut packs = Vec::new();
        let (mut now, mut saved): (Option<usize>, Vec<Option<usize>>) = (None, Vec::new());
        for t in tokenize_in(src, cpp) {
            if t.kind != CT::Preproc {
                toks.push(t);
                continue;
            }
            let Some(args) = pragma_pack(&src[t.lo..t.hi]) else { continue };
            let number = args.iter().find_map(|a| int_literal(a));
            if args.iter().any(|a| a == "push") {
                saved.push(now);
            } else if args.iter().any(|a| a == "pop") {
                now = saved.pop().flatten();
            } else if args.is_empty() {
                now = None;
            }
            if number.is_some() {
                now = number;
            }
            packs.push((toks.len(), now));
        }
        P { src, toks, pos: 0, cpp: false, mode, tables, packs, naming: false, decls: false }
    }

    /// A compiled definition head (15.3): `specs declarator` and nothing after but attributes and
    /// C++'s `noexcept`; C++'s `std::string` as 15.3's table has it.
    fn rich_head(&mut self) -> Result<Sig, CdeclError> {
        if matches!(self.peek(), Some(CT::Ident("template"))) {
            return Err(self.err_here("its signature cannot be read"));
        }
        let specs = self.specs()?;
        let base = self.base_cty(&specs);
        let (name, ty) = self.declarator(base.clone(), specs.is_const)?;
        let Some((name, lo, hi)) = name else { return Err(CdeclError::new("its signature cannot be read", specs.lo, specs.hi)) };
        self.after_declarator()?;
        if self.cpp {
            self.cpp_trailer()?;
        }
        let CTy::Func(f) = ty else { return Err(CdeclError::new("its signature cannot be read", lo, hi)) };
        if !self.at_end() {
            return Err(self.err_here("its signature cannot be read"));
        }
        if f.variadic {
            return Err(CdeclError::new("it takes ...", lo, hi));
        }
        let string = self.cpp && matches!(specs.base, Base::CppString) && f.ret == base;
        let (ret, ret_c) = if string {
            (CType::OwnedStr, CTy::Ptr { to: Rc::new(CTy::Int { size: 1, signed: CHAR_SIGNED, plain_char: true }), konst: false })
        } else {
            (value_type(&f.ret, true).map_err(|m| CdeclError::new(format!("the result: {}", self.refused_why(&f.ret, m)), specs.lo, specs.hi))?, settle(f.ret.clone()))
        };
        for (i, p) in f.params.iter().enumerate() {
            if matches!(p.ty, CType::Ptr | CType::Struct) && p.decl.is_none() {
                return Err(CdeclError::new(format!("name parameter {} to export it", i + 1), lo, hi));
            }
        }
        Ok(Sig { name, ret, ret_spelling: spell(&specs, &base, &f.ret).into(), params: f.params.clone(), ret_c, variadic: false, link: None, ret_slice: false })
    }

    /// A parameter's declaration from token `start` to `end` as written, `@` for its name (or
    /// after an unnamed `specs *…`), without `register` and attributes; an array parameter
    /// `T x[N]` as the pointer it is, `T *@`. `None`: unnamed, and more than `specs *…`.
    fn decl_text(&self, start: usize, end: usize, name: Option<usize>) -> Option<Rc<str>> {
        let mut out: Vec<&str> = Vec::new();
        let mut k = start;
        let mut named = false;
        while k < end {
            let t = self.toks[k];
            match t.kind {
                CT::Ident("register") => {}
                CT::Ident("__attribute__" | "__attribute" | "__declspec") => {
                    k = self.after_group(k + 1).unwrap_or(end);
                    continue;
                }
                CT::Punct('[') if matches!(self.kind_at(k + 1), Some(CT::Punct('['))) => {
                    let mut depth = 0;
                    while k < end {
                        match self.toks[k].kind {
                            CT::Punct('[') => depth += 1,
                            CT::Punct(']') => {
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
                _ if Some(t.lo) == name => {
                    named = true;
                    match self.kind_at(k + 1).filter(|_| k + 1 < end) {
                        // `T x[N]` decays to `T (*x)`, `T x[][2]` to `T (*x)[2]`.
                        Some(CT::Punct('[')) => {
                            out.push("( * @ )");
                            k += 1;
                            while k < end && self.toks[k].kind != CT::Punct(']') {
                                k += 1;
                            }
                        }
                        // A function parameter is a pointer to one: `int f(int)`.
                        Some(CT::Punct('(')) => out.push("( * @ )"),
                        _ => out.push("@"),
                    }
                }
                _ => out.push(&self.src[t.lo..t.hi]),
            }
            k += 1;
        }
        if !named {
            if out.iter().any(|w| *w == "(" || *w == "[") {
                return None;
            }
            out.push("@");
        }
        Some(out.join(" ").into())
    }

    /// The `#pragma pack` in force at token `i`.
    fn pack_at(&self, i: usize) -> Option<usize> {
        self.packs.iter().take_while(|(at, _)| *at <= i).last().and_then(|(_, n)| *n)
    }

    /// `__attribute__((…))` or `__declspec(…)` with the cursor past its word: skipped, unless it
    /// changes how a type is laid out (`packed`, `aligned`, `mode`, `vector_size`), which
    /// `extern` can't follow (16.8).
    fn attribute(&mut self) -> Result<(), CdeclError> {
        let word = self.pos.saturating_sub(1);
        let start = self.pos;
        self.skip_parens()?;
        for t in &self.toks[start..self.pos] {
            let CT::Ident(w) = t.kind else { continue };
            let bare = w.trim_start_matches("__").trim_end_matches("__");
            if matches!(bare, "packed" | "aligned" | "align" | "mode" | "vector_size") {
                let (lo, hi) = (self.toks[word].lo, self.toks[self.pos - 1].hi);
                return Err(CdeclError::new(format!("'{bare}' changes how the type is laid out, which V2 can't follow: pass a pointer to it, or wrap the function in a @c block"), lo, hi));
            }
        }
        Ok(())
    }

    fn at_end(&self) -> bool {
        self.pos >= self.toks.len()
    }

    fn peek(&self) -> Option<CT<'a>> {
        self.toks.get(self.pos).map(|t| t.kind)
    }

    fn peek_at(&self, n: usize) -> Option<CT<'a>> {
        self.toks.get(self.pos + n).map(|t| t.kind)
    }

    fn err_here(&self, message: &str) -> CdeclError {
        match self.toks.get(self.pos) {
            Some(t) => CdeclError::new(message, t.lo, t.hi),
            None => CdeclError::new(message, self.src.len(), self.src.len()),
        }
    }

    fn err_tok(&self, i: usize, message: impl Into<String>) -> CdeclError {
        let t = self.toks[i];
        CdeclError::new(message, t.lo, t.hi)
    }

    fn kind_at(&self, i: usize) -> Option<CT<'a>> {
        self.toks.get(i).map(|t| t.kind)
    }

    /// Reject constructs that can never be read, wherever they appear.
    fn check_unreadable(&self, i: usize) -> Result<(), CdeclError> {
        if self.mode != Mode::Head {
            return match self.toks[i].kind {
                CT::Ident("typedef") | CT::Punct('{') | CT::Punct('&') | CT::ColonColon | CT::Preproc => Err(self.err_tok(i, "cannot read this declaration")),
                _ => Ok(()),
            };
        }
        match self.toks[i].kind {
            CT::Preproc => Err(self.err_tok(i, "#include/#define are not supported in extern — copy the prototypes")),
            CT::Ident("typedef") => Err(self.err_tok(i, "typedef is not supported in extern — use the underlying type")),
            CT::Punct('{') => Err(self.err_tok(i, "structs are not supported in extern — wrap the function in a @c block")),
            CT::Punct('&') | CT::ColonColon => Err(self.err_tok(i, "cannot read this declaration")),
            _ => Ok(()),
        }
    }

    /// At a `(` where a name belongs: `(*f)(…)` and `(WINAPI *f)(…)` are function pointers.
    fn paren_declarator(&self) -> CdeclError {
        let mut k = self.pos + 1;
        while matches!(self.kind_at(k), Some(CT::Ident(w)) if CALLCONV.contains(&w)) {
            k += 1;
        }
        if matches!(self.kind_at(k), Some(CT::Punct('*'))) {
            self.err_here("function pointers (callbacks) are not supported")
        } else {
            self.err_here("cannot read this declaration")
        }
    }

    /// After `__declspec` / `__attribute__` at `k`: the index past its parenthesized group.
    fn after_group(&self, k: usize) -> Option<usize> {
        if !matches!(self.kind_at(k), Some(CT::Punct('('))) {
            return None;
        }
        let mut depth = 0;
        for (i, t) in self.toks.iter().enumerate().skip(k) {
            match t.kind {
                CT::Punct('(') => depth += 1,
                CT::Punct(')') => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i + 1);
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// Whether `*` comes next, past qualifiers, ignored words and attribute groups: an unknown
    /// name is a valid pointee only there (16.3).
    fn star_follows(&self, mut k: usize) -> bool {
        loop {
            match self.kind_at(k) {
                Some(CT::Ident("__declspec" | "__attribute__")) => match self.after_group(k + 1) {
                    Some(next) => k = next,
                    None => return false,
                },
                Some(CT::Ident(w)) if QUALS.contains(&w) || IGNORED.contains(&w) || CALLCONV.contains(&w) => k += 1,
                Some(CT::Punct('*')) => return true,
                _ => return false,
            }
        }
    }

    /// Whether `&` comes next, past qualifiers.
    fn amp_follows(&self, mut k: usize) -> bool {
        while matches!(self.kind_at(k), Some(CT::Ident(w)) if QUALS.contains(&w)) {
            k += 1;
        }
        matches!(self.kind_at(k), Some(CT::Punct('&')))
    }

    /// C++ `[[…]]` at the cursor: skip it.
    fn skip_attribute(&mut self) -> Result<(), CdeclError> {
        let start = self.pos;
        let mut depth = 0;
        while let Some(k) = self.peek() {
            self.pos += 1;
            match k {
                CT::Punct('[') => depth += 1,
                CT::Punct(']') => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        Err(self.err_tok(start, "cannot read this declaration"))
    }

    /// C++ after the parameter list: `noexcept`, `noexcept(…)` and `[[…]]`.
    fn cpp_trailer(&mut self) -> Result<(), CdeclError> {
        loop {
            match self.peek() {
                Some(CT::Ident("noexcept")) => {
                    self.pos += 1;
                    if matches!(self.peek(), Some(CT::Punct('('))) {
                        self.skip_parens()?;
                    }
                }
                Some(CT::Punct('[')) if matches!(self.peek_at(1), Some(CT::Punct('['))) => self.skip_attribute()?,
                _ => return Ok(()),
            }
        }
    }

    /// Whether a `(` comes before the next `;` (or the end).
    fn paren_before_semicolon(&self) -> bool {
        self.toks[self.pos..]
            .iter()
            .take_while(|t| t.kind != CT::Punct(';'))
            .any(|t| t.kind == CT::Punct('('))
    }

    /// `specs declarator` → (signature, byte range of the function's name).
    fn proto(&mut self) -> Result<(Sig, usize, usize), CdeclError> {
        let specs = self.specs()?;
        let stars = self.stars();
        while matches!(self.peek(), Some(CT::Ident(w)) if CALLCONV.contains(&w)) {
            self.pos += 1;
        }
        if matches!(self.peek(), Some(CT::Punct('('))) {
            return Err(self.paren_declarator());
        }
        let name_i = self.pos;
        let name = match self.peek() {
            Some(CT::Ident(n)) if C_KEYWORDS.contains(&n) => return Err(self.err_here("cannot read this declaration")),
            Some(CT::Ident(n)) => n,
            // `struct tm;`, `int;`: no function here.
            Some(CT::Punct(';')) | None => return Err(CdeclError::new("only functions can be declared in extern", specs.lo, specs.hi)),
            Some(_) => {
                self.check_unreadable(self.pos)?;
                return Err(self.err_here("cannot read this declaration"));
            }
        };
        self.pos += 1;
        match self.peek() {
            Some(CT::Punct('(')) => {}
            Some(CT::ColonColon) => return Err(self.err_here("cannot read this declaration")),
            // `int SQLITE_STDCALL f(void)`: a macro between the type and the name.
            Some(CT::Ident(_)) if self.paren_before_semicolon() => {
                return Err(self.err_tok(name_i, format!("unknown type '{name}' — remove macros from copied declarations")))
            }
            _ => return Err(self.err_tok(name_i, "only functions can be declared in extern")),
        }
        self.pos += 1;
        let params = self.params()?;
        if self.cpp {
            self.cpp_trailer()?;
        }
        let ret = resolve(&specs, stars, true).map_err(|m| CdeclError::new(m, specs.lo, specs.hi))?;
        let n = self.toks[name_i];
        let sig = Sig { name: name.into(), ret, ret_spelling: spelling(&specs, stars).into(), params, ret_c: CTy::from_ctype(ret), variadic: false, link: None, ret_slice: false };
        Ok((sig, n.lo, n.hi))
    }

    /// Qualifiers, ignored words and exactly one base type.
    fn specs(&mut self) -> Result<Specs, CdeclError> {
        let mut is_const = false;
        let mut words: Vec<&str> = Vec::new();
        let mut base: Option<Base> = None;
        // The qualifiers and type words as written, and the bytes of the type words.
        let mut spelled: Vec<&str> = Vec::new();
        let mut span: Option<(usize, usize)> = None;
        let mut reference = false;
        while let Some(kind) = self.peek() {
            let t = self.toks[self.pos];
            if self.cpp {
                match kind {
                    // `const std::string&`
                    CT::Punct('&') if matches!(base, Some(Base::CppString)) => {
                        if !is_const || matches!(self.peek_at(1), Some(CT::Punct('&'))) {
                            // `std::string&`, `std::string&&`: the references row (16.3).
                            return Err(self.err_tok(self.pos + usize::from(is_const), "cannot read this declaration"));
                        }
                        reference = true;
                        span = span.map(|(lo, _)| (lo, t.hi));
                        self.pos += 1;
                        break;
                    }
                    CT::Punct('[') if matches!(self.peek_at(1), Some(CT::Punct('['))) => {
                        self.skip_attribute()?;
                        continue;
                    }
                    // `extern "C"`
                    CT::Literal if self.pos > 0 && self.toks[self.pos - 1].kind == CT::Ident("extern") => {
                        self.pos += 1;
                        continue;
                    }
                    _ => {}
                }
            }
            self.check_unreadable(self.pos)?;
            let CT::Ident(w) = kind else { break };
            if QUALS.contains(&w) {
                is_const |= w == "const";
                spelled.push(w);
                self.pos += 1;
                continue;
            }
            if IGNORED.contains(&w) || CALLCONV.contains(&w) {
                self.pos += 1;
                continue;
            }
            if w == "__declspec" || w == "__attribute__" {
                self.pos += 1;
                if self.mode == Mode::Head {
                    self.skip_parens()?;
                } else {
                    self.attribute()?;
                }
                continue;
            }
            let unsupported = matches!(base, Some(Base::Unsupported(_)));
            let float_word = w == "float" || w == "double";
            if UNSUPPORTED.contains(&w) && (base.is_none() || unsupported || matches!(base, Some(Base::F32 | Base::F64))) {
                // `__int128`, `unsigned __int128`, `double _Complex`: the whole type is unsupported.
                if !unsupported {
                    base = Some(Base::Unsupported(w.into()));
                }
                words.clear();
            } else if unsupported && (INT_WORDS.contains(&w) || float_word) {
                // `_Complex double`, `__int128 unsigned`: absorbed.
            } else if (w == "double" && base.is_none() && words == ["long"])
                || (w == "long" && matches!(base, Some(Base::F64)) && words.is_empty())
            {
                base = Some(Base::Unsupported("long double".into()));
                words.clear();
            } else if INT_WORDS.contains(&w) && base.is_none() {
                words.push(w);
            } else if base.is_some() || !words.is_empty() {
                let part_of_type = if self.naming { keyword_type(w) } else { type_word(w) };
                if part_of_type {
                    let mut all = spelled.clone();
                    all.push(w);
                    return Err(self.err_tok(self.pos, format!("cannot read the type '{}'", all.join(" "))));
                }
                break; // the declarator's name
            } else {
                base = Some(match w {
                    "void" => Base::Void,
                    "bool" | "_Bool" => Base::Bool,
                    "float" => Base::F32,
                    "double" => Base::F64,
                    "struct" | "union" | "enum" if self.mode != Mode::Head => {
                        let kind: &'static str = match w {
                            "struct" => "struct",
                            "union" => "union",
                            _ => "enum",
                        };
                        self.pos += 1;
                        let tag = match self.peek() {
                            Some(CT::Ident(tag)) if !C_KEYWORDS.contains(&tag) => {
                                self.pos += 1;
                                Some(tag)
                            }
                            _ => None,
                        };
                        spelled.push(w);
                        let hi = self.toks[self.pos.saturating_sub(1)].hi;
                        // C23's `enum e : unsigned char { … }`: the enum's own integer type.
                        let mut fixed = None;
                        if kind == "enum" && matches!(self.peek(), Some(CT::Punct(':'))) {
                            self.pos += 1;
                            let t = self.enum_type()?;
                            if let Some(tag) = tag {
                                self.tables.enums.insert(tag.into(), Some(t.clone()));
                            }
                            fixed = Some(t);
                        }
                        if matches!(self.peek(), Some(CT::Punct('{'))) {
                            let ty = if kind == "enum" { self.enum_body(tag, fixed)? } else { self.tag_body(kind, tag)? };
                            spelled.push(tag.unwrap_or("{…}"));
                            span = Some((span.map_or(t.lo, |s| s.0), self.toks[self.pos - 1].hi));
                            base = Some(Base::Named(ty));
                            continue;
                        }
                        let Some(tag) = tag else { return Err(self.err_here("cannot read this declaration")) };
                        if self.tables.several.contains(format!("{kind} {tag}").as_str()) {
                            return Err(CdeclError::new(several(&format!("{kind} {tag}")), t.lo, hi));
                        }
                        spelled.push(tag);
                        span = Some((span.map_or(t.lo, |s| s.0), hi));
                        base = Some(match fixed {
                            Some(t) => Base::Named(t),
                            None => Base::Tag(kind, tag.into()),
                        });
                        continue;
                    }
                    "struct" | "union" | "enum" => {
                        self.pos += 1;
                        let Some(CT::Ident(tag)) = self.peek() else {
                            return Err(self.err_here("structs are not supported in extern — wrap the function in a @c block"));
                        };
                        if matches!(self.peek_at(1), Some(CT::Punct('{'))) {
                            return Err(self.err_tok(self.pos + 1, "structs are not supported in extern — wrap the function in a @c block"));
                        }
                        spelled.push(w);
                        spelled.push(tag);
                        span = Some((span.map_or(t.lo, |s| s.0), self.toks[self.pos].hi));
                        self.pos += 1;
                        base = Some(if w == "enum" { Base::Enum } else { Base::Struct });
                        continue;
                    }
                    w if self.mode != Mode::Head && self.tables.several.contains(format!("type '{w}'").as_str()) => {
                        return Err(self.err_tok(self.pos, several(&format!("type '{w}'"))));
                    }
                    // A typedef of the text first: a header's own `typedef long LONG;` wins.
                    w if self.mode != Mode::Head && self.tables.typedefs.contains_key(w) => {
                        let (t, konst) = self.tables.typedefs[w].clone();
                        is_const |= konst;
                        Base::Named(t)
                    }
                    w => match typedef(w) {
                        Some(b) => b,
                        // In C++ a struct's or an enum's tag is a type's name too (15.3).
                        None if self.cpp && self.mode != Mode::Head && ["struct", "enum"].iter().any(|k| self.tables.several.contains(format!("{k} {w}").as_str())) => {
                            return Err(self.err_tok(self.pos, several(&format!("type '{w}'"))));
                        }
                        None if self.cpp && self.mode != Mode::Head && self.tables.structs.contains_key(w) => Base::Named(CTy::Struct(self.tables.structs[w].clone())),
                        None if self.cpp && self.mode != Mode::Head && matches!(self.tables.enums.get(w), Some(Some(_))) => Base::Named(self.tables.enums[w].clone().expect("matched")),
                        None if matches!(self.kind_at(self.pos + 1), Some(CT::ColonColon)) => {
                            if self.cpp && w == "std" && matches!(self.kind_at(self.pos + 2), Some(CT::Ident("string"))) {
                                spelled.push("std::string");
                                span = Some((span.map_or(t.lo, |s| s.0), self.toks[self.pos + 2].hi));
                                self.pos += 3;
                                base = Some(Base::CppString);
                                continue;
                            }
                            // A qualified name (16.3).
                            return Err(self.err_tok(self.pos + 1, "cannot read this declaration"));
                        }
                        // An unknown name is a valid pointee only before `*`.
                        None if self.star_follows(self.pos + 1) => Base::Opaque(w.into()),
                        // A C++ reference to it: the references row (16.3).
                        None if self.cpp && self.amp_follows(self.pos + 1) => {
                            let mut k = self.pos + 1;
                            while !matches!(self.kind_at(k), Some(CT::Punct('&'))) {
                                k += 1;
                            }
                            return Err(self.err_tok(k, "cannot read this declaration"));
                        }
                        None => {
                            return Err(self.err_tok(self.pos, format!("unknown type '{w}' — remove macros from copied declarations")))
                        }
                    },
                });
            }
            spelled.push(w);
            span = Some((span.map_or(t.lo, |s| s.0), t.hi));
            self.pos += 1;
        }
        let (lo, hi) = span.unwrap_or_else(|| match self.toks.get(self.pos) {
            Some(t) => (t.lo, t.hi),
            None => (self.src.len(), self.src.len()),
        });
        let base = match (base, words.is_empty()) {
            (Some(b), true) => b,
            (None, false) => int_base(&words).ok_or_else(|| CdeclError::new(format!("cannot read the type '{}'", words.join(" ")), lo, hi))?,
            (Some(_), false) => return Err(CdeclError::new("cannot read this declaration", lo, hi)),
            (None, true) => {
                return Err(if matches!(self.peek(), Some(CT::Ellipsis)) {
                    self.err_here("variadic functions (like printf) are not supported — wrap the call in a @c block")
                } else {
                    self.err_here("expected a type")
                })
            }
        };
        let mut spelling = spelled.join(" ");
        if reference {
            spelling.push('&');
        }
        Ok(Specs { base, is_const, spelling, lo, hi })
    }

    /// `__declspec(…)` / `__attribute__((…))`: skip a balanced parenthesized group.
    fn skip_parens(&mut self) -> Result<(), CdeclError> {
        if !matches!(self.peek(), Some(CT::Punct('('))) {
            return Err(self.err_here("cannot read this declaration"));
        }
        let mut depth = 0;
        while let Some(k) = self.peek() {
            self.pos += 1;
            match k {
                CT::Punct('(') => depth += 1,
                CT::Punct(')') => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        Err(self.err_here("cannot read this declaration"))
    }

    /// `{ "*" { qual } }` → pointer depth.
    fn stars(&mut self) -> u32 {
        let mut n = 0;
        while matches!(self.peek(), Some(CT::Punct('*'))) {
            self.pos += 1;
            n += 1;
            while matches!(self.peek(), Some(CT::Ident(q)) if QUALS.contains(&q)) {
                self.pos += 1;
            }
        }
        n
    }

    /// `f(a, b) int a; …` or `f(a) { … }`: an old-style (K&R) definition. Its parameters are
    /// bare names; `f(int, double) {` is a definition with unnamed parameters instead.
    fn knr_list(&self) -> bool {
        let mut k = self.pos;
        loop {
            if !matches!(self.kind_at(k), Some(CT::Ident(w)) if !type_word(w)) {
                return false;
            }
            k += 1;
            match self.kind_at(k) {
                Some(CT::Punct(',')) => k += 1,
                Some(CT::Punct(')')) => {
                    return matches!(self.kind_at(k + 1), Some(CT::Punct('{')))
                        || matches!(self.kind_at(k + 1), Some(CT::Ident(w)) if type_word(w) || w == "register")
                }
                _ => return false,
            }
        }
    }

    /// After `(`: `void`, nothing, or a comma-separated list; consumes the `)`.
    fn params(&mut self) -> Result<Vec<Param>, CdeclError> {
        if matches!(self.peek(), Some(CT::Punct(')'))) {
            self.pos += 1;
            return Ok(Vec::new());
        }
        if matches!(self.peek(), Some(CT::Ident("void"))) && matches!(self.peek_at(1), Some(CT::Punct(')'))) {
            self.pos += 2;
            return Ok(Vec::new());
        }
        if self.knr_list() {
            return Err(self.err_here("cannot read this declaration"));
        }
        let mut params = Vec::new();
        loop {
            if matches!(self.peek(), Some(CT::Ellipsis)) {
                return Err(self.err_here("variadic functions (like printf) are not supported — wrap the call in a @c block"));
            }
            let specs = self.specs()?;
            let mut stars = self.stars();
            if matches!(self.peek(), Some(CT::Punct('('))) {
                return Err(self.paren_declarator());
            }
            let mut name = None;
            if let Some(CT::Ident(n)) = self.peek() {
                name = Some(Rc::<str>::from(n));
                self.pos += 1;
            }
            if matches!(self.peek(), Some(CT::Punct('['))) {
                // An array parameter decays to a pointer.
                self.pos += 1;
                if matches!(self.peek(), Some(CT::Int)) {
                    self.pos += 1;
                }
                if !matches!(self.peek(), Some(CT::Punct(']'))) {
                    return Err(self.err_here("cannot read this declaration"));
                }
                self.pos += 1;
                stars += 1;
            }
            match self.peek() {
                // `int...` (C++): the same as `int, ...`.
                Some(CT::Ellipsis) => {
                    return Err(self.err_here("variadic functions (like printf) are not supported — wrap the call in a @c block"))
                }
                // `int cb(int)`: a function parameter is a function pointer.
                Some(CT::Punct('(')) if name.is_some() => {
                    return Err(self.err_here("function pointers (callbacks) are not supported"))
                }
                _ => {}
            }
            let ty = resolve(&specs, stars, false).map_err(|m| CdeclError::new(m, specs.lo, specs.hi))?;
            // A C++ string parameter can't be null: the shim builds the string (15.3).
            let non_null = matches!(specs.base, Base::CppString) && stars == 0;
            let char_buffer = !specs.is_const
                && ((stars == 1 && matches!(specs.base, Base::Int { size: 1, .. })) || (stars == 0 && specs.spelling.split_whitespace().last() == Some("LPSTR")));
            params.push(Param { ty, spelling: spelling(&specs, stars).into(), name, non_null, char_buffer, c: CTy::from_ctype(ty), decl: None, slice: false });
            match self.peek() {
                Some(CT::Punct(',')) => self.pos += 1,
                Some(CT::Punct(')')) => {
                    self.pos += 1;
                    return Ok(params);
                }
                Some(_) => {
                    self.check_unreadable(self.pos)?;
                    return Err(self.err_here("expected `,` or `)` in the parameter list"));
                }
                None => return Err(self.err_here("expected `)` to close the parameter list")),
            }
        }
    }
}

/// One suffix of a declarator: `(params)` or `[N]`.
enum Suffix {
    Func(Vec<Param>, bool),
    Array(usize),
}

impl<'a> P<'a> {
    /// `extern` mode: every item; the first error stops (16.3).
    fn extern_items(&mut self) -> Result<Vec<(Sig, usize, usize)>, CdeclError> {
        let mut sigs: Vec<(Sig, usize, usize)> = Vec::new();
        while !self.at_end() {
            let Some((sig, lo, hi)) = self.item()? else { continue };
            if let Some((_, first_lo, first_hi)) = sigs.iter().find(|(s, _, _)| s.name == sig.name) {
                let mut e = CdeclError::new(format!("'{}' is declared twice in this extern block", sig.name), lo, hi);
                e.note = Some(("first declared here".into(), *first_lo, *first_hi));
                return Err(e);
            }
            sigs.push((sig, lo, hi));
        }
        Ok(sigs)
    }

    /// Header mode (16.11): an item V2 can't read is skipped; a function declared again keeps
    /// its first declaration, and takes a symbol (`__asm__`) a later one gives, as C does.
    fn header_items(&mut self) -> Vec<Sig> {
        let mut sigs: Vec<Sig> = Vec::new();
        let mut seen: HashMap<Rc<str>, usize> = HashMap::new();
        while !self.at_end() {
            let start = self.pos;
            match self.item() {
                Ok(Some((sig, ..))) => match seen.get(&sig.name) {
                    Some(&i) => {
                        if sig.link.is_some() {
                            sigs[i].link = sig.link;
                        }
                    }
                    None => {
                        seen.insert(sig.name.clone(), sigs.len());
                        sigs.push(sig);
                    }
                },
                Ok(None) => {}
                Err(_) => {
                    self.pos = start;
                    self.skip_item();
                }
            }
        }
        sigs
    }

    /// Past the item at the cursor: to its `;`, or past a `{ … }` that ends it (a function's
    /// body, with its `;` if one follows).
    fn skip_item(&mut self) {
        let mut depth = 0i32;
        while let Some(k) = self.peek() {
            self.pos += 1;
            match k {
                CT::Punct('{' | '(' | '[') => depth += 1,
                CT::Punct(')' | ']') => depth -= 1,
                CT::Punct('}') => {
                    depth -= 1;
                    if depth <= 0 {
                        if matches!(self.peek(), Some(CT::Punct(';'))) {
                            self.pos += 1;
                        }
                        return;
                    }
                }
                CT::Punct(';') if depth <= 0 => return,
                _ => {}
            }
        }
    }

    /// One item of an `extern` body or a header: a prototype (its signature and the bytes of its
    /// name), or a typedef or a struct, union or enum definition (`None`).
    fn item(&mut self) -> Result<Option<(Sig, usize, usize)>, CdeclError> {
        if matches!(self.peek(), Some(CT::Punct(';'))) {
            self.pos += 1;
            return Ok(None);
        }
        // `typedef …`, also after words V2 ignores (glibc's `__extension__ typedef`).
        let mut k = self.pos;
        while matches!(self.kind_at(k), Some(CT::Ident(w)) if IGNORED.contains(&w)) {
            k += 1;
        }
        if matches!(self.kind_at(k), Some(CT::Ident("typedef"))) {
            self.pos = k + 1;
            self.typedef_item()?;
            return Ok(None);
        }
        let specs = self.specs()?;
        if matches!(self.peek(), Some(CT::Punct(';'))) {
            // `struct tm { … };`, `struct tm;`, `enum e { … };`: a type only.
            if matches!(specs.base, Base::Named(_) | Base::Tag(..)) {
                self.pos += 1;
                return Ok(None);
            }
            return Err(CdeclError::new("only functions can be declared in extern", specs.lo, specs.hi));
        }
        let base = self.base_cty(&specs);
        let (name, ty) = self.declarator(base.clone(), specs.is_const)?;
        let Some((name, lo, hi)) = name else { return Err(CdeclError::new("only functions can be declared in extern", specs.lo, specs.hi)) };
        let link = self.after_declarator()?;
        let CTy::Func(f) = ty else {
            // `int SQLITE_STDCALL f(void)`: a macro between the type and the name.
            if matches!(self.peek(), Some(CT::Ident(_))) && self.paren_before_semicolon() {
                return Err(CdeclError::new(format!("unknown type '{name}' — remove macros from copied declarations"), lo, hi));
            }
            if matches!(self.peek(), Some(CT::ColonColon)) {
                return Err(self.err_here("cannot read this declaration"));
            }
            return Err(CdeclError::new("only functions can be declared in extern", lo, hi));
        };
        match self.peek() {
            Some(CT::Punct(';')) => self.pos += 1,
            Some(CT::Punct(',')) => return Err(self.err_here("declare one function per declaration")),
            Some(CT::Punct('{')) => return Err(self.err_here("a function's body can't be in extern: declare it, and define it in a @c block")),
            Some(CT::ColonColon) => return Err(self.err_here("cannot read this declaration")),
            _ => return Err(self.err_here("expected `;` after the declaration")),
        }
        let ret = value_type(&f.ret, true).map_err(|m| CdeclError::new(self.refused_why(&f.ret, m), specs.lo, specs.hi))?;
        let sig = Sig {
            name: name.clone(),
            ret,
            ret_spelling: spell(&specs, &base, &f.ret).into(),
            params: f.params.clone(),
            ret_c: settle(f.ret.clone()),
            variadic: f.variadic,
            link,
            ret_slice: false,
        };
        Ok(Some((sig, lo, hi)))
    }

    /// After `typedef`: the type, then one or more names for it (16.8). A name given again keeps
    /// its first type.
    fn typedef_item(&mut self) -> Result<(), CdeclError> {
        self.naming = true;
        let r = self.typedef_names();
        self.naming = false;
        r
    }

    fn typedef_names(&mut self) -> Result<(), CdeclError> {
        let specs = self.specs()?;
        let mut base = self.base_cty(&specs);
        loop {
            let (name, mut ty) = self.declarator(base.clone(), specs.is_const)?;
            let Some((name, ..)) = name else { return Err(self.err_here("cannot read this typedef")) };
            // An anonymous struct takes the typedef's name (`point`, 16.8).
            if let CTy::Struct(d) = &base {
                if d.name.starts_with("struct {") {
                    let named = CTy::Struct(Rc::new(StructDef { name: name.clone(), ..(**d).clone() }));
                    if ty == base {
                        ty = named.clone();
                    }
                    base = named;
                }
            }
            self.after_declarator()?;
            // `typedef const double cdouble;`: the const goes with the name, as a pointer's is
            // inside it (`typedef const char* text;`).
            let konst = specs.is_const && !matches!(ty, CTy::Ptr { .. } | CTy::Func(_));
            let old = self.tables.typedefs.get(&name).map(|(t, _)| t.clone());
            self.tables.again(&format!("type '{name}'"), old.as_ref(), &ty);
            self.tables.typedefs.entry(name).or_insert((ty, konst));
            match self.peek() {
                Some(CT::Punct(',')) => self.pos += 1,
                Some(CT::Punct(';')) => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => return Err(self.err_here("expected `;` after the typedef")),
            }
        }
    }

    /// `{ … }` after `struct` or `union` (16.8): a struct's fields and layout; a union, opaque in
    /// a header and refused in an `extern` body.
    fn tag_body(&mut self, kind: &'static str, tag: Option<&str>) -> Result<CTy, CdeclError> {
        let r = self.tag_fields(kind, tag);
        if let (Err(e), Some(t)) = (&r, tag) {
            self.tables.refused.entry(format!("{kind} {t}").into()).or_insert_with(|| e.message.clone());
        }
        r
    }

    /// Why a value of type `t` can't be taken: `m`, value_type's, unless `t` is a struct whose
    /// definition was refused, which says why.
    fn refused_why(&self, t: &CTy, m: String) -> String {
        let name = match t.get() {
            CTy::Opaque(n) => n.clone(),
            CTy::Later(l) => l.name.clone(),
            _ => return m,
        };
        match self.tables.refused.get(&name) {
            Some(why) => format!("{name} is refused: {why}"),
            None => m,
        }
    }

    fn tag_fields(&mut self, kind: &'static str, tag: Option<&str>) -> Result<CTy, CdeclError> {
        let open = self.pos;
        if kind == "union" {
            if self.mode == Mode::Extern {
                return Err(self.err_tok(open, "unions are not supported in extern: pass a pointer to one, or wrap the function in a @c block"));
            }
            self.skip_braces()?;
            return Ok(CTy::Opaque(format!("union {}", tag.unwrap_or("{…}")).into()));
        }
        self.pos += 1;
        let mut fields: Vec<(Rc<str>, CTy)> = Vec::new();
        while !matches!(self.peek(), Some(CT::Punct('}'))) {
            if self.at_end() {
                return Err(self.err_tok(open, "this struct's `{` is never closed"));
            }
            // A C++ static member isn't part of the object (15.3).
            let mut k = self.pos;
            let mut is_static = false;
            while let Some(CT::Ident(w @ ("static" | "inline" | "constexpr" | "const" | "volatile" | "thread_local" | "mutable"))) = self.kind_at(k) {
                is_static |= w == "static";
                k += 1;
            }
            if is_static {
                self.skip_item();
                continue;
            }
            let specs = self.specs()?;
            let base = self.base_cty(&specs);
            loop {
                let (name, ty) = self.declarator(base.clone(), specs.is_const)?;
                let Some((field, lo, hi)) = name else { return Err(CdeclError::new("cannot read this field", specs.lo, specs.hi)) };
                if matches!(self.peek(), Some(CT::Punct(':'))) {
                    return Err(self.err_here("bitfields are not supported in extern: pass a pointer to the struct, or wrap the function in a @c block"));
                }
                self.after_declarator()?;
                match &ty {
                    CTy::Array(_, 0) => return Err(CdeclError::new(format!("field '{field}' has no size: a flexible array isn't supported"), lo, hi)),
                    t if t.too_large() => return Err(CdeclError::new(format!("field '{field}' is too large for V2 to lay out"), lo, hi)),
                    t if t.size_align().is_none() => {
                        let what = spell(&specs, &base, t);
                        return Err(CdeclError::new(format!("field '{field}' has type {what}, which V2 can't lay out: declare its fields first, or make the field a pointer"), specs.lo, specs.hi));
                    }
                    t if t.size_align().is_some_and(|(size, _)| size == 0) => {
                        let what = spell(&specs, &base, t);
                        return Err(CdeclError::new(format!("field '{field}' has type {what}, which has no fields: make the field a pointer"), specs.lo, specs.hi));
                    }
                    t => {
                        if let Some(why) = callback_problem(t) {
                            return Err(CdeclError::new(why, specs.lo, specs.hi));
                        }
                    }
                }
                if fields.iter().any(|(n, _)| *n == field) {
                    return Err(CdeclError::new(format!("field '{field}' is declared twice in this struct"), lo, hi));
                }
                fields.push((field, ty));
                match self.peek() {
                    Some(CT::Punct(',')) => self.pos += 1,
                    Some(CT::Punct(';')) => {
                        self.pos += 1;
                        break;
                    }
                    _ => return Err(self.err_here("expected `;` after the field")),
                }
            }
        }
        self.pos += 1;
        // `struct s { … } __attribute__((packed))`: refused before the struct is recorded.
        while matches!(self.peek(), Some(CT::Ident("__attribute__" | "__attribute" | "__declspec"))) {
            self.pos += 1;
            self.attribute()?;
        }
        let name: Rc<str> = format!("struct {}", tag.unwrap_or("{…}")).into();
        // Every field has a size (checked above): only a struct too large for memory has none.
        let Some(def) = StructDef::new(name.clone(), fields) else { return Err(self.err_tok(open, format!("{name} is too large for V2 to lay out"))) };
        let def = Rc::new(def);
        // Under `#pragma pack(n)` with n below a field's alignment, C lays the struct out
        // otherwise.
        if let Some(n) = self.pack_at(open).filter(|n| *n < def.align) {
            return Err(self.err_tok(open, format!("this struct is laid out under #pragma pack({n}), which V2 can't follow: pass a pointer to it, or wrap the function in a @c block")));
        }
        if let Some(t) = tag {
            let old = self.tables.structs.get(t).cloned();
            self.tables.again(&format!("struct {t}"), old.as_ref(), &def);
            self.tables.structs.entry(t.into()).or_insert_with(|| def.clone());
            if let Some(l) = self.tables.later.get(t) {
                let _ = l.def.set(CTy::Struct(self.tables.structs[t].clone()));
            }
        }
        Ok(CTy::Struct(def))
    }

    /// After `enum e :`, the enum's integer type (C23): `unsigned char`, `uint8_t`, a typedef.
    fn enum_type(&mut self) -> Result<CTy, CdeclError> {
        let start = self.pos;
        let mut words: Vec<&str> = Vec::new();
        let mut named: Option<CTy> = None;
        while let Some(CT::Ident(w)) = self.peek() {
            if QUALS.contains(&w) {
            } else if INT_WORDS.contains(&w) && named.is_none() {
                words.push(w);
            } else if words.is_empty() && named.is_none() {
                named = match self.tables.typedefs.get(w) {
                    Some((t, _)) => Some(t.clone()),
                    None if matches!(w, "bool" | "_Bool") => Some(CTy::Bool),
                    None => match typedef(w) {
                        Some(Base::Int { size, signed, plain_char }) => Some(CTy::Int { size, signed, plain_char }),
                        _ => None,
                    },
                };
                if named.is_none() {
                    break;
                }
            } else {
                break;
            }
            self.pos += 1;
        }
        let t = match (named, words.is_empty()) {
            (Some(t), true) => Some(t),
            (None, false) => match int_base(&words) {
                Some(Base::Int { size, signed, plain_char }) => Some(CTy::Int { size, signed, plain_char }),
                _ => None,
            },
            _ => None,
        };
        match t {
            Some(t @ (CTy::Int { .. } | CTy::Bool)) => Ok(t),
            _ => {
                let lo = self.toks.get(start).map_or(self.src.len(), |t| t.lo);
                let hi = if self.pos > start { self.toks[self.pos - 1].hi } else { self.toks.get(start).map_or(lo, |t| t.hi) };
                Err(CdeclError::new("an enum's type must be an integer type", lo, hi))
            }
        }
    }

    /// `{ … }` after `enum` (16.8): the enumerators' values, then the integer type that holds them
    /// all, as C picks it (`int` while they fit), or `fixed`, the type it names.
    fn enum_body(&mut self, tag: Option<&str>, fixed: Option<CTy>) -> Result<CTy, CdeclError> {
        let r = self.enumerators(fixed).and_then(|t| {
            // `enum e { … } __attribute__((packed))`: refused (16.8).
            while matches!(self.peek(), Some(CT::Ident("__attribute__" | "__attribute" | "__declspec"))) {
                self.pos += 1;
                self.attribute()?;
            }
            Ok(t)
        });
        if let Some(tag) = tag {
            let new = r.as_ref().ok().cloned();
            if let Some(old) = self.tables.enums.get(tag).cloned() {
                self.tables.again(&format!("enum {tag}"), Some(&old), &new);
            }
            self.tables.enums.entry(tag.into()).or_insert(new);
        }
        r
    }

    fn enumerators(&mut self, fixed: Option<CTy>) -> Result<CTy, CdeclError> {
        let open = self.pos;
        self.pos += 1;
        let (mut next, mut lo, mut hi) = (0i128, 0i128, 0i128);
        loop {
            match self.peek() {
                Some(CT::Punct('}')) => {
                    self.pos += 1;
                    break;
                }
                Some(CT::Ident(name)) => {
                    self.pos += 1;
                    while matches!(self.peek(), Some(CT::Ident("__attribute__" | "__attribute"))) {
                        self.pos += 1;
                        self.skip_parens()?;
                    }
                    let value = if matches!(self.peek(), Some(CT::Punct('='))) {
                        self.pos += 1;
                        let start = self.pos;
                        let mut depth = 0i32;
                        while let Some(k) = self.peek() {
                            match k {
                                CT::Punct('(') => depth += 1,
                                CT::Punct(')') => depth -= 1,
                                CT::Punct(',' | '}') if depth == 0 => break,
                                _ => {}
                            }
                            self.pos += 1;
                        }
                        let mut e = Expr { p: self, at: start, end: self.pos };
                        match e.ternary().filter(|_| e.at == e.end) {
                            Some(v) => v,
                            None => {
                                let lo = self.toks.get(start).map_or(self.src.len(), |t| t.lo);
                                let hi = if self.pos > start { self.toks[self.pos - 1].hi } else { lo };
                                return Err(CdeclError::new(format!("V2 can't work out the value of '{name}': write it as a number"), lo, hi));
                            }
                        }
                    } else {
                        next
                    };
                    self.tables.enumerators.insert(name.into(), value);
                    next = value + 1;
                    (lo, hi) = (lo.min(value), hi.max(value));
                    match self.peek() {
                        Some(CT::Punct(',')) => self.pos += 1,
                        Some(CT::Punct('}')) => {}
                        _ => return Err(self.err_here("expected `,` or `}` in the enum")),
                    }
                }
                None => return Err(self.err_tok(open, "this `{` is never closed")),
                Some(_) => return Err(self.err_here("cannot read this enum")),
            }
        }
        if let Some(t) = fixed {
            return Ok(t);
        }
        let int = |size: u8, signed: bool| CTy::Int { size, signed, plain_char: false };
        Ok(if lo >= i128::from(i32::MIN) && hi <= i128::from(i32::MAX) {
            int(4, true)
        } else if lo >= 0 && hi <= i128::from(u32::MAX) {
            int(4, false)
        } else if lo >= i128::from(i64::MIN) && hi <= i128::from(i64::MAX) {
            int(8, true)
        } else if lo >= 0 && hi <= i128::from(u64::MAX) {
            int(8, false)
        } else {
            return Err(self.err_tok(open, "this enum's values don't fit in 64 bits"));
        })
    }

    /// A balanced `{ … }` at the cursor.
    fn skip_braces(&mut self) -> Result<(), CdeclError> {
        let open = self.pos;
        let mut depth = 0;
        while let Some(k) = self.peek() {
            self.pos += 1;
            match k {
                CT::Punct('{') => depth += 1,
                CT::Punct('}') => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(());
                }
                }
                _ => {}
            }
        }
        Err(self.err_tok(open, "this `{` is never closed"))
    }

    /// The base type of `specs` as a whole C type (16.8): what can't be a value (an unknown name,
    /// a struct without fields here, an unsupported type) is opaque, which only a pointer can
    /// point at.
    fn base_cty(&mut self, specs: &Specs) -> CTy {
        match &specs.base {
            Base::Void => CTy::Void,
            Base::Bool => CTy::Bool,
            Base::Int { size, signed, plain_char } => CTy::Int { size: *size, signed: *signed, plain_char: *plain_char },
            Base::F32 => CTy::F32,
            Base::F64 => CTy::F64,
            Base::PtrTypedef(CType::Str) => CTy::Ptr { to: Rc::new(CTy::Int { size: 1, signed: CHAR_SIGNED, plain_char: true }), konst: true },
            // `LPSTR` is `char*`; the other pointer typedefs point at what V2 doesn't know.
            Base::PtrTypedef(_) if specs.spelling.split_whitespace().last() == Some("LPSTR") => {
                CTy::Ptr { to: Rc::new(CTy::Int { size: 1, signed: CHAR_SIGNED, plain_char: true }), konst: false }
            }
            Base::PtrTypedef(_) => CTy::Ptr { to: Rc::new(CTy::Opaque(specs.spelling.clone().into())), konst: false },
            Base::Opaque(n) | Base::Unsupported(n) => CTy::Opaque(n.as_str().into()),
            Base::Named(t) => match t {
                CTy::Opaque(n) => match n.strip_prefix("struct ").and_then(|tag| self.tables.structs.get(tag)) {
                    Some(def) => CTy::Struct(def.clone()),
                    None => t.clone(),
                },
                t => t.clone(),
            },
            // An enum never defined here is an `int`; one whose values V2 couldn't read, opaque.
            Base::Tag("enum", n) => match self.tables.enums.get(n) {
                Some(Some(t)) => t.clone(),
                Some(None) => CTy::Opaque(format!("enum {n}").into()),
                None => CTy::Int { size: 4, signed: true, plain_char: false },
            },
            Base::Tag("struct", n) => match self.tables.structs.get(n) {
                Some(def) => CTy::Struct(def.clone()),
                // Its fields may come later in the text, as for a struct that points at itself.
                None => {
                    let l = self.tables.later.entry(n.clone()).or_insert_with(|| Rc::new(Later { name: format!("struct {n}").into(), def: Default::default() }));
                    CTy::Later(l.clone())
                }
            },
            Base::Tag(kind, n) => CTy::Opaque(format!("{kind} {n}").into()),
            Base::Struct | Base::Enum | Base::CppString => CTy::Opaque(specs.spelling.clone().into()),
        }
    }

    /// `__attribute__((…))`, `__declspec(…)` and qualifiers after a declarator, and an
    /// `__asm__("name")` label: the symbol's name (16.11).
    fn after_declarator(&mut self) -> Result<Option<Rc<str>>, CdeclError> {
        let mut link = None;
        loop {
            match self.peek() {
                Some(CT::Ident("__attribute__" | "__attribute" | "__declspec")) => {
                    self.pos += 1;
                    self.attribute()?;
                }
                Some(CT::Ident("__asm__" | "__asm" | "asm")) => {
                    self.pos += 1;
                    let start = self.pos;
                    self.skip_parens()?;
                    let text: String = self.toks[start..self.pos]
                        .iter()
                        .filter(|t| t.kind == CT::Literal)
                        .map(|t| self.src[t.lo..t.hi].trim_matches('"').to_string())
                        .collect();
                    if !text.is_empty() {
                        link = Some(text.into());
                    }
                }
                Some(CT::Ident(w)) if QUALS.contains(&w) || IGNORED.contains(&w) => self.pos += 1,
                _ => return Ok(link),
            }
        }
    }

    /// At a `(` where a declarator may be: `(*f)(…)`, `(WINAPI *f)(…)`, `(__attribute__((x)) *f)`.
    fn nested_declarator(&self) -> bool {
        let mut k = self.pos + 1;
        loop {
            match self.kind_at(k) {
                Some(CT::Ident(w)) if CALLCONV.contains(&w) => k += 1,
                Some(CT::Ident("__attribute__" | "__declspec")) => match self.after_group(k + 1) {
                    Some(next) => k = next,
                    None => return false,
                },
                Some(CT::Punct('*')) => return true,
                _ => return false,
            }
        }
    }

    /// A declarator over `base` (16.3): pointers, then a name or a parenthesized declarator, then
    /// `(params)` and `[N]`. The name, with its bytes, is `None` in an abstract one (`int*`,
    /// `void (*)(void*)`). `konst`: the base is `const`, so its first pointer points at `const`.
    fn declarator(&mut self, base: CTy, konst: bool) -> Result<Declared, CdeclError> {
        let mut t = base;
        let mut pointee_const = konst;
        while matches!(self.peek(), Some(CT::Punct('*'))) {
            self.pos += 1;
            t = CTy::Ptr { to: Rc::new(t), konst: pointee_const };
            pointee_const = false;
            loop {
                match self.peek() {
                    Some(CT::Ident("const")) => {
                        pointee_const = true;
                        self.pos += 1;
                    }
                    Some(CT::Ident(w)) if QUALS.contains(&w) || CALLCONV.contains(&w) || IGNORED.contains(&w) => self.pos += 1,
                    Some(CT::Ident("__attribute__" | "__declspec")) => {
                        self.pos += 1;
                        self.attribute()?;
                    }
                    _ => break,
                }
            }
        }
        while matches!(self.peek(), Some(CT::Ident(w)) if CALLCONV.contains(&w)) {
            self.pos += 1;
        }
        if matches!(self.peek(), Some(CT::Punct('('))) && self.nested_declarator() {
            let open = self.pos;
            self.skip_parens()?;
            let close = self.pos - 1;
            let outer = self.suffixes(t)?;
            let after = self.pos;
            self.pos = open + 1;
            while matches!(self.peek(), Some(CT::Ident(w)) if CALLCONV.contains(&w)) {
                self.pos += 1;
            }
            let (name, ty) = self.declarator(outer, false)?;
            self.after_declarator()?;
            if self.pos != close {
                return Err(self.err_here("cannot read this declaration"));
            }
            self.pos = after;
            return Ok((name, ty));
        }
        let name = match self.peek() {
            Some(CT::Ident(n)) if C_KEYWORDS.contains(&n) || n == "typedef" => return Err(self.err_here("cannot read this declaration")),
            Some(CT::Ident(n)) if !matches!(n, "__attribute__" | "__attribute" | "__asm__" | "__asm" | "asm" | "__declspec") && !(if self.naming { keyword_type(n) } else { type_word(n) }) => {
                let tok = self.toks[self.pos];
                self.pos += 1;
                Some((Rc::<str>::from(n), tok.lo, tok.hi))
            }
            _ => None,
        };
        let t = self.suffixes(t)?;
        Ok((name, t))
    }

    /// `(params)` and `[N]` suffixes, applied inside out: `a[2][3]` is two arrays of three.
    fn suffixes(&mut self, t: CTy) -> Result<CTy, CdeclError> {
        let mut found = Vec::new();
        loop {
            match self.peek() {
                Some(CT::Punct('(')) => {
                    self.pos += 1;
                    let (params, variadic) = self.ext_params()?;
                    found.push(Suffix::Func(params, variadic));
                }
                Some(CT::Punct('[')) => {
                    self.pos += 1;
                    let n = match self.peek() {
                        Some(CT::Punct(']')) => 0,
                        Some(CT::Int) => {
                            let t = self.toks[self.pos];
                            self.pos += 1;
                            int_literal(&self.src[t.lo..t.hi]).ok_or_else(|| CdeclError::new("an array's size must be a number", t.lo, t.hi))?
                        }
                        _ => return Err(self.err_here("an array's size must be a number")),
                    };
                    if !matches!(self.peek(), Some(CT::Punct(']'))) {
                        return Err(self.err_here("an array's size must be a number"));
                    }
                    self.pos += 1;
                    found.push(Suffix::Array(n));
                }
                _ => break,
            }
        }
        let mut t = t;
        for s in found.into_iter().rev() {
            t = match s {
                Suffix::Func(params, variadic) => CTy::Func(Rc::new(FnTy { ret: t, params, variadic })),
                Suffix::Array(n) => CTy::Array(Rc::new(t), n),
            };
        }
        Ok(t)
    }

    /// After `(` in an `extern` body or a header: the parameters and whether `...` ends them;
    /// consumes the `)`. A function parameter is a function pointer, an array one a pointer.
    fn ext_params(&mut self) -> Result<(Vec<Param>, bool), CdeclError> {
        if matches!(self.peek(), Some(CT::Punct(')'))) {
            self.pos += 1;
            return Ok((Vec::new(), false));
        }
        if matches!(self.peek(), Some(CT::Ident("void"))) && matches!(self.peek_at(1), Some(CT::Punct(')'))) {
            self.pos += 2;
            return Ok((Vec::new(), false));
        }
        if self.knr_list() {
            return Err(self.err_here("cannot read this declaration"));
        }
        let mut params = Vec::new();
        loop {
            if matches!(self.peek(), Some(CT::Ellipsis)) {
                self.pos += 1;
                if !matches!(self.peek(), Some(CT::Punct(')'))) {
                    return Err(self.err_here("`...` must end the parameter list"));
                }
                self.pos += 1;
                return Ok((params, true));
            }
            let start = self.pos;
            let specs = self.specs()?;
            let base = self.base_cty(&specs);
            let (name, ty) = self.declarator(base.clone(), specs.is_const)?;
            self.after_declarator()?;
            let mut decl = if self.decls { self.decl_text(start, self.pos, name.as_ref().map(|n| n.1)) } else { None };
            // A typedef of a function or an array type (`fn f`, `vec3 v`): the pointer it is.
            if self.decls && ty == base {
                match &base {
                    CTy::Func(_) => decl = decl.map(|d| d.replace('@', "* @").into()),
                    CTy::Array(item, _) => decl = Some(format!("{} @", CTy::Ptr { to: item.clone(), konst: specs.is_const }.spelling()).into()),
                    _ => {}
                }
            }
            // C++'s `std::string` and `const std::string&` in a compiled head: 15.3's table.
            if self.cpp && matches!(specs.base, Base::CppString) && ty == base {
                let c = CTy::Ptr { to: Rc::new(CTy::Int { size: 1, signed: CHAR_SIGNED, plain_char: true }), konst: true };
                params.push(Param { ty: CType::Str, spelling: specs.spelling.clone().into(), name: name.map(|(n, ..)| n), non_null: true, char_buffer: false, c, decl, slice: false });
                match self.peek() {
                    Some(CT::Punct(',')) => self.pos += 1,
                    Some(CT::Punct(')')) => {
                        self.pos += 1;
                        return Ok((params, false));
                    }
                    _ => return Err(self.err_here("expected `,` or `)` in the parameter list")),
                }
                continue;
            }
            let ty = match ty {
                // `const char* out[]` is `const char** out`: its items, pointers, aren't const.
                CTy::Array(t, _) => {
                    let konst = specs.is_const && !matches!(*t, CTy::Ptr { .. });
                    CTy::Ptr { to: t, konst }
                }
                f @ CTy::Func(_) => CTy::Ptr { to: Rc::new(f), konst: false },
                t => t,
            };
            if let Some(why) = callback_problem(&ty) {
                return Err(CdeclError::new(why, specs.lo, specs.hi));
            }
            let c = value_type(&ty, false).map_err(|m| CdeclError::new(self.refused_why(&ty, m), specs.lo, specs.hi))?;
            let byte_pointer = matches!(&ty, CTy::Ptr { to, konst: false } if matches!(**to, CTy::Int { size: 1, .. }));
            let char_buffer = !specs.is_const && (byte_pointer || specs.spelling.split_whitespace().last() == Some("LPSTR"));
            params.push(Param { ty: c, spelling: spell(&specs, &base, &ty).into(), name: name.map(|(n, ..)| n), non_null: false, char_buffer, c: settle(ty), decl, slice: false });
            match self.peek() {
                Some(CT::Punct(',')) => self.pos += 1,
                Some(CT::Punct(')')) => {
                    self.pos += 1;
                    return Ok((params, false));
                }
                Some(_) => {
                    self.check_unreadable(self.pos)?;
                    return Err(self.err_here("expected `,` or `)` in the parameter list"));
                }
                None => return Err(self.err_here("expected `)` to close the parameter list")),
            }
        }
    }
}

/// What a whole C type is for the call path (16.4): a struct by value, a `const char*`, another
/// pointer, a number; or why it can't be a parameter or a result.
fn value_type(t: &CTy, is_return: bool) -> Result<CType, String> {
    Ok(match t.get() {
        CTy::Void if is_return => CType::Void,
        CTy::Void => return Err("`void` is only valid as the whole parameter list: f(void)".into()),
        CTy::Bool => CType::Bool,
        CTy::Int { size, signed, .. } => CType::Int { size: *size, signed: *signed },
        CTy::F32 => CType::F32,
        CTy::F64 => CType::F64,
        CTy::Ptr { to, konst: true } if matches!(**to, CTy::Int { plain_char: true, .. }) => CType::Str,
        CTy::Ptr { .. } => CType::Ptr,
        CTy::Struct(s) if s.size == 0 => return Err(format!("{} has no fields, so it can't be passed by value: pass a pointer to it", s.name)),
        CTy::Struct(_) => CType::Struct,
        CTy::Opaque(n) => return Err(opaque_reason(n)),
        CTy::Later(l) => return Err(opaque_reason(&l.name)),
        CTy::Array(..) | CTy::Func(_) => return Err("cannot read this declaration".into()),
    })
}

/// Why a type V2 doesn't know the inside of can't be a value, by its name (16.3): through a
/// typedef too.
fn opaque_reason(n: &str) -> String {
    if n.starts_with("union ") {
        "unions are not supported in extern: pass a pointer to one, or wrap the function in a @c block".into()
    } else if n == "long double" || UNSUPPORTED.contains(&n) {
        format!("type '{n}' is not supported")
    } else if n.starts_with("struct ") {
        format!("{n} is declared without its fields, so it can only be pointed at: declare its fields, as in struct point {{ int x; int y; }};")
    } else if n.starts_with("enum ") {
        format!("V2 couldn't work out the values of {n}, so it doesn't know its size: declare it with numbers")
    } else {
        format!("unknown type '{n}' — remove macros from copied declarations")
    }
}

/// What a function pointer's own signature can't have (16.9): a struct result, a result V2
/// can't convert, `...`. Through arrays of them too.
fn callback_problem(t: &CTy) -> Option<String> {
    match t {
        CTy::Array(t, _) => callback_problem(t),
        CTy::Ptr { to, .. } => {
            let CTy::Func(f) = &**to else { return None };
            if matches!(f.ret.get(), CTy::Struct(_)) {
                return Some("a callback can't return a struct by value".into());
            }
            if f.variadic {
                return Some("a callback can't take `...`".into());
            }
            value_type(&f.ret, true).err().map(|why| format!("a callback's result: {why}"))
        }
        _ => None,
    }
}

/// The arguments of a `#pragma pack(…)` line (`push`, `1`), or `None` for another line.
fn pragma_pack(line: &str) -> Option<Vec<String>> {
    let rest = line.strip_prefix('#')?.trim_start().strip_prefix("pragma")?.trim_start().strip_prefix("pack")?.trim();
    let inner = rest.strip_prefix('(')?.trim_end().strip_suffix(')')?;
    Some(inner.split(',').map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).collect())
}

/// An enumerator's value (16.8): C's integer constant expressions over numbers, characters and
/// earlier enumerators, without casts and `sizeof`. `None` when V2 can't work it out.
struct Expr<'p, 'a> {
    p: &'p P<'a>,
    at: usize,
    end: usize,
}

impl Expr<'_, '_> {
    fn peek(&self) -> Option<CT<'_>> {
        (self.at < self.end).then(|| self.p.toks[self.at].kind)
    }

    /// The operator at the cursor, of one or two characters (`<<`, `<=`, `&&`).
    fn op(&self) -> Option<&'static str> {
        let Some(CT::Punct(a)) = self.peek() else { return None };
        let b = match self.p.kind_at(self.at + 1) {
            Some(CT::Punct(b)) if self.at + 1 < self.end && self.p.toks[self.at + 1].lo == self.p.toks[self.at].hi => Some(b),
            _ => None,
        };
        const TWO: &[&str] = &["<<", ">>", "<=", ">=", "==", "!=", "&&", "||"];
        if let Some(b) = b {
            let pair = format!("{a}{b}");
            if let Some(op) = TWO.iter().find(|o| **o == pair) {
                return Some(op);
            }
        }
        const ONE: &[&str] = &["*", "/", "%", "+", "-", "<", ">", "&", "^", "|", "?", ":"];
        ONE.iter().find(|o| o.starts_with(a)).copied()
    }

    fn ternary(&mut self) -> Option<i128> {
        let c = self.binary(0)?;
        if self.op() != Some("?") {
            return Some(c);
        }
        self.at += 1;
        let a = self.ternary()?;
        if self.op() != Some(":") {
            return None;
        }
        self.at += 1;
        let b = self.ternary()?;
        Some(if c != 0 { a } else { b })
    }

    fn binary(&mut self, min: u8) -> Option<i128> {
        let mut l = self.unary()?;
        loop {
            let Some(op) = self.op() else { return Some(l) };
            let prec = match op {
                "*" | "/" | "%" => 10,
                "+" | "-" => 9,
                "<<" | ">>" => 8,
                "<" | ">" | "<=" | ">=" => 7,
                "==" | "!=" => 6,
                "&" => 5,
                "^" => 4,
                "|" => 3,
                "&&" => 2,
                "||" => 1,
                _ => return Some(l),
            };
            if prec <= min {
                return Some(l);
            }
            self.at += op.len();
            let r = self.binary(prec)?;
            l = match op {
                "*" => l.checked_mul(r)?,
                "/" => l.checked_div(r)?,
                "%" => l.checked_rem(r)?,
                "+" => l.checked_add(r)?,
                "-" => l.checked_sub(r)?,
                "<<" => l.checked_shl(u32::try_from(r).ok().filter(|s| *s < 64)?)?,
                ">>" => l.checked_shr(u32::try_from(r).ok().filter(|s| *s < 64)?)?,
                "<" => i128::from(l < r),
                ">" => i128::from(l > r),
                "<=" => i128::from(l <= r),
                ">=" => i128::from(l >= r),
                "==" => i128::from(l == r),
                "!=" => i128::from(l != r),
                "&" => l & r,
                "^" => l ^ r,
                "|" => l | r,
                "&&" => i128::from(l != 0 && r != 0),
                _ => i128::from(l != 0 || r != 0),
            };
        }
    }

    fn unary(&mut self) -> Option<i128> {
        let t = self.p.toks.get(self.at).filter(|_| self.at < self.end)?;
        self.at += 1;
        match t.kind {
            CT::Punct('-') => self.unary()?.checked_neg(),
            CT::Punct('+') => self.unary(),
            CT::Punct('~') => Some(!self.unary()?),
            CT::Punct('!') => Some(i128::from(self.unary()? == 0)),
            CT::Punct('(') => {
                let v = self.ternary()?;
                (self.peek() == Some(CT::Punct(')'))).then(|| self.at += 1)?;
                Some(v)
            }
            CT::Int => int_literal(&self.p.src[t.lo..t.hi]).map(|n| n as i128),
            CT::Literal => {
                let text = &self.p.src[t.lo..t.hi];
                let inner = text.strip_prefix('\'')?.strip_suffix('\'')?;
                let mut chars = inner.chars();
                match (chars.next()?, chars.next()) {
                    (c, None) if c.is_ascii() => Some(c as i128),
                    _ => None,
                }
            }
            CT::Ident(w) => self.p.tables.enumerators.get(w).copied(),
            _ => None,
        }
    }
}

/// The type as written: the specifiers and a `*` per pointer over them (`const char*`), or C's
/// spelling of the whole type when it is more than that (`int (*)(const int*, const int*)`).
fn spell(specs: &Specs, base: &CTy, t: &CTy) -> String {
    let mut depth = 0;
    let mut cur = t;
    loop {
        if cur == base {
            return format!("{}{}", specs.spelling, "*".repeat(depth));
        }
        match cur {
            CTy::Ptr { to, .. } => {
                cur = to;
                depth += 1;
            }
            _ => return t.spelling(),
        }
    }
}

/// A C integer literal: decimal, `0x` hex or `0` octal, with `u`/`l` suffixes.
fn int_literal(text: &str) -> Option<usize> {
    let t = text.trim_end_matches(['u', 'U', 'l', 'L']).replace('\'', "");
    if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return usize::from_str_radix(h, 16).ok();
    }
    if t.len() > 1 && t.starts_with('0') {
        return usize::from_str_radix(&t[1..], 8).ok();
    }
    t.parse().ok()
}

/// `char`, `unsigned short int`, `long long`, … (any C-valid mix).
fn int_base(words: &[&str]) -> Option<Base> {
    let count = |w: &str| words.iter().filter(|x| **x == w).count();
    let (signed, unsigned, char, short, int, long) =
        (count("signed"), count("unsigned"), count("char"), count("short"), count("int"), count("long"));
    if signed + unsigned > 1 || char > 1 || short > 1 || int > 1 || long > 2 {
        return None;
    }
    if char == 1 {
        if short + int + long > 0 {
            return None;
        }
        let plain = signed + unsigned == 0;
        let s = if plain { CHAR_SIGNED } else { signed == 1 };
        return Some(Base::Int { size: 1, signed: s, plain_char: plain });
    }
    if short == 1 && long > 0 {
        return None;
    }
    let size = if short == 1 {
        2
    } else if long == 2 {
        8
    } else if long == 1 {
        LONG_SIZE
    } else {
        4
    };
    Some(Base::Int { size, signed: unsigned == 0, plain_char: false })
}

/// The `CType` of a base type plus pointer depth (16.4).
fn resolve(specs: &Specs, stars: u32, is_return: bool) -> Result<CType, String> {
    if stars > 0 {
        let is_const_char = matches!(specs.base, Base::Int { plain_char: true, .. }) && specs.is_const && stars == 1;
        return Ok(match specs.base {
            Base::PtrTypedef(_) => CType::Ptr,
            _ if is_const_char => CType::Str,
            _ => CType::Ptr,
        });
    }
    Ok(match &specs.base {
        Base::Void if is_return => CType::Void,
        Base::Void => return Err("`void` is only valid as the whole parameter list: f(void)".into()),
        Base::Bool => CType::Bool,
        Base::Int { size, signed, .. } => CType::Int { size: *size, signed: *signed },
        Base::F32 => CType::F32,
        Base::F64 => CType::F64,
        Base::PtrTypedef(t) => *t,
        Base::Opaque(n) => return Err(format!("unknown type '{n}' — remove macros from copied declarations")),
        Base::Struct => return Err("structs are not supported in extern — wrap the function in a @c block".into()),
        Base::Enum => return Err("enum types are not supported by value — declare it as int".into()),
        Base::CppString if is_return => CType::OwnedStr,
        Base::CppString => CType::Str,
        Base::Unsupported(n) => return Err(format!("type '{n}' is not supported")),
        Base::Named(_) | Base::Tag(..) => return Err("cannot read this declaration".into()),
    })
}

/// The type as written (`const char*`), without ignored words and calling conventions.
fn spelling(specs: &Specs, stars: u32) -> String {
    format!("{}{}", specs.spelling, "*".repeat(stars as usize))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_follow_c_through_tags_typedefs_and_headers() {
        let names = |h: &[Sig]| h.iter().map(|s| s.name.to_string()).collect::<Vec<_>>();
        let int = |size: u8, signed: bool| CTy::Int { size, signed, plain_char: false };
        // A struct without fields can't go by value (libffi has no such type), only behind a pointer.
        assert_eq!(err("struct e {}; int f(struct e x);"), "struct e has no fields, so it can't be passed by value: pass a pointer to it");
        assert!(err("struct e {}; struct s { struct e x; }; int f(struct s* p);").ends_with("which has no fields: make the field a pointer"));
        assert!(parse_extern("struct e {}; int f(struct e* p);").is_ok());
        // Sizes past isize::MAX are refused, never wrapped around.
        assert_eq!(err("struct big { unsigned long long data[2305843009213693952]; }; int f(struct big* p);"), "field 'data' is too large for V2 to lay out");
        assert_eq!(err("struct big { char a[4611686018427387904]; char b[4611686018427387904]; }; int f(struct big* p);"), "struct big is too large for V2 to lay out");
        assert!(parse_extern("struct ok { char a[4611686018427387904]; }; int f(struct ok* p);").is_ok());
        // A struct that points at itself, or at one defined further down, is typed through it.
        let b = parse_extern("struct node { int v; struct node* next; struct leaf* leaf; }; struct leaf { int x; }; struct node* head(void);").unwrap();
        let CTy::Ptr { to, .. } = &b.sigs[0].0.ret_c else { panic!() };
        let CTy::Struct(node) = &**to else { panic!() };
        for (i, want) in [(1, "struct node"), (2, "struct leaf")] {
            let CTy::Ptr { to, .. } = &node.fields[i].ty else { panic!() };
            assert!(matches!(to.get(), CTy::Struct(d) if &*d.name == want), "{to:?}");
        }
        // `T x[]` is `T* x`, with the items' own constness; a typedef's const goes with its name.
        let p = one("void f(const char* out[], const int xs[]);").params;
        assert!(matches!(p[0].c, CTy::Ptr { konst: false, .. }) && matches!(p[1].c, CTy::Ptr { konst: true, .. }));
        let p = one("typedef const double cdouble; typedef const struct { int x; } cpt; double f(cdouble* xs, cpt* p);").params;
        assert!(p.iter().all(|p| matches!(p.c, CTy::Ptr { konst: true, .. })), "{p:?}");
        // Layouts extern can't follow are refused, not guessed; in a header, skipped.
        assert!(err("struct pk { char c; int i; } __attribute__((packed)); int f(struct pk* p);").starts_with("'packed' changes how the type is laid out"));
        assert!(err("struct al { int i __attribute__((aligned(16))); }; int f(struct al* p);").starts_with("'aligned' changes"));
        assert!(err("typedef int v4 __attribute__((vector_size(16))); v4 f(void);").starts_with("'vector_size' changes"));
        let packed = "#pragma pack(push, 1)\nstruct pp { char c; int i; };\n#pragma pack(pop)\nint f(struct pp* p);";
        assert!(parse_with_header("", packed).unwrap_err().message.starts_with("this struct is laid out under #pragma pack(1)"));
        assert!(parse_with_header("", "#pragma pack(push, 1)\n#pragma pack(pop)\nstruct pp { char c; int i; };\nint f(struct pp* p);").is_ok());
        assert!(parse_with_header("", "#pragma pack(4)\nstruct pp { char c; int i; };\nint f(struct pp* p);").is_ok(), "no field is aligned past 4");
        let (h, _) = parse_with_header("#pragma pack(1)\nstruct pp { char c; int i; };\nint f(struct pp* p);\nint g(struct pp p);", "").unwrap();
        assert_eq!(names(&h), ["f"]);
        // An enum is the integer type that holds its values (gcc's), or C23's own.
        let (h, _) = parse_with_header("enum big { A = 0, B = 0x100000000 }; enum small : unsigned char { S1, S2 = S1 + 2 }; enum neg { N = -1, M = 1 << 3 }; enum u { U = 0xffffffff }; enum big f(enum small s, enum neg n, enum u x);", "").unwrap();
        assert_eq!((&h[0].ret_c, &h[0].params[0].c, &h[0].params[1].c, &h[0].params[2].c), (&int(8, true), &int(1, false), &int(4, true), &int(4, false)));
        let (h, _) = parse_with_header("enum t { T1 = (3 > 2 ? 1 << 40 : 0) | 'a' }; enum t f(void);", "").unwrap();
        assert_eq!(h[0].ret_c, int(8, true));
        // An enumerator V2 can't work out: in a header, what uses the enum by value is skipped.
        let (h, _) = parse_with_header("enum s { A = sizeof(int) }; int f(enum s x); int g(void);", "").unwrap();
        assert_eq!(names(&h), ["g"]);
        assert_eq!(err("enum s { A = sizeof(int) }; int f(int x);"), "V2 can't work out the value of 'A': write it as a number");
        // glibc's `__extension__ typedef`, and a header's typedef of a name V2 also knows.
        let (h, _) = parse_with_header("__extension__ typedef struct { long long quot; long long rem; } lldiv_t; lldiv_t lldiv(long long a, long long b); typedef long LONG; LONG big(void);", "").unwrap();
        assert_eq!(names(&h), ["lldiv", "big"]);
        assert_eq!(h[1].ret_c, int(LONG_SIZE, true));
        assert_eq!(err("unsigned size_t f(void);"), "cannot read the type 'unsigned size_t'", "only a typedef names V2's own typedef names again");
        // A later declaration's `__asm__` label names the symbol, and the body's own declaration keeps it.
        let decl = "long strtol(const char* s, char** e, int b)";
        let (h, own) = parse_with_header(&format!("{decl}; {decl} __asm__(\"\" \"__isoc23_strtol\");"), &format!("{decl};")).unwrap();
        assert_eq!((h[0].symbol(), own[0].0.symbol()), ("__isoc23_strtol", "__isoc23_strtol"));
        // Through a typedef, a refused type keeps 16.3's message.
        assert_eq!(err("typedef long double ld; ld f(void);"), "type 'long double' is not supported");
        assert_eq!(err("typedef __int128 i128; int f(i128 x);"), "type '__int128' is not supported");
        assert!(err("typedef union u uu; int f(uu x);").starts_with("unions are not supported in extern"));
        // A callback's result is checked as a function's is, also in a struct's field.
        assert!(err("int f(union u (*cb)(void));").starts_with("a callback's result: unions are not supported"));
        assert_eq!(err("int f(long double (*cb)(int));"), "a callback's result: type 'long double' is not supported");
        assert!(err("struct ops { union u (*f)(void); }; int g(struct ops* o);").starts_with("a callback's result"));
    }

    fn one(text: &str) -> Sig {
        let v = parse_extern(text).unwrap().sigs;
        assert_eq!(v.len(), 1);
        v.into_iter().next().unwrap().0
    }

    fn err(text: &str) -> String {
        parse_extern(text).unwrap_err().message
    }

    #[test]
    fn accepts_common_prototypes() {
        let cos = one("double cos(double x);");
        assert_eq!((&*cos.name, cos.ret, cos.params.len()), ("cos", CType::F64, 1));
        assert_eq!(cos.params[0].ty, CType::F64);
        assert_eq!(cos.params[0].name.as_deref(), Some("x"));
        let v = one("const char* sqlite3_libversion(void);");
        assert_eq!((v.ret, v.params.len()), (CType::Str, 0));
        assert_eq!(&*v.ret_spelling, "const char*");
        let p = one("int pow2(int, unsigned long long);");
        assert_eq!(p.params[1].ty, CType::Int { size: 8, signed: false });
        assert!(p.params[0].name.is_none());
        assert_eq!(one("void* malloc(size_t n);").ret, CType::Ptr);
        assert_eq!(one("char const* getenv(const char* name);").ret, CType::Str);
        assert_eq!(one("char* strdup(const char* s);").ret, CType::Ptr, "non-const char* is opaque");
        assert_eq!(one("int f(FILE* f);").params[0].ty, CType::Ptr);
        assert_eq!(one("int f(struct sockaddr* a);").params[0].ty, CType::Ptr);
        assert_eq!(one("long f(void);").ret, CType::Int { size: LONG_SIZE, signed: true });
        assert_eq!(one("unsigned char f(void);").ret, CType::Int { size: 1, signed: false });
        assert_eq!(one("int f(int a[]);").params[0].ty, CType::Ptr);
        let m = one("int WINAPI MessageBoxA(HWND hWnd, LPCSTR text, LPCSTR caption, UINT type);");
        assert_eq!(m.params.iter().map(|p| p.ty).collect::<Vec<_>>(), vec![CType::Ptr, CType::Str, CType::Str, CType::Int { size: 4, signed: false }]);
        assert_eq!(one("__declspec(dllimport) int __cdecl f(void);").name.as_ref(), "f");
        assert_eq!(one("int __fastcall g(int a);").name.as_ref(), "g");
        assert_eq!(one("extern int f(); // comment\n/* block */").params.len(), 0);
        assert_eq!(parse_extern("int a(void); double b(double);").unwrap().sigs.len(), 2);
        assert_eq!(parse_extern("  // nothing\n").unwrap().sigs.len(), 0);
    }

    #[test]
    fn rejects_with_16_3_messages() {
        assert_eq!(
            err("struct point f(void);"),
            "struct point is declared without its fields, so it can only be pointed at: declare its fields, as in struct point { int x; int y; };"
        );
        assert_eq!(err("union u f(void);"), "unions are not supported in extern: pass a pointer to one, or wrap the function in a @c block");
        assert_eq!(err("struct s { int x : 3; };"), "bitfields are not supported in extern: pass a pointer to the struct, or wrap the function in a @c block");
        assert_eq!(err("int f(int a) { return a; }"), "a function's body can't be in extern: declare it, and define it in a @c block");
        assert_eq!(err("void f(int (*cb)(int, ...));"), "a callback can't take `...`");
        assert_eq!(err("struct s { struct t inner; };"), "field 'inner' has type struct t, which V2 can't lay out: declare its fields first, or make the field a pointer");
        assert_eq!(err("extern int errno;"), "only functions can be declared in extern");
        assert_eq!(err("SQLITE_API int sqlite3_open(const char* f, sqlite3** db);"), "unknown type 'SQLITE_API' — remove macros from copied declarations");
        assert_eq!(err("long double f(void);"), "type 'long double' is not supported");
        assert_eq!(err("wchar_t f(void);"), "type 'wchar_t' is not supported");
        assert_eq!(err("int a(void), b(void);"), "declare one function per declaration");
        assert_eq!(err("int& f(void);"), "cannot read this declaration");
        assert_eq!(err("int A::f(void);"), "cannot read this declaration");
        assert_eq!(err("int f(void); int f(void);"), "'f' is declared twice in this extern block");
        assert_eq!(err("double cos(double x)"), "expected `;` after the declaration");
    }

    #[test]
    fn single_heads() {
        assert_eq!(parse_definition_head("int mul(int a, int b)", Dialect::C).unwrap().params.len(), 2);
        assert!(parse_definition_head("int mul(int a, int b);", Dialect::C).is_ok());
        assert_eq!(parse_definition_head("int mul(int a) extra", Dialect::C).unwrap_err().message, "expected the end of the prototype");
    }

    #[test]
    fn error_offsets_point_at_the_token() {
        let text = "int f(void);\nint g(union u x);";
        let e = parse_extern(text).unwrap_err();
        assert_eq!(&text[e.lo..e.hi], "union u");
    }

    /// The text an error points at.
    fn at(text: &str) -> (String, String) {
        let e = parse_extern(text).unwrap_err();
        (e.message, text[e.lo..e.hi].to_string())
    }

    #[test]
    fn review_0_5_regressions() {
        // Unsupported types combined with other type words, in either order.
        assert_eq!(err("double _Complex f(void);"), "type '_Complex' is not supported");
        assert_eq!(err("_Complex double f(void);"), "type '_Complex' is not supported");
        assert_eq!(err("float _Complex f(void);"), "type '_Complex' is not supported");
        assert_eq!(err("unsigned __int128 f(void);"), "type '__int128' is not supported");
        assert_eq!(err("__int128 f(void);"), "type '__int128' is not supported");
        assert_eq!(err("double long f(void);"), "type 'long double' is not supported");
        assert_eq!(err("int f(long double x);"), "type 'long double' is not supported");
        assert_eq!(one("double _Complex* f(void);").ret, CType::Ptr, "a pointer to an unsupported type is opaque");
        // The 16.3 table rows.
        assert_eq!(at("int f(int a) { return a; }"), ("a function's body can't be in extern: declare it, and define it in a @c block".into(), "{".into()));
        assert_eq!(at("int f(a, b) int a; int b;"), ("cannot read this declaration".into(), "a".into()));
        assert_eq!(err("int f(a) { return a; }"), "cannot read this declaration");
        assert_eq!(err("int f(size_t) size_t a;"), "expected `;` after the declaration", "size_t is a type, not a K&R name");
        assert_eq!(err("int (WINAPI *f)(void);"), "only functions can be declared in extern");
        assert!(parse_extern("void f(int (__cdecl *cb)(int));").is_ok());
        assert_eq!(at("int SQLITE_STDCALL f(void);"), ("unknown type 'SQLITE_STDCALL' — remove macros from copied declarations".into(), "SQLITE_STDCALL".into()));
        assert_eq!(err("int SOME_MACRO x;"), "only functions can be declared in extern");
        // Type errors point at the type, not at ignored words before it.
        assert_eq!(at("extern struct point f(void);").1, "struct point");
        assert_eq!(one("static enum color f(void);").ret, CType::Int { size: 4, signed: true });
        assert_eq!(at("int f(int a, void);").1, "void");
        // Duplicates point at the name, with a note at the first.
        let text = "double cos(double x);\ndouble cos(double y);";
        let e = parse_extern(text).unwrap_err();
        assert_eq!((&text[e.lo..e.hi], e.lo), ("cos", 29));
        assert_eq!(e.note, Some(("first declared here".into(), 7, 10)));
        assert_eq!(parse_extern("int a(void); double b(double);").unwrap().sigs.iter().map(|(_, lo, hi)| (*lo, *hi)).collect::<Vec<_>>(), vec![(4, 5), (20, 21)]);
        // Empty heads.
        for p in ["", "   ", "/* x */", "// c"] {
            assert_eq!(parse_definition_head(p, Dialect::C).unwrap_err().message, "expected a C prototype, like \"int add(int a, int b)\"", "{p:?}");
        }
        assert_eq!(parse_definition_head("int f(int a) { return a; }", Dialect::C).unwrap_err().message, "structs are not supported in extern — wrap the function in a @c block");
    }

    #[test]
    fn rereview_0_5_regressions() {
        // Unnamed parameters are types, never a K&R list: a body gets the 16.3 `{` row.
        for text in ["int add(int, int) { return 0; }", "double sq(double) { }", "int f(size_t, int) { }", "static int g(int) { }"] {
            assert_eq!(at(text), ("a function's body can't be in extern: declare it, and define it in a @c block".into(), "{".into()), "{text}");
        }
        assert!(parse_extern("int f(int) __attribute__((pure));").is_ok());
        assert_eq!(err("int h(a, b) { return 1; }"), "cannot read this declaration", "a real K&R list");
        // A declaration without a function; a type alone declares the type.
        for (text, ty) in [("int;", "int"), ("int *;", "int")] {
            assert_eq!(at(text), ("only functions can be declared in extern".into(), ty.into()), "{text}");
        }
        for text in ["struct tm;", "union u;", "enum e;"] {
            assert!(parse_extern(text).unwrap().sigs.is_empty(), "{text}");
        }
        // An unknown pointee may be followed by ignored words before `*`.
        for text in [
            "FILE __cdecl *fopen(const char* path, const char* mode);",
            "FILE WINAPI *f(void);",
            "sqlite3 static *f(void);",
            "extern FILE __declspec(dllimport) *f(void);",
            "FILE __attribute__((x)) *f(void);",
            "void f(FILE __attribute__((unused)) *p);",
        ] {
            assert!(parse_extern(text).is_ok(), "{text}");
        }
        assert_eq!(&*one("FILE __cdecl *fopen(const char* path, const char* mode);").ret_spelling, "FILE*");
        // A qualified name is the 16.3 row, at the `::`.
        assert_eq!(at("std::string f(void);"), ("cannot read this declaration".into(), "::".into()));
    }

    #[test]
    fn cpp_dialect_heads() {
        let cpp = |t: &str| parse_definition_head(t, Dialect::Cpp);
        let g = cpp("std::string greet(const std::string& name)").unwrap();
        assert_eq!((g.ret, &*g.ret_spelling), (CType::OwnedStr, "std::string"));
        assert_eq!((g.params[0].ty, &*g.params[0].spelling, g.params[0].non_null), (CType::Str, "const std::string&", true));
        let r = cpp("std::string reversed(std::string s) noexcept").unwrap();
        assert_eq!((r.params[0].ty, r.params[0].non_null), (CType::Str, true));
        assert!(cpp("[[nodiscard]] int f(int a) noexcept(true) [[gnu::pure]]").is_ok());
        assert!(cpp("extern \"C\" int f(int a)").is_ok());
        assert_eq!(cpp("void f(std::string& s)").unwrap_err().message, "cannot read this declaration");
        assert_eq!(cpp("int f(int& x)").unwrap_err().message, "cannot read this declaration");
        assert_eq!(cpp("int A::f(void)").unwrap_err().message, "cannot read this declaration");
        // The C dialect has none of these.
        assert_eq!(parse_definition_head("std::string f(void)", Dialect::C).unwrap_err().message, "cannot read this declaration");
    }

    #[test]
    fn round2_0_5_regressions() {
        let cpp = |t: &str| parse_definition_head(t, Dialect::Cpp).unwrap_err();
        let at_cpp = |t: &str| {
            let e = cpp(t);
            (e.message, t[e.lo..e.hi].to_string())
        };
        // Definition heads use the 16.3 comma row too.
        assert_eq!(parse_definition_head("int a(void), b(void)", Dialect::C).unwrap_err().message, "declare one function per declaration");
        // A C++ trailer or an attribute after `)` is not a K&R declaration list.
        assert_eq!(cpp("int f(Foo) noexcept").message, "unknown type 'Foo' — remove macros from copied declarations");
        assert_eq!(err("int f(x) __attribute__((pure));"), "unknown type 'x' — remove macros from copied declarations");
        assert_eq!(err("int f(a) register int a;"), "cannot read this declaration");
        // References: only `const std::string&` reads.
        assert_eq!(at_cpp("void f(std::string&& s)"), ("cannot read this declaration".into(), "&".into()));
        assert_eq!(at_cpp("void f(const std::string&& s)"), ("cannot read this declaration".into(), "&".into()));
        assert_eq!(at_cpp("int f(const Foo& x)"), ("cannot read this declaration".into(), "&".into()));
        assert_eq!(at_cpp("Foo& f(void)"), ("cannot read this declaration".into(), "&".into()));
        assert!(parse_definition_head("int f(std::string const& s)", Dialect::Cpp).is_ok());
        // A type word after a complete type is never a name.
        assert_eq!(at("int double f(void);"), ("cannot read the type 'int double'".into(), "double".into()));
        assert_eq!(err("double float(void);"), "cannot read the type 'double float'");
        assert_eq!(err("int f(DWORD int);"), "cannot read the type 'DWORD int'");
        assert_eq!(err("unsigned size_t f(void);"), "cannot read the type 'unsigned size_t'");
        assert_eq!(err("int return(int x);"), "cannot read this declaration");
        assert_eq!(cpp("std::string int f(void)").message, "cannot read the type 'std::string int'");
        // `int...` and function-typed parameters get their own rows.
        assert_eq!(cpp("int f(int...)").message, "variadic functions (like printf) are not supported — wrap the call in a @c block");
        assert_eq!(cpp("int f(const char* fmt...)").message, "variadic functions (like printf) are not supported — wrap the call in a @c block");
        // A function-typed parameter is a function pointer.
        let q = one("void qsort(void* b, size_t n, size_t s, int compar(const void*, const void*));");
        assert!(matches!(&q.params[3].c, CTy::Ptr { to, .. } if matches!(**to, CTy::Func(_))));
    }

    #[test]
    fn spellings_are_the_type_as_written() {
        assert_eq!(&*one("WINUSERAPI HWND WINAPI FindWindowA(LPCSTR a, LPCSTR b);").ret_spelling, "HWND");
        assert_eq!(&*one("extern size_t strlen(const char *s);").ret_spelling, "size_t");
        assert_eq!(&*one("__declspec(dllimport) int __cdecl g(void);").ret_spelling, "int");
        assert_eq!(&*one("static inline sqlite3* open_it(void);").ret_spelling, "sqlite3*");
        assert_eq!(&*one("struct tm *localtime(const time_t *t);").ret_spelling, "struct tm*");
        let c = one("int connect(int s, const struct sockaddr *addr, unsigned int n);");
        assert_eq!(c.params.iter().map(|p| &*p.spelling).collect::<Vec<_>>(), vec!["int", "const struct sockaddr*", "unsigned int"]);
        let h = one("enum e *h(union u **x);");
        assert_eq!((&*h.ret_spelling, &*h.params[0].spelling), ("enum e*", "union u**"));
        assert_eq!(&*one("char const* getenv(const char* name);").ret_spelling, "char const*");
        assert_eq!(&*one("unsigned long long f(void);").ret_spelling, "unsigned long long");
    }

    #[test]
    fn structs_typedefs_and_layouts() {
        let b = parse_extern("struct pair { char tag; double value; int xs[3]; char name[5]; };\nstruct pair make(int n);\ntypedef struct { struct pair p; short s; } outer;\nouter wrap(outer o, outer* po);").unwrap();
        let make = &b.sigs[0].0;
        let CTy::Struct(def) = &make.ret_c else { panic!("{:?}", make.ret_c) };
        let offsets: Vec<(&str, usize)> = def.fields.iter().map(|f| (&*f.name, f.offset)).collect();
        assert_eq!(offsets, vec![("tag", 0), ("value", 8), ("xs", 16), ("name", 28)]);
        assert_eq!((def.size, def.align, make.ret), (40, 8, CType::Struct));
        let wrap = &b.sigs[1].0;
        let CTy::Struct(o) = &wrap.params[0].c else { panic!() };
        assert_eq!((o.size, &*o.fields[1].name, o.fields[1].offset), (48, "s", 40));
        assert_eq!(wrap.params[1].ty, CType::Ptr);
        assert!(matches!(&wrap.params[1].c, CTy::Ptr { to, konst: false } if matches!(**to, CTy::Struct(_))));
        assert_eq!(&*wrap.params[1].spelling, "outer*");
    }

    #[test]
    fn callbacks_and_variadics() {
        let q = one("void qsort(int* items, size_t n, size_t size, int (*compare)(const int*, const int*));");
        assert_eq!(&*q.params[3].spelling, "int (*)(const int*, const int*)");
        let CTy::Ptr { to, .. } = &q.params[3].c else { panic!() };
        let CTy::Func(f) = &**to else { panic!() };
        assert_eq!((f.params.len(), &f.ret), (2, &CTy::Int { size: 4, signed: true, plain_char: false }));
        assert!(matches!(&f.params[0].c, CTy::Ptr { konst: true, .. }));
        let p = one("int printf(const char* fmt, ...);");
        assert!(p.variadic && p.params.len() == 1);
        assert_eq!(err("int f(..., int x);"), "`...` must end the parameter list");
        // `const char**`: a pointer to `const char*`, which isn't const itself.
        let s = one("long strtol(const char* s, char** end, int base);");
        assert!(matches!(&s.params[1].c, CTy::Ptr { to, konst: false } if to.is_text_pointer()));
        assert!(!s.params[1].char_buffer, "a char** points at pointers, not at text a str could fill");
    }

    #[test]
    fn headers_skip_what_cant_be_read() {
        let header = r#"# 1 "/usr/include/x.h"
typedef unsigned long size_t;
typedef struct _IO_FILE FILE;
extern FILE *stdin;
typedef __builtin_va_list va_list;
extern int vprintf (const char *__restrict __format, va_list __arg);
extern int printf (const char *__restrict __format, ...) __attribute__ ((__nonnull__ (1)));
extern int fscanf (FILE *__restrict __stream, const char *__restrict __format, ...) __asm__ ("" "__isoc99_fscanf") ;
static __inline__ int twice (int x) { return 2 * x; }
union u { int a; float b; };
extern union u pick (void);
union u *pick_ptr (void);
typedef struct { int quot; int rem; } div_t;
extern div_t div (int __numer, int __denom) __attribute__ ((__const__));
extern int printf (const char *, ...);
typedef int (*sqlite3_callback)(void*,int,char**, char**);
int sqlite3_exec(struct sqlite3*, const char *sql, sqlite3_callback cb, void *, char **errmsg);
_Static_assert (1, "x");
"#;
        let (found, own) = parse_with_header(header, "#include <x.h>\ndiv_t again(div_t d);").unwrap();
        let names: Vec<&str> = found.iter().map(|s| &*s.name).collect();
        assert_eq!(names, vec!["printf", "fscanf", "pick_ptr", "div", "sqlite3_exec"]);
        let fscanf = &found[1];
        assert_eq!(fscanf.symbol(), "__isoc99_fscanf");
        assert!(matches!(&found[3].ret_c, CTy::Struct(_)), "a typedef of an anonymous struct");
        assert!(matches!(&found[4].params[2].c, CTy::Ptr { to, .. } if matches!(**to, CTy::Func(_))), "a function-pointer typedef");
        assert_eq!((own.len(), &*own[0].0.name), (1, "again"));
        assert!(matches!(&own[0].0.ret_c, CTy::Struct(_)), "the body sees the header's typedef");
        assert_eq!(parse_extern("#include <x.h>\nint f(void);").unwrap().preproc, vec!["#include <x.h>".to_string()]);
    }
}
