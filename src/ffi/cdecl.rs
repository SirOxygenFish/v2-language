//! The C declaration parser (INTERNALS 16.3).
//!
//! Reads `extern` bodies (a list of prototypes) at parse time, headers (16.11) and the definition
//! heads of compiled blocks (15.3). Errors carry byte offsets into the text; the caller turns them
//! into `SyntaxError` spans. The C++ dialect, for `@cpp` definition heads, adds `std::string`,
//! `const std::string&`, `[[…]]`, `noexcept` and `extern "C"`.

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use super::types::{CTy, CType, FnTy, Later, Param, Sig, StructDef};
use crate::runtime::error::did_you_mean;
use crate::runtime::value::Value;

/// A declaration V2 can't read, at bytes `lo..hi` of the text, with an optional note.
#[derive(Debug, PartialEq)]
pub struct CdeclError {
    pub message: String,
    pub lo: usize,
    pub hi: usize,
    pub note: Option<(String, usize, usize)>,
    /// Its own hint, where the one about C declarations doesn't help.
    pub hint: Option<String>,
    /// About a struct or an enum that V2 can't lay out: a pointer to it can be taken all the same.
    by_pointer: bool,
}

impl CdeclError {
    fn new(message: impl Into<String>, lo: usize, hi: usize) -> CdeclError {
        CdeclError { message: message.into(), lo, hi, note: None, hint: None, by_pointer: false }
    }

    fn by_pointer(self) -> CdeclError {
        CdeclError { by_pointer: true, ..self }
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
    pub constants: Constants,
}

/// The constants of an `extern`, for its name (16.11).
pub(crate) type Constants = Vec<(Rc<str>, Value)>;

/// Every declaration of an `extern` body: prototypes (each ends with `;`), struct, union and enum
/// definitions, typedefs (16.3).
pub fn parse_extern(text: &str) -> Result<ExternBody, CdeclError> {
    let toks = tokenize(text);
    if let Some(e) = no_directive(text, &toks) {
        return Err(e);
    }
    let preproc: Vec<String> = toks.iter().filter(|t| t.kind == CT::Preproc).map(|t| text[t.lo..t.hi].to_string()).collect();
    if !preproc.is_empty() {
        return Ok(ExternBody { preproc, ..ExternBody::default() });
    }
    let mut p = P::with_mode(text, Mode::Extern, Tables::default());
    Ok(ExternBody { sigs: p.extern_items()?, preproc, constants: constants(p.tables, BTreeMap::new()) })
}

/// The words that a preprocessor line can start with, gcc's and clang's own too.
const DIRECTIVES: &[&str] = &[
    "include", "define", "undef", "if", "ifdef", "ifndef", "elif", "elifdef", "elifndef", "else", "endif", "error", "warning", "pragma", "line", "embed",
    "include_next", "import", "ident", "sccs", "assert", "unassert",
];

/// The word after the `#` that `line` starts with: `include`, or nothing.
pub fn directive(line: &str) -> &str {
    let rest = line[1..].trim_start();
    &rest[..rest.find(|c: char| !(c == '_' || c.is_alphanumeric())).unwrap_or(rest.len())]
}

/// A `#` that starts no line of C's: Python's comment `# the cosine`, or a slip in `#include`. Not after
/// an `#if`, which can leave out any text.
fn no_directive(text: &str, toks: &[Tok<'_>]) -> Option<CdeclError> {
    for t in toks.iter().filter(|t| matches!(t.kind, CT::Preproc | CT::Punct('#'))) {
        let line = text[t.lo..].split('\n').next().unwrap_or("#");
        let (word, rest) = (directive(line), line[1..].trim_start());
        match word {
            "if" | "ifdef" | "ifndef" => return None,
            // A `#` alone, one with C's comment after it, and the compiler's `# 12 "file.h"`.
            _ if DIRECTIVES.contains(&word) || rest.is_empty() || rest.starts_with("/*") || rest.starts_with("//") => continue,
            _ if word.parse::<u32>().is_ok() && matches!(rest[word.len()..].trim_start().chars().next(), None | Some('"')) => continue,
            _ => {}
        }
        let named = word.starts_with(|c: char| c == '_' || c.is_alphabetic());
        let comments = "comments start with //, in an extern body too";
        let hint = match did_you_mean(word, DIRECTIVES.iter().copied()).filter(|_| named && line[1..].starts_with(word)) {
            Some(near) => format!("did you mean '#{near}'? ({comments})"),
            None => comments.into(),
        };
        let message = if named { format!("C has no directive `#{word}`") } else { "unexpected character '#'".into() };
        return Some(CdeclError { hint: Some(hint), ..CdeclError::new(message, t.lo, t.lo + 1) });
    }
    None
}

/// A body with `#include` lines, read once the headers are (16.11): the headers' functions (what
/// V2 can't read is skipped, a name declared again keeps its first declaration), then the body's
/// own declarations, read as `parse_extern` reads them with the headers' types known; and the constants.
pub fn parse_with_header(header: &str, body: &str) -> Result<(Vec<Sig>, Vec<Located>, Constants), CdeclError> {
    let (header, defines) = header.split_at(header.find("#define ").unwrap_or(header.len()));
    let mut h = P::with_mode(header, Mode::Header, Tables::default());
    let found = h.header_items();
    // The numbers first: an array's size may be one.
    let mut values = BTreeMap::new();
    let rest = h.values(defines.lines().collect(), &mut values);
    h.tables.enumerators.extend(values.iter().filter_map(|(name, v)| if let Value::Int(n) = v { Some((name.clone(), i128::from(*n))) } else { None }));
    let mut b = P::with_mode(body, Mode::Extern, std::mem::take(&mut h.tables));
    let mut own = b.extern_items()?;
    // A function the header gave a symbol (`__asm__`) keeps it when the body declares it again.
    for (sig, ..) in own.iter_mut().filter(|(s, ..)| s.link.is_none()) {
        sig.link = found.iter().find(|h| h.name == sig.name).and_then(|h| h.link.clone());
    }
    // (What is left may need the body's enumerators.)
    b.values(rest, &mut values);
    Ok((found, own, constants(b.tables, values)))
}

/// The enumerators of `tables`, and `values`, which hide them, in the order of their names.
fn constants(tables: Tables, values: BTreeMap<Rc<str>, Value>) -> Constants {
    let mut found: BTreeMap<Rc<str>, Value> = tables.enumerators.iter().filter_map(|(name, n)| Some((name.clone(), Value::Int(i64::try_from(*n).ok()?)))).collect();
    found.extend(values);
    found.into_iter().collect()
}

/// A compiled C/C++ definition head with 16.8's types (15.3): read as an `extern` declaration,
/// with the typedefs, structs and enums of `before` (the body above it, read in header mode), but
/// those named in `unlike`, which are others for the compiler (15.4). Each parameter keeps its
/// declaration as written with `@` for its name (`Param.decl`).
pub fn parse_rich_head(before: &str, head: &str, dialect: Dialect, unlike: &[String]) -> Result<Sig, String> {
    let cpp = dialect == Dialect::Cpp;
    let mut h = P::with_mode_in(before, Mode::Header, Tables { unlike: unlike.to_vec(), ..Tables::default() }, cpp);
    h.header_items();
    let mut p = P::with_mode_in(head, Mode::Extern, std::mem::take(&mut h.tables), cpp);
    p.decls = true;
    p.rich_head().map_err(|e| e.message)
}

/// A compiled C/C++ definition head by itself, for a plain signature (15.3): what needs the body's
/// types is `parse_rich_head`'s. No parameter keeps its declaration, so the shim is the plain one.
pub fn parse_definition_head(text: &str, dialect: Dialect) -> Result<Sig, CdeclError> {
    P::with_mode_in(text, Mode::Head, Tables::default(), dialect == Dialect::Cpp).rich_head()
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

/// The index after the group that opens at `open`, counting only its own brackets, `o` and `c`;
/// `None` when it never closes.
pub(crate) fn group_after(toks: &[Tok<'_>], open: usize, o: char, c: char) -> Option<usize> {
    let mut depth = 0usize;
    for (i, t) in toks.iter().enumerate().skip(open) {
        match t.kind {
            CT::Punct(p) if p == o => depth += 1,
            CT::Punct(p) if p == c => {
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

/// `toks` without each C++ `extern "C" {` and the `}` it ends with: what is in it stands on the
/// text's own level.
pub(crate) fn without_linkage(mut toks: Vec<Tok<'_>>) -> Vec<Tok<'_>> {
    while let Some(i) = toks.windows(3).position(|w| matches!((w[0].kind, w[1].kind, w[2].kind), (CT::Ident("extern"), CT::Literal, CT::Punct('{')))) {
        if let Some(end) = group_after(&toks, i + 2, '{', '}') {
            toks.remove(end - 1);
        }
        toks.drain(i..i + 3);
    }
    toks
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
    /// An unknown identifier: valid only before `*`.
    Opaque(String),
    /// C++ `std::string` or `std::string_view`.
    CppString,
    /// C++ `std::vector`, of these.
    CppVector(CTy),
    Unsupported(String),
    /// `extern` and headers (16.8): a typedef's type, or a struct defined here.
    Named(CTy),
    /// `struct tm` or `union u` without fields here: its definition if one was read, else opaque.
    Tag(&'static str, Rc<str>),
}

/// How a text is read (16.3): a compiled block's definition head by itself, an `extern` body (and
/// a rich head), or the output of the C preprocessor for `#include` (16.11), where what V2 can't
/// read is skipped.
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
    /// Tags and typedefs whose definition V2 can't follow, with why: a use by value says so.
    refused: HashMap<Rc<str>, String>,
    /// Those that the compiler has otherwise than the text says (15.4).
    unlike: Vec<String>,
    /// The names that C++'s `using std::string;` brings in, `*` for `using namespace std;`.
    using: Vec<String>,
    /// The block's own names for types of C++'s library (`using Row = std::vector<double>;`), as `specs` reads those.
    library: HashMap<Rc<str>, (Base, String)>,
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
    format!("{name} has several definitions (under #if and #else, or in two structs), so V2 can't tell which one C builds: define it once")
}

/// Why a struct with a preprocessor line among its fields is refused.
const CUT: &str = "this struct has an #if or #include among its fields, which V2 can't follow: pass a pointer to it, or wrap the function in a @c block";
/// Why a type in `Tables::unlike` is refused.
pub(crate) const UNLIKE: &str = "for the compiler it is another type than V2 reads here (a macro, an #if or a header changes it)";

/// The names in a type's spelling, unless they are all C's own: `word` of `const word*`, `struct s` of `struct s*`.
pub(crate) fn own_name(spelling: &str) -> Option<String> {
    let words: Vec<&str> = spelling.split(|c: char| !c.is_alphanumeric() && c != '_').filter(|w| !w.is_empty() && !QUALS.contains(w)).collect();
    let own = |w: &&str| !type_word(w) && !w.starts_with(|c: char| c.is_ascii_digit());
    words.iter().any(own).then(|| words.join(" "))
}

/// `char`, as written.
const CHAR: CTy = CTy::Int { size: 1, signed: true, plain_char: true };

/// `std::vector<int>` of `const std::vector<int>&`.
pub(crate) fn vector_type(spelling: &str) -> &str {
    spelling.find("std::vector").zip(spelling.rfind('>')).map_or(spelling, |(lo, hi)| &spelling[lo..=hi])
}

/// C++'s `using N = T;` as `typedef T N;`, and `class N { … }` as `struct N { private: … }`.
fn as_in_c(mut toks: Vec<Tok<'_>>, cpp: bool) -> Vec<Tok<'_>> {
    let mut i = 0;
    while cpp && i < toks.len() {
        let kind = |k: usize| toks.get(k).map(|t| t.kind);
        match (kind(i), kind(i + 1), kind(i + 2)) {
            (Some(CT::Ident("using")), Some(CT::Ident(_)), Some(CT::Punct('='))) => {
                // The name goes before the first `[` or `(` that no `<…>` has, `double N[3]`, after the `*` of `int (*N)(int)`.
                let mut angles = 0;
                let mut at = i + 3;
                while !matches!(kind(at), None | Some(CT::Punct(';'))) && !(angles == 0 && matches!(kind(at), Some(CT::Punct('[' | '(')))) {
                    angles += i32::from(kind(at) == Some(CT::Punct('<'))) - i32::from(kind(at) == Some(CT::Punct('>')));
                    at += 1;
                }
                let star = (kind(at), kind(at + 1)) == (Some(CT::Punct('(')), Some(CT::Punct('*')));
                let name = toks[i + 1];
                toks.insert(at + if star { 2 } else { 0 }, name);
                toks.drain(i + 1..i + 3);
                toks[i].kind = CT::Ident("typedef");
            }
            // (Not `enum class`, nor a template's parameter.)
            (Some(CT::Ident("class")), Some(CT::Ident(_)), _) if !matches!(i.checked_sub(1).and_then(kind), Some(CT::Ident("enum") | CT::Punct('<' | ','))) => {
                let body = (i..toks.len()).find(|&k| matches!(toks[k].kind, CT::Punct('{' | ';' | '(' | ')'))).filter(|&k| toks[k].kind == CT::Punct('{'));
                if let Some(k) = body {
                    let hidden = [CT::Ident("private"), CT::Punct(':')].map(|kind| Tok { kind, ..toks[k] });
                    toks.splice(k + 1..k + 1, hidden);
                }
                toks[i].kind = CT::Ident("struct");
            }
            _ => {}
        }
        i += 1;
    }
    toks
}

/// The name and the value of a `#define MAX 32`, from its line after the `#`: an array's size may be one.
fn number_macro(line: &str) -> Option<(&str, i128)> {
    let mut words = line.strip_prefix("define")?.split_whitespace();
    let (name, n) = (words.next()?, words.next()?);
    let last = words.next().is_none_or(|w| w.starts_with("//") || w.starts_with("/*"));
    let n = int_literal(n.trim_matches(['(', ')']))?;
    last.then_some((name, n as i128))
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
        "int64_t" | "ssize_t" | "intptr_t" | "ptrdiff_t" | "intmax_t" => int(8, true),
        "uint64_t" | "size_t" | "uintptr_t" | "uintmax_t" => int(8, false),
        _ => None,
    }
}

/// The names of `<sys/types.h>` and `<time.h>` that man pages write, as Linux on x86-64 has them.
fn system_type(name: &str) -> Option<Base> {
    typedef(match name {
        "time_t" | "off_t" | "clock_t" => "int64_t",
        "pid_t" | "clockid_t" => "int32_t",
        "uid_t" | "gid_t" | "mode_t" | "socklen_t" => "uint32_t",
        _ => return None,
    })
}

const QUALS: &[&str] = &["const", "volatile", "restrict", "__restrict", "__restrict__"];
pub(crate) const CALLCONV: &[&str] = &["__cdecl", "_cdecl", "__stdcall", "_stdcall", "__fastcall", "_fastcall", "WINAPI", "WINAPIV", "APIENTRY", "CALLBACK"];
const IGNORED: &[&str] = &[
    "extern", "static", "inline", "__inline", "__inline__", "__extension__", "_Noreturn", "__noreturn__",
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
    /// The tokens that an `#include` line comes before, or where a part of an `#if` starts or ends.
    cuts: Vec<usize>,
    /// Reading a typedef: V2's own typedef names are names it can give.
    naming: bool,
    /// A rich head's parameters keep their declarations (`Param.decl`).
    decls: bool,
    /// The declarator just read is a C++ reference, and whether to a constant.
    reference: Option<bool>,
    /// A parameter's declarator comes next: its array is a pointer, whatever its size.
    decays: bool,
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

/// A C keyword that is part of a type. (A header's typedef names `size_t` and the like again: 16.8.)
fn keyword_type(w: &str) -> bool {
    INT_WORDS.contains(&w) || QUALS.contains(&w) || UNSUPPORTED.contains(&w) || matches!(w, "void" | "bool" | "_Bool" | "float" | "double" | "struct" | "union" | "enum")
}

impl<'a> P<'a> {
    /// An `extern` body or a header: preprocessor lines (a header's line markers) dropped, but
    /// what `#pragma pack` lines set kept.
    fn with_mode(src: &'a str, mode: Mode, tables: Tables) -> P<'a> {
        P::with_mode_in(src, mode, tables, false)
    }

    /// `with_mode`, in the C++ dialect when `cpp`.
    fn with_mode_in(src: &'a str, mode: Mode, tables: Tables, cpp: bool) -> P<'a> {
        let (mut toks, mut tables) = (Vec::new(), tables);
        let (mut packs, mut cuts, mut ifs) = (Vec::new(), Vec::new(), Vec::new());
        let (mut now, mut saved): (Option<usize>, Vec<Option<usize>>) = (None, Vec::new());
        for t in as_in_c(without_linkage(tokenize_in(src, cpp)), cpp) {
            if t.kind != CT::Preproc {
                toks.push(t);
                continue;
            }
            let line = &src[t.lo..t.hi];
            let (word, mut here) = (line[1..].trim_start(), toks.len());
            if word.starts_with("include") {
                cuts.push(here);
            }
            // (An `extern`'s come from the preprocessor, which follows `#if`: but one that the body gives another value
            // has none for an array's size.)
            if mode == Mode::Extern {
                word.strip_prefix("undef").map(|name| tables.enumerators.remove(name.split_whitespace().next().unwrap_or("")));
            } else if let Some((name, n)) = number_macro(word) {
                tables.enumerators.insert(name.into(), n);
            }
            // Each part of an `#if` that has something of the text in it, from where to where. Of the parts of a block's
            // that each open or close a brace of what follows, the first counts (the compiler checks what V2 reads).
            let (mut uneven, ends) = (false, word.starts_with("el") || word.starts_with("endif"));
            if let Some((from, before)) = ends.then(|| ifs.pop()).flatten() {
                let braces = |c: char| toks[from..].iter().filter(|t| t.kind == CT::Punct(c)).count();
                uneven = mode != Mode::Extern && braces('{') != braces('}');
                if uneven && before {
                    toks.truncate(from);
                    here = from;
                }
                uneven |= before;
                if from < here {
                    cuts.extend([from, here]);
                }
            }
            if word.starts_with("el") || word.starts_with("if") {
                ifs.push((here, uneven));
            }
            let Some(args) = pragma_pack(line) else { continue };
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
        P { src, toks, pos: 0, cpp, mode, tables, packs, cuts, naming: false, decls: false, reference: None, decays: false }
    }

    /// A compiled definition head (15.3): `specs declarator` and nothing after but attributes and
    /// C++'s `noexcept`; C++'s `std::string` as 15.3's table has it.
    fn rich_head(&mut self) -> Result<Sig, CdeclError> {
        // `template <…>`; in C, `template` can be a type's name.
        if matches!((self.peek(), self.peek_at(1)), (Some(CT::Ident("template")), Some(CT::Punct('<')))) {
            return Err(self.err_here("its signature cannot be read"));
        }
        self.trailing_result();
        let specs = self.specs()?;
        let base = self.base_cty(&specs);
        // (A reference to a result is the result: V2 copies it.)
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
        let itself = f.ret == base;
        let (ret, ret_c) = match &specs.base {
            Base::CppString if itself && specs.spelling.contains("_view") => {
                return Err(CdeclError::new("the result: its text may be gone by then: return a std::string", specs.lo, specs.hi));
            }
            _ if specs.spelling.contains("std::function<") => return Err(CdeclError::new("the result: a std::function is not supported", specs.lo, specs.hi)),
            Base::CppString if itself => (CType::OwnedStr, CTy::Ptr { to: Rc::new(CHAR), konst: false }),
            Base::CppVector(item) if itself => {
                // (An enum's values stay numbers.)
                let of_enum = self.tables.enums.keys().any(|e| vector_type(&specs.spelling) == format!("std::vector<{e}>"));
                (CType::Ptr, CTy::Ptr { to: Rc::new(item.clone()), konst: !of_enum })
            }
            _ => (value_type(&f.ret, true).map_err(|m| CdeclError::new(format!("the result: {}", self.refused_why(&f.ret, m)), specs.lo, specs.hi))?, settle(f.ret.clone())),
        };
        let ret_slice = itself && matches!(specs.base, Base::CppVector(_));
        for (i, p) in f.params.iter().enumerate() {
            if self.decls && matches!(p.ty, CType::Ptr | CType::Struct) && p.decl.is_none() && !p.slice {
                return Err(CdeclError::new(format!("name parameter {} to export it", i + 1), lo, hi));
            }
        }
        Ok(Sig { name, ret, ret_spelling: spell(&specs, &base, &f.ret).into(), params: f.params.clone(), ret_c, variadic: false, link: None, ret_slice })
    }

    /// `auto f(…) -> T`, a head by itself, as `T f(…)`.
    fn trailing_result(&mut self) {
        let Some(auto) = self.toks.iter().position(|t| t.kind == CT::Ident("auto")).filter(|_| self.cpp) else { return };
        let open = self.toks.iter().position(|t| t.kind == CT::Punct('('));
        let Some(end) = open.and_then(|k| group_after(&self.toks, k, '(', ')')) else { return };
        if let Some(arrow) = (end..self.toks.len()).find(|&k| self.kind_at(k) == Some(CT::Punct('-')) && self.kind_at(k + 1) == Some(CT::Punct('>'))) {
            let result = self.toks.split_off(arrow);
            self.toks.splice(auto..=auto, result.into_iter().skip(2));
        }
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
                    k = self.past_attribute(k + 1).unwrap_or(end);
                    continue;
                }
                _ if self.cpp_attribute_at(k) => {
                    k = group_after(&self.toks[..end], k, '[', ']').unwrap_or(end);
                    continue;
                }
                _ if Some(t.lo) == name => {
                    named = true;
                    match self.kind_at(k + 1).filter(|_| k + 1 < end && !self.cpp_attribute_at(k + 1)) {
                        // `T x[N]` decays to `T (*x)`, `T x[][2]` to `T (*x)[2]`.
                        Some(CT::Punct('[')) => {
                            out.push("( * @ )");
                            k = group_after(&self.toks[..end], k + 1, '[', ']').unwrap_or(end) - 1;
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

    /// `__attribute__((…))` or `__declspec(…)` with the cursor past its word, or C++'s `[[…]]` at
    /// the cursor: skipped, unless it changes how a type is laid out (`packed`, `aligned`, `mode`,
    /// `vector_size`), which `extern` can't follow (16.8), or, in `[[…]]`, how it is called.
    fn attribute(&mut self) -> Result<(), CdeclError> {
        let cpp = self.cpp_attribute_at(self.pos);
        let start = if cpp { self.pos } else { self.pos.saturating_sub(1) };
        if cpp {
            self.skip_attribute()?;
        } else {
            self.skip_parens()?;
        }
        for t in &self.toks[start..self.pos] {
            let CT::Ident(w) = t.kind else { continue };
            let bare = w.trim_start_matches("__").trim_end_matches("__");
            let what = match bare {
                "packed" | "aligned" | "align" | "mode" | "vector_size" | "scalar_storage_order" => "the type is laid out, which V2 can't follow: pass a pointer to it",
                // `__attribute__((ms_abi))` can be an exported function's own: its compiler follows it.
                "ms_abi" if cpp => "the function is called, which V2 can't follow",
                _ => continue,
            };
            let (lo, hi) = (self.toks[start].lo, self.toks[self.pos - 1].hi);
            return Err(CdeclError::new(format!("'{bare}' changes how {what}, or wrap the function in a @c block"), lo, hi).by_pointer());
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

    /// `message`, about what should stand before token `k`: shown at that token, or, where a line ends before it, at the
    /// end of what precedes it.
    fn missing(&self, k: usize, message: String) -> CdeclError {
        let end = self.toks[k - 1].hi;
        match self.toks.get(k) {
            Some(t) if !self.src[end..t.lo].contains('\n') => CdeclError::new(message, t.lo, t.hi),
            _ => CdeclError::new(message, end, end),
        }
    }

    /// What ends without its `;` at the cursor. (A `const` or an `extern` before the cursor was read as the declarator's
    /// own, but starts the next declaration.)
    fn no_semicolon(&self, what: &str) -> CdeclError {
        let mut k = self.pos;
        while matches!(self.kind_at(k - 1), Some(CT::Ident(w)) if QUALS.contains(&w) || IGNORED.contains(&w)) {
            k -= 1;
        }
        self.missing(k, format!("expected `;` after the {what}"))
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
        match self.toks[i].kind {
            CT::Ident("typedef") | CT::Punct('{') | CT::Punct('&') | CT::ColonColon | CT::Preproc => Err(self.err_tok(i, "cannot read this declaration")),
            _ => Ok(()),
        }
    }

    /// After `__declspec` / `__attribute__` at `k`: the index past its parenthesized group.
    fn past_attribute(&self, k: usize) -> Option<usize> {
        if !matches!(self.kind_at(k), Some(CT::Punct('('))) {
            return None;
        }
        group_after(&self.toks, k, '(', ')')
    }

    /// Whether `*` comes next, past qualifiers, ignored words and attribute groups: an unknown
    /// name is a valid pointee only there (16.3).
    fn star_follows(&self, mut k: usize) -> bool {
        loop {
            match self.kind_at(k) {
                Some(CT::Ident("__declspec" | "__attribute__")) => match self.past_attribute(k + 1) {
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

    /// Past the bracket group that opens at the cursor; `false`, at the end of the text, for one
    /// that never closes.
    fn skip_group(&mut self, o: char, c: char) -> bool {
        let end = group_after(&self.toks, self.pos, o, c);
        self.pos = end.unwrap_or(self.toks.len());
        end.is_some()
    }

    /// Whether an attribute of C++ or C23, `[[…]]`, starts at token `i`.
    fn cpp_attribute_at(&self, i: usize) -> bool {
        matches!((self.kind_at(i), self.kind_at(i + 1)), (Some(CT::Punct('[')), Some(CT::Punct('['))))
    }

    /// C++ `[[…]]` at the cursor: skip it.
    fn skip_attribute(&mut self) -> Result<(), CdeclError> {
        let start = self.pos;
        if !self.skip_group('[', ']') {
            return Err(self.err_tok(start, "cannot read this declaration"));
        }
        Ok(())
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
                _ if self.cpp_attribute_at(self.pos) => self.skip_attribute()?,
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

    /// Qualifiers, ignored words and exactly one base type.
    fn specs(&mut self) -> Result<Specs, CdeclError> {
        // A parameter, after `(` or `,`, is what C lets be `register`.
        let param = self.pos > 0 && matches!(self.toks[self.pos - 1].kind, CT::Punct('(' | ','));
        let mut is_const = false;
        let mut words: Vec<&str> = Vec::new();
        let mut base: Option<Base> = None;
        // The qualifiers and type words as written, and the bytes of the type words.
        let mut spelled: Vec<&str> = Vec::new();
        let mut span: Option<(usize, usize)> = None;
        let mut reference = false;
        // A type of C++'s library, with its `std::`: `<>` in `spelled`.
        let mut library = String::new();
        while let Some(kind) = self.peek() {
            let t = self.toks[self.pos];
            if self.cpp_attribute_at(self.pos) {
                self.skip_attribute()?;
                continue;
            }
            if self.cpp {
                match kind {
                    CT::Punct('&') if matches!(self.peek_at(1), Some(CT::Punct('&'))) => {}
                    CT::Punct('&') if !is_const && library.starts_with("std::function") => return Err(self.err_tok(self.pos, "take the std::function as const")),
                    // `const std::string&`, `std::vector<T>&`
                    CT::Punct('&') if matches!(base, Some(Base::CppString | Base::CppVector(_))) => {
                        if !is_const && (matches!(base, Some(Base::CppString)) || library.ends_with("string>")) {
                            return Err(self.err_tok(self.pos, "V2's texts can't change: take it as const, and return the new one"));
                        }
                        reference = true;
                        span = span.map(|(lo, _)| (lo, t.hi));
                        self.pos += 1;
                        break;
                    }
                    // Another type's is the declarator's.
                    CT::Punct('&') if self.decls && (base.is_some() || !words.is_empty()) => break,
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
            if IGNORED.contains(&w) || CALLCONV.contains(&w) || param && w == "register" || self.cpp && w == "constexpr" {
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
                    return Err(self.err_tok(self.pos, format!("cannot read the type '{}'", all.join(" ").replacen("<>", &library, 1))));
                }
                break; // the declarator's name
            } else {
                base = Some(match w {
                    "void" => Base::Void,
                    "bool" | "_Bool" => Base::Bool,
                    "float" => Base::F32,
                    "double" => Base::F64,
                    "struct" | "union" | "enum" => {
                        let kind: &'static str = match w {
                            "struct" => "struct",
                            "union" => "union",
                            _ => "enum",
                        };
                        self.pos += 1;
                        // C23's `enum e : unsigned char { … }`: the enum's own integer type. C++'s `enum class` has an int.
                        let mut fixed = None;
                        if self.cpp && w == "enum" && matches!(self.peek(), Some(CT::Ident("class" | "struct"))) {
                            self.pos += 1;
                            fixed = Some(CTy::Int { size: 4, signed: true, plain_char: false });
                        }
                        // Attributes before the tag: `struct __attribute__((packed)) s`, `enum [[nodiscard]] e`.
                        let own = self.attributes();
                        let tag = match self.peek() {
                            Some(CT::Ident(tag)) if !C_KEYWORDS.contains(&tag) => {
                                self.pos += 1;
                                Some(tag)
                            }
                            _ => None,
                        };
                        // In C++ the tag is the type's name from here on, between its own braces too.
                        if let Some(tag) = tag.filter(|_| self.cpp && kind == "struct") {
                            self.later(tag);
                        }
                        spelled.push(w);
                        let hi = self.toks[self.pos.saturating_sub(1)].hi;
                        // A head by itself defines no type: `:` and `{` are refused below.
                        let defines = self.mode != Mode::Head;
                        if defines && kind == "enum" && matches!(self.peek(), Some(CT::Punct(':'))) {
                            self.pos += 1;
                            let t = self.enum_type()?;
                            if let Some(tag) = tag {
                                self.tables.enums.insert(tag.into(), Some(t.clone()));
                            }
                            fixed = Some(t);
                        }
                        if defines && matches!(self.peek(), Some(CT::Punct('{'))) {
                            let ty = self.body(kind, tag, own, fixed)?;
                            spelled.push(tag.unwrap_or("{…}"));
                            span = Some((span.map_or(t.lo, |s| s.0), self.toks[self.pos - 1].hi));
                            base = Some(Base::Named(ty));
                            continue;
                        }
                        own?;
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
                    w if self.tables.several.contains(format!("type '{w}'").as_str()) => {
                        return Err(self.err_tok(self.pos, several(&format!("type '{w}'"))));
                    }
                    w if self.tables.typedefs.contains_key(w) => {
                        let (t, konst) = self.tables.typedefs[w].clone();
                        is_const |= konst;
                        Base::Named(t)
                    }
                    w => match typedef(w) {
                        Some(b) => b,
                        // In C++ a struct's or an enum's tag is a type's name too (15.3).
                        None if self.cpp && ["struct", "enum"].iter().any(|k| self.tables.several.contains(format!("{k} {w}").as_str())) => {
                            return Err(self.err_tok(self.pos, several(&format!("type '{w}'"))));
                        }
                        None if self.cpp && self.tables.structs.contains_key(w) => Base::Named(CTy::Struct(self.tables.structs[w].clone())),
                        None if self.cpp && self.tables.later.contains_key(w) && !self.tables.refused.contains_key(format!("struct {w}").as_str()) => Base::Tag("struct", w.into()),
                        None if self.cpp && matches!(self.tables.enums.get(w), Some(Some(_))) => Base::Named(self.tables.enums[w].clone().expect("matched")),
                        None if self.tables.library.contains_key(w) || self.std_type(w).is_some() => {
                            let (b, text) = match self.tables.library.get(w) {
                                Some(own) => own.clone(),
                                None => {
                                    let (name, at) = self.std_type(w).expect("just asked");
                                    self.pos = at;
                                    match name {
                                        "string" | "string_view" => (Base::CppString, format!("std::{name}")),
                                        "vector" | "function" => self.template_arg(name)?,
                                        _ if typedef(name).is_some() => continue, // `std::size_t`: C's own
                                        _ => return Err(self.err_tok(at, format!("type 'std::{name}' is not supported"))),
                                    }
                                }
                            };
                            self.pos += 1;
                            spelled.push("<>");
                            span = Some((span.map_or(t.lo, |s| s.0), self.toks[self.pos - 1].hi));
                            (base, library) = (Some(b), text);
                            continue;
                        }
                        // A qualified name (16.3).
                        None if matches!(self.kind_at(self.pos + 1), Some(CT::ColonColon)) => return Err(self.err_tok(self.pos + 1, "cannot read this declaration")),
                        None if self.cpp && w == "auto" => return Err(self.err_tok(self.pos, "V2 can't see which type auto is: write it out")),
                        // (A head by itself doesn't know the block's own types.)
                        None if self.mode != Mode::Head && !self.tables.refused.contains_key(w) && system_type(w).is_some() => system_type(w).expect("matched"),
                        // An unknown name is a valid pointee only before `*`, and before a rich head's `&`.
                        None if self.star_follows(self.pos + 1) || self.decls && self.cpp && self.amp_follows(self.pos + 1) => Base::Opaque(w.into()),
                        // A C++ reference to it elsewhere.
                        None if self.cpp && self.amp_follows(self.pos + 1) => {
                            let mut k = self.pos + 1;
                            while !matches!(self.kind_at(k), Some(CT::Punct('&'))) {
                                k += 1;
                            }
                            return Err(self.err_tok(k, "cannot read this declaration"));
                        }
                        None => {
                            let refused = ["", "struct ", "enum "].iter().find_map(|k| self.tables.refused.get(format!("{k}{w}").as_str()));
                            return Err(self.err_tok(self.pos, match refused {
                                Some(why) => format!("{w} is refused: {why}"),
                                None => unknown_type(w),
                            }));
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
        let mut spelling = spelled.join(" ").replacen("<>", &library, 1);
        if reference {
            spelling.push('&');
        }
        Ok(Specs { base, is_const, spelling, lo, hi })
    }

    /// A type of C++'s library at the cursor, `w`: its name and that token, `std::vector`'s third, or `w` itself where
    /// a `using` brings it in.
    fn std_type(&self, w: &'a str) -> Option<(&'a str, usize)> {
        if let ("std", Some(CT::ColonColon), Some(CT::Ident(name))) = (w, self.kind_at(self.pos + 1), self.kind_at(self.pos + 2)) {
            return self.cpp.then_some((name, self.pos + 2));
        }
        let used = self.tables.using.iter().any(|u| u == "*" || u == w);
        (used && matches!(w, "string" | "string_view" | "vector" | "function")).then_some((w, self.pos))
    }

    /// `vector<T>` or `function<R(A)>` at the cursor, which goes to its `>`: with the items' type, or the pointer to such
    /// a function, and as text.
    fn template_arg(&mut self, name: &str) -> Result<(Base, String), CdeclError> {
        self.pos += 1;
        if !matches!(self.peek(), Some(CT::Punct('<'))) {
            return Err(self.err_here("cannot read this declaration"));
        }
        self.pos += 1;
        let specs = self.specs()?;
        let base = self.base_cty(&specs);
        let start = self.pos;
        let (called, ty) = self.declarator(base.clone(), specs.is_const)?;
        if called.is_some() || self.reference.take().is_some() || !matches!(self.peek(), Some(CT::Punct('>'))) {
            return Err(self.err_here("cannot read this declaration"));
        }
        let rest = self.src.get(self.toks[start].lo..self.toks[self.pos].lo).unwrap_or_default().trim();
        let text = format!("std::{name}<{}{rest}>", specs.spelling);
        Ok(match settle(ty) {
            f @ CTy::Func(_) if name == "function" => (Base::Named(CTy::Ptr { to: Rc::new(f), konst: false }), text),
            // A list's items: a text as C has it.
            t if name == "vector" && t == base && specs.spelling.ends_with("std::string") => (Base::CppVector(CTy::Ptr { to: Rc::new(CHAR), konst: true }), text),
            t if name == "vector" && !matches!(t, CTy::Array(..)) && t.size_align().is_some_and(|(size, _)| size > 0) => (Base::CppVector(t), text),
            _ => return Err(CdeclError::new(format!("{text} is not supported: only one of numbers, bool, pointers, std::string and structs that V2 can read"), specs.lo, specs.hi)),
        })
    }

    /// C++'s `constexpr int N = 4;` or `const int N = 4;` at the cursor: an array's size may be such a name.
    fn constant(&mut self) {
        let mut k = self.pos;
        let mut konst = false;
        while let Some(CT::Ident(_) | CT::ColonColon) = self.kind_at(k) {
            konst |= matches!(self.kind_at(k), Some(CT::Ident("const" | "constexpr")));
            k += 1;
        }
        let (Some(CT::Ident(name)), Some(CT::Punct('=')), true) = (k.checked_sub(1).and_then(|k| self.kind_at(k)), self.kind_at(k), konst) else { return };
        let end = (k..self.toks.len()).find(|&k| self.toks[k].kind == CT::Punct(';')).unwrap_or(k);
        let mut e = Expr { p: self, at: k + 1, end };
        if let Some(n) = e.whole() {
            self.tables.enumerators.insert(name.into(), n);
        }
    }

    /// The values of `defines` (`#define NAME TEXT`, as `header::preprocess` leaves them) that are numbers, texts or
    /// pointers, into `found`; gives the others.
    fn values(&mut self, mut defines: Vec<&'a str>, found: &mut BTreeMap<Rc<str>, Value>) -> Vec<&'a str> {
        defines.retain(|line| {
            let Some((name, text)) = line.strip_prefix("#define ").and_then(|l| l.split_once(' ')) else { return false };
            (self.src, self.toks) = (text, tokenize(text));
            self.constant_value().map(|v| found.insert(name.into(), v)).is_none()
        });
        defines
    }

    /// What the whole text is worth: one or more `"…"`, a number with a point or an exponent, a number made
    /// a pointer (`((void*)-1)`), or an integer constant expression.
    fn constant_value(&mut self) -> Option<Value> {
        while self.kind_at(0) == Some(CT::Punct('(')) && group_after(&self.toks, 0, '(', ')') == Some(self.toks.len()) {
            self.toks.pop();
            self.toks.remove(0);
        }
        if self.toks.iter().all(|t| t.kind == CT::Literal && self.src[t.lo..t.hi].starts_with('"')) {
            let text = self.toks.iter().map(|t| unescaped(&self.src[t.lo + 1..t.hi - 1])).collect::<Option<Vec<_>>>()?.concat();
            return String::from_utf8(text).ok().filter(|s| !self.toks.is_empty() && !s.contains('\0')).map(|s| Value::str(&s));
        }
        // (gcc's DBL_MAX is `((double)1.79e+308L)`.)
        let cast = match (self.kind_at(0), self.kind_at(1), self.kind_at(2)) {
            (Some(CT::Punct('(')), Some(CT::Ident(to @ ("double" | "float"))), Some(CT::Punct(')'))) => Some(to),
            _ => None,
        };
        let bare = self.toks.get(cast.map_or(0, |_| 3)..).filter(|t| !t.is_empty()).map_or("", |t| &self.src[t[0].lo..t[t.len() - 1].hi]);
        if cast.is_some() || bare.contains(['.', 'e', 'E']) && !bare.contains(['x', 'X']) {
            let float = cast == Some("float") || bare.ends_with(['f', 'F']);
            let x = bare.trim_end_matches(['f', 'F', 'l', 'L']);
            let x = if float { x.parse::<f32>().ok().map(f64::from) } else { x.parse().ok() };
            if let Some(x) = x.filter(|x| x.is_finite() && bare.contains(|c: char| c.is_ascii_digit())) {
                return Some(Value::Float(x));
            }
        }
        self.pos = 0;
        let to = self.pointer_cast();
        let n = Expr { p: self, at: if to.is_some() { self.pos } else { 0 }, end: self.toks.len() }.whole()?;
        match to {
            Some(_) if n == 0 => Some(Value::Null),
            Some(ty) => Some(super::mem::native(n as usize, ty.spelling().into(), None)),
            None => i64::try_from(n).ok().map(Value::Int),
        }
    }

    /// The pointer type in parentheses at the cursor, which goes past it: a cast's.
    fn pointer_cast(&mut self) -> Option<CTy> {
        self.peek().filter(|k| *k == CT::Punct('('))?;
        self.pos += 1;
        let s = self.specs().ok()?;
        let base = self.base_cty(&s);
        let ty = self.declarator(base, s.is_const).ok()?.1;
        self.peek().filter(|k| *k == CT::Punct(')') && matches!(ty, CTy::Ptr { .. }))?;
        self.pos += 1;
        Some(ty)
    }

    /// `__declspec(…)` / `__attribute__((…))`: skip a balanced parenthesized group.
    fn skip_parens(&mut self) -> Result<(), CdeclError> {
        if !matches!(self.peek(), Some(CT::Punct('('))) || !self.skip_group('(', ')') {
            return Err(self.err_here("cannot read this declaration"));
        }
        Ok(())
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
            let start = self.pos;
            let Some((sig, lo, hi)) = self.item().map_err(|e| self.cause(start, e))? else { continue };
            if let Some((_, first_lo, first_hi)) = sigs.iter().find(|(s, _, _)| s.name == sig.name) {
                let mut e = CdeclError::new(format!("'{}' is declared twice in this extern block", sig.name), lo, hi);
                e.note = Some(("first declared here".into(), *first_lo, *first_hi));
                return Err(e);
            }
            sigs.push((sig, lo, hi));
        }
        Ok(sigs)
    }

    /// The error `e` of the item at `start`, or the slip before it that led there: a bracket that is never closed, or a
    /// struct, union or enum without the `;` after its `}`, so that the next declaration was read on from it.
    fn cause(&self, start: usize, e: CdeclError) -> CdeclError {
        for (o, c) in [('(', ')'), ('[', ']')] {
            let mut open = Vec::new();
            for (i, t) in self.toks.iter().enumerate().skip(start) {
                if t.kind == CT::Punct(o) {
                    open.push(i);
                } else if t.kind == CT::Punct(c) {
                    open.pop();
                }
            }
            if let Some(&i) = open.first().filter(|&&i| self.toks[i].lo < e.lo) {
                return self.err_tok(i, format!("`{o}` is never closed"));
            }
        }
        let Some(open) = (start..self.toks.len()).find(|&i| matches!(self.toks[i].kind, CT::Punct('{' | ';'))) else { return e };
        let what = self.toks[start..open].iter().find_map(|t| if let CT::Ident(w @ ("struct" | "union" | "enum")) = t.kind { Some(w) } else { None });
        let end = group_after(&self.toks, open, '{', '}').filter(|&end| self.toks[open].kind == CT::Punct('{') && self.pos >= end);
        let (Some(what), Some(end)) = (what, end) else { return e };
        // A typedef's name is missing too.
        let typedef = self.toks[start..open].iter().any(|t| t.kind == CT::Ident("typedef"));
        let mut k = end;
        while matches!(self.kind_at(k), Some(CT::Ident(w)) if QUALS.contains(&w) || IGNORED.contains(&w) || CALLCONV.contains(&w)) {
            k += 1;
        }
        let next = match self.kind_at(k) {
            None => true,
            Some(CT::Ident(w)) => w == "typedef" || type_word(w) || (!typedef && matches!(self.kind_at(k + 1), Some(CT::Ident(_) | CT::Punct('*')))),
            Some(_) => false,
        };
        if !next {
            return e;
        }
        self.missing(end, format!("expected {} after the {what}", if typedef { "a name" } else { "`;`" }))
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
                Err(e) => {
                    self.pos = start;
                    self.skip_item();
                    if let Some(name) = typedef_name(&self.toks[start..self.pos]) {
                        self.tables.refused.entry(name.into()).or_insert(e.message);
                    }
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
        if self.cpp && matches!(self.peek(), Some(CT::Ident("using"))) {
            match (self.peek_at(1), self.peek_at(2), self.peek_at(3)) {
                (Some(CT::Ident("namespace")), Some(CT::Ident("std")), _) => self.tables.using.push("*".into()),
                (Some(CT::Ident("std")), _, Some(CT::Ident(name))) => self.tables.using.push(name.into()),
                _ => {}
            }
            self.skip_item();
            return Ok(None);
        }
        if self.cpp {
            self.constant();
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
                return Err(CdeclError::new(unknown_type(&name), lo, hi));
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
            _ => return Err(self.no_semicolon("declaration")),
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
            // An anonymous struct takes the typedef's name (`point`, 16.8), one V2 can't follow too.
            let itself = ty == base;
            match &base {
                CTy::Struct(d) if itself && d.name.starts_with("struct {") => ty = CTy::Struct(Rc::new(StructDef { name: name.clone(), ..(**d).clone() })),
                CTy::Opaque(n) if itself && n.ends_with("{…}") => {
                    if let Some(why) = self.tables.refused.get(n).cloned() {
                        self.tables.refused.insert(name.clone(), why);
                        ty = CTy::Opaque(name.clone());
                    }
                }
                _ => {}
            }
            self.after_declarator()?;
            // `typedef const double cdouble;`: the const goes with the name, as a pointer's is
            // inside it (`typedef const char* text;`).
            let konst = specs.is_const && !matches!(ty, CTy::Ptr { .. } | CTy::Func(_));
            if self.tables.unlike.iter().any(|u| **u == *name) {
                self.tables.refused.insert(name.clone(), UNLIKE.into());
                let other = CTy::Opaque(name.clone());
                ty = if matches!(ty, CTy::Ptr { .. }) { CTy::Ptr { to: Rc::new(other), konst: false } } else { other };
            }
            if itself {
                base = ty.clone();
            }
            // Of two definitions (under `#if` and `#else`), the one that V2 can follow.
            let old = self.tables.typedefs.get(&name).map(|(t, _)| t.clone()).filter(|t| !self.unread(t));
            if !self.unread(&ty) {
                self.tables.again(&format!("type '{name}'"), old.as_ref(), &ty);
            }
            if itself && specs.spelling.starts_with("std::") {
                self.tables.library.insert(name, (specs.base.clone(), specs.spelling.clone()));
            } else if old.is_none() {
                self.tables.typedefs.insert(name, (ty, konst));
            }
            match self.peek() {
                Some(CT::Punct(',')) => self.pos += 1,
                Some(CT::Punct(';')) => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => return Err(self.no_semicolon("typedef")),
            }
        }
    }

    /// Whether `t` is, or points at, a type whose definition V2 can't follow.
    fn unread(&self, t: &CTy) -> bool {
        match t {
            CTy::Ptr { to, .. } => self.unread(to),
            t => opaque_name(t).is_some_and(|n| self.tables.refused.contains_key(n)),
        }
    }

    /// `{ … }` after `struct`, `union` or `enum` with its tag, `own` the attributes before that.
    /// One that V2 can't follow is a type all the same: a pointer to it can be taken, and what
    /// needs its value says why it can't. Only a mistake in an `extern` body's own is an error.
    fn body(&mut self, kind: &'static str, tag: Option<&str>, own: Result<(), CdeclError>, fixed: Option<CTy>) -> Result<CTy, CdeclError> {
        let open = self.pos;
        let name: Rc<str> = format!("{kind} {}", tag.unwrap_or("{…}")).into();
        let end = group_after(&self.toks, open, '{', '}');
        let cut = kind == "struct" && end.is_some_and(|end| self.cuts.iter().any(|&at| open < at && at < end));
        // (In C++ a use may leave the `struct` or `enum` out.)
        let r = if self.tables.unlike.iter().any(|u| **u == *name || self.cpp && Some(&**u) == tag) {
            Err(self.err_tok(open, UNLIKE))
        } else if cut && self.mode == Mode::Extern {
            Err(self.err_tok(open, CUT).by_pointer())
        } else {
            own.and_then(|()| if kind == "enum" { self.enum_body(tag, fixed) } else { self.tag_body(kind, tag) })
        };
        let e = match (r, end) {
            (Err(e), Some(end)) if self.mode == Mode::Header || e.by_pointer => {
                self.pos = end;
                e
            }
            (r, _) => return r,
        };
        let _ = self.attributes();
        self.tables.refused.insert(name.clone(), if cut { CUT.into() } else { e.message });
        if let ("enum", Some(tag)) = (kind, tag) {
            self.tables.enums.entry(tag.into()).or_insert(None);
        }
        Ok(CTy::Opaque(name))
    }

    /// Why no struct V2 reads has a field of type `t`, when that is a union or a type it can't follow.
    fn no_field(&self, t: &CTy) -> Option<String> {
        if let CTy::Array(t, _) = t {
            return self.no_field(t);
        }
        let name = opaque_name(t).filter(|n| n.starts_with("union ") || self.tables.refused.contains_key(*n))?;
        Some(self.refused_why(t, opaque_reason(name)))
    }

    /// The attributes at the cursor, each skipped or refused (`attribute`); past them either way.
    fn attributes(&mut self) -> Result<(), CdeclError> {
        let mut r = Ok(());
        loop {
            if matches!(self.peek(), Some(CT::Ident("__attribute__" | "__attribute" | "__declspec"))) {
                self.pos += 1;
            } else if !self.cpp_attribute_at(self.pos) {
                return r;
            }
            let at = self.pos;
            r = r.and(self.attribute());
            if self.pos == at {
                return r; // (its brackets don't close)
            }
        }
    }

    /// Why a value of type `t` can't be taken: `m`, value_type's, unless `t` is a struct whose
    /// definition was refused, which says why.
    fn refused_why(&self, t: &CTy, m: String) -> String {
        match opaque_name(t).and_then(|n| Some((n, self.tables.refused.get(n)?))) {
            Some((name, why)) => format!("{name} is refused: {why}"),
            None => m,
        }
    }

    /// What a function pointer's own signature can't have (16.9): a struct result, a result V2 can't convert, `...`,
    /// a C++ string. Through arrays of them too.
    fn callback_problem(&self, t: &CTy) -> Option<String> {
        match t {
            CTy::Array(t, _) => self.callback_problem(t),
            CTy::Ptr { to, .. } => {
                let CTy::Func(f) = &**to else { return None };
                if matches!(f.ret.get(), CTy::Struct(_)) {
                    return Some("a callback can't return a struct by value".into());
                }
                if f.variadic {
                    return Some("a callback can't take `...`".into());
                }
                if let Some(p) = f.params.iter().find(|p| p.non_null || p.spelling.ends_with('&')) {
                    let instead = match p.ty {
                        CType::Str => "a const char*",
                        CType::Ptr => "a pointer",
                        _ => "the value itself",
                    };
                    return Some(format!("a callback can't take a {}: give it {instead}", p.spelling));
                }
                value_type(&f.ret, true).err().map(|m| format!("a callback's result: {}", self.refused_why(&f.ret, m)))
            }
            _ => None,
        }
    }

    /// `{ … }` after `struct` or `union` (16.8): a struct's fields and layout; a union, opaque.
    fn tag_body(&mut self, kind: &'static str, tag: Option<&str>) -> Result<CTy, CdeclError> {
        let open = self.pos;
        if kind == "union" {
            if !self.skip_group('{', '}') {
                return Err(self.err_tok(open, "this `{` is never closed"));
            }
            return Ok(CTy::Opaque(format!("union {}", tag.unwrap_or("{…}")).into()));
        }
        self.pos += 1;
        let mut fields: Vec<(Rc<str>, CTy)> = Vec::new();
        let mut hidden = false;
        while !matches!(self.peek(), Some(CT::Punct('}'))) {
            if self.at_end() {
                return Err(self.err_tok(open, "this struct's `{` is never closed"));
            }
            // C++'s attributes before a field's type are the field's, as those after its name.
            self.attributes()?;
            // A C++ static member isn't part of the object (15.3).
            let mut k = self.pos;
            let mut is_static = false;
            while let Some(CT::Ident(w @ ("static" | "inline" | "constexpr" | "const" | "volatile" | "thread_local" | "mutable"))) = self.kind_at(k) {
                is_static |= w == "static";
                k += 1;
            }
            if is_static {
                self.constant();
                self.skip_item();
                continue;
            }
            if let (true, Some(CT::Ident(w @ ("public" | "private" | "protected"))), Some(CT::Punct(':'))) = (self.cpp, self.peek(), self.peek_at(1)) {
                hidden = w != "public";
                self.pos += 2;
                continue;
            }
            if self.cpp && self.member_function() {
                // (`P(int a) : x{a}, y{a} { … }` has several groups.)
                self.skip_item();
                while matches!(self.peek(), Some(CT::Punct(',' | '{'))) {
                    self.skip_item();
                }
                continue;
            }
            let specs = self.specs()?;
            // C++: a type inside it, `enum class Kind { … };`.
            if self.cpp && matches!(self.peek(), Some(CT::Punct(';'))) && specs.spelling != "struct {…}" {
                self.pos += 1;
                continue;
            }
            if hidden {
                return Err(CdeclError::new("it has private fields: pass a pointer to it", specs.lo, specs.hi).by_pointer());
            }
            let base = self.base_cty(&specs);
            loop {
                let (name, ty) = self.declarator(base.clone(), specs.is_const)?;
                let why = self.no_field(&ty);
                let Some((field, lo, hi)) = name else {
                    return Err(match why {
                        Some(why) => CdeclError::new(why, specs.lo, specs.hi).by_pointer(),
                        None => CdeclError::new("cannot read this field", specs.lo, specs.hi),
                    });
                };
                if matches!(self.peek(), Some(CT::Punct(':'))) {
                    return Err(self.err_here("bitfields are not supported in extern: pass a pointer to the struct, or wrap the function in a @c block").by_pointer());
                }
                if let Some(why) = why {
                    return Err(CdeclError::new(format!("field '{field}': {why}"), specs.lo, specs.hi).by_pointer());
                }
                self.after_declarator()?;
                self.skip_value();
                match &ty {
                    CTy::Array(_, 0) => return Err(CdeclError::new(format!("field '{field}' has no size: a flexible array isn't supported"), lo, hi)),
                    t if t.too_large() => return Err(CdeclError::new(format!("field '{field}' is too large for V2 to lay out"), lo, hi)),
                    t if t.size_align().is_none() => {
                        let what = spell(&specs, &base, t);
                        let instead = match specs.base {
                            Base::CppString => "make it a const char*",
                            Base::CppVector(_) => "make it a pointer to the items, and their number another field",
                            _ => "declare its fields first, or make the field a pointer",
                        };
                        return Err(CdeclError::new(format!("field '{field}' has type {what}, which V2 can't lay out: {instead}"), specs.lo, specs.hi));
                    }
                    t if t.size_align().is_some_and(|(size, _)| size == 0) => {
                        let what = spell(&specs, &base, t);
                        return Err(CdeclError::new(format!("field '{field}' has type {what}, which has no fields: make the field a pointer"), specs.lo, specs.hi));
                    }
                    t => {
                        if let Some(why) = self.callback_problem(t) {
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
                    _ => return Err(self.no_semicolon("field")),
                }
            }
        }
        self.pos += 1;
        // `struct s { … } __attribute__((packed))`: refused before the struct is recorded.
        self.attributes()?;
        let name: Rc<str> = format!("struct {}", tag.unwrap_or("{…}")).into();
        // Every field has a size (checked above): only a struct too large for memory has none.
        let Some(def) = StructDef::new(name.clone(), fields) else { return Err(self.err_tok(open, format!("{name} is too large for V2 to lay out"))) };
        let def = Rc::new(def);
        // Under `#pragma pack(n)` with n below a field's alignment, C lays the struct out
        // otherwise.
        if let Some(n) = self.pack_at(open).filter(|n| *n < def.align) {
            return Err(self.err_tok(open, format!("this struct is laid out under #pragma pack({n}), which V2 can't follow: pass a pointer to it, or wrap the function in a @c block")).by_pointer());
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

    /// Whether what comes next in a C++ struct's body is no field: a member function, a constructor, a `using`.
    fn member_function(&self) -> bool {
        let mut k = self.pos;
        loop {
            match (self.kind_at(k), self.kind_at(k + 1)) {
                (Some(CT::Ident("using" | "typedef" | "friend" | "template" | "operator")), _) => return true,
                (Some(CT::Ident(w)), Some(CT::Punct('('))) if !matches!(w, "__attribute__" | "__attribute" | "__declspec" | "alignas" | "decltype") => {
                    return !matches!(self.kind_at(k + 2), Some(CT::Punct('*')));
                }
                (None | Some(CT::Punct('(' | '[' | '{' | '}' | ';' | '=')), _) => return false,
                _ => k += 1,
            }
        }
    }

    /// Past a C++ field's or parameter's default value, `= 1` or `{1}`, at the cursor.
    fn skip_value(&mut self) {
        if !self.cpp || !matches!(self.peek(), Some(CT::Punct('=' | '{'))) {
            return;
        }
        let mut depth = 0usize;
        while let Some(k) = self.peek() {
            match k {
                CT::Punct('(' | '[' | '{') => depth += 1,
                CT::Punct(',' | ';' | ')' | ']' | '}') if depth == 0 => return,
                CT::Punct(')' | ']' | '}') => depth -= 1,
                _ => {}
            }
            self.pos += 1;
        }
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
        // `enum e { … } __attribute__((packed))`: refused (16.8).
        let r = self.enumerators(fixed).and_then(|t| self.attributes().map(|()| t));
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
        let (mut next, mut lo, mut hi) = (Some(0i128), 0i128, 0i128);
        // The first value V2 can't work out: the names after it have none until one is given, and the type stays unknown.
        let mut unknown = None;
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
                        let v = Expr { p: self, at: start, end: self.pos }.whole();
                        if v.is_none() {
                            let lo = self.toks.get(start).map_or(self.src.len(), |t| t.lo);
                            let hi = if self.pos > start { self.toks[self.pos - 1].hi } else { lo };
                            unknown.get_or_insert(CdeclError::new(format!("V2 can't work out the value of '{name}': write it as a number"), lo, hi));
                        }
                        v
                    } else {
                        next
                    };
                    if let Some(value) = value {
                        self.tables.enumerators.insert(name.into(), value);
                        (lo, hi) = (lo.min(value), hi.max(value));
                    }
                    next = value.map(|v| v + 1);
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
        if let Some(e) = unknown {
            return Err(e);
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
            Base::Opaque(n) | Base::Unsupported(n) => CTy::Opaque(n.as_str().into()),
            Base::Named(t) => t.clone(),
            // An enum never defined here is an `int`; one whose values V2 couldn't read, opaque, as
            // is every enum of a head by itself: the body may define it.
            Base::Tag("enum", n) => match self.tables.enums.get(n) {
                Some(Some(t)) => t.clone(),
                Some(None) => CTy::Opaque(format!("enum {n}").into()),
                None if self.mode == Mode::Head => CTy::Opaque(format!("enum {n}").into()),
                None => CTy::Int { size: 4, signed: true, plain_char: false },
            },
            Base::Tag("struct", n) => match self.tables.structs.get(n) {
                Some(def) => CTy::Struct(def.clone()),
                // Its fields may come later in the text, as for a struct that points at itself.
                None => CTy::Later(self.later(n)),
            },
            Base::Tag(kind, n) => CTy::Opaque(format!("{kind} {n}").into()),
            Base::CppString | Base::CppVector(_) => CTy::Opaque(specs.spelling.clone().into()),
        }
    }

    fn later(&mut self, tag: &str) -> Rc<Later> {
        self.tables.later.entry(tag.into()).or_insert_with(|| Rc::new(Later { name: format!("struct {tag}").into(), def: Default::default() })).clone()
    }

    /// `__attribute__((…))`, `__declspec(…)`, C++'s `[[…]]` and qualifiers after a declarator, and
    /// an `__asm__("name")` label: the symbol's name (16.11). A head by itself has none of them.
    fn after_declarator(&mut self) -> Result<Option<Rc<str>>, CdeclError> {
        let mut link = None;
        while self.mode != Mode::Head {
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
                _ if self.cpp_attribute_at(self.pos) => self.attribute()?,
                _ => break,
            }
        }
        Ok(link)
    }

    /// At a `(` where a declarator may be: `(*f)(…)`, `(WINAPI *f)(…)`, `(__attribute__((x)) *f)`, and
    /// `(f)(…)`, as headers write it that have a macro `f` too.
    fn nested_declarator(&self) -> bool {
        let mut k = self.pos + 1;
        loop {
            match self.kind_at(k) {
                Some(CT::Ident(w)) if CALLCONV.contains(&w) => k += 1,
                Some(CT::Ident("__attribute__" | "__declspec")) => match self.past_attribute(k + 1) {
                    Some(next) => k = next,
                    None => return false,
                },
                Some(CT::Punct('*')) => return true,
                Some(CT::Ident(_)) => return self.kind_at(k + 1) == Some(CT::Punct(')')) && self.kind_at(k + 2) == Some(CT::Punct('(')),
                _ => return false,
            }
        }
    }

    /// A declarator over `base` (16.3): pointers, then a name or a parenthesized declarator, then
    /// `(params)` and `[N]`. The name, with its bytes, is `None` in an abstract one (`int*`,
    /// `void (*)(void*)`). `konst`: the base is `const`, so its first pointer points at `const`.
    fn declarator(&mut self, base: CTy, konst: bool) -> Result<Declared, CdeclError> {
        // A head by itself: only qualifiers after a `*`, no parentheses, and any word is a name (the
        // compiler says which can't be).
        let plain = self.mode == Mode::Head;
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
                    Some(CT::Ident(w)) if QUALS.contains(&w) || !plain && (CALLCONV.contains(&w) || IGNORED.contains(&w)) => self.pos += 1,
                    Some(CT::Ident("__attribute__" | "__declspec")) if !plain => {
                        self.pos += 1;
                        self.attribute()?;
                    }
                    _ => break,
                }
            }
        }
        let reference = (self.cpp && self.decls && matches!(self.peek(), Some(CT::Punct('&'))) && !matches!(self.peek_at(1), Some(CT::Punct('&' | '(')))).then_some(pointee_const);
        self.pos += usize::from(reference.is_some());
        while matches!(self.peek(), Some(CT::Ident(w)) if CALLCONV.contains(&w)) && (!plain || matches!(self.peek_at(1), Some(CT::Ident(_)))) {
            self.pos += 1;
        }
        if !plain && matches!(self.peek(), Some(CT::Punct('('))) && self.nested_declarator() {
            let open = self.pos;
            self.decays = false;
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
            Some(CT::Ident(n)) if !plain && C_KEYWORDS.contains(&n) => return Err(self.err_here("cannot read this declaration")),
            Some(CT::Ident(n)) if plain || !matches!(n, "__attribute__" | "__attribute" | "__asm__" | "__asm" | "asm" | "__declspec") && !(if self.naming { keyword_type(n) } else { type_word(n) }) => {
                let tok = self.toks[self.pos];
                self.pos += 1;
                Some((Rc::<str>::from(n), tok.lo, tok.hi))
            }
            _ => None,
        };
        let t = self.suffixes(t)?;
        // (Its parameters have had theirs.)
        self.reference = reference;
        Ok((name, t))
    }

    /// `(params)` and `[N]` suffixes, applied inside out: `a[2][3]` is two arrays of three.
    fn suffixes(&mut self, t: CTy) -> Result<CTy, CdeclError> {
        let mut found = Vec::new();
        let mut any = std::mem::take(&mut self.decays);
        loop {
            match self.peek() {
                Some(CT::Punct('(')) => {
                    self.pos += 1;
                    let (params, variadic) = self.ext_params()?;
                    found.push(Suffix::Func(params, variadic));
                }
                Some(CT::Punct('[')) if !self.cpp_attribute_at(self.pos) => {
                    let (start, end) = (self.pos + 1, group_after(&self.toks, self.pos, '[', ']').unwrap_or(self.toks.len() + 1) - 1);
                    let mut e = Expr { p: self, at: start, end };
                    let n = if start == end { Some(0) } else { e.whole().and_then(|n| usize::try_from(n).ok()) };
                    // A parameter's first is a pointer, `a[n]` and `a[static 3]` too, and a head by itself has no others.
                    let Some(n) = n.or((any || self.mode == Mode::Head).then_some(0)) else {
                        self.pos = start;
                        return Err(self.err_here("an array's size must be a number"));
                    };
                    any = false;
                    self.pos = end + 1;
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

    /// After `(`: the parameters and whether `...` ends them; consumes the `)`. A function
    /// parameter is a function pointer, an array one a pointer.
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
            self.decays = true;
            let (name, ty) = self.declarator(base.clone(), specs.is_const)?;
            let reference = self.reference.take();
            self.after_declarator()?;
            if matches!(self.peek(), Some(CT::Punct(';'))) {
                // `f(size_t n; char buf[n], size_t n)`: what stands before the `;` only names it, as man pages do.
                self.pos += 1;
                params.clear();
                continue;
            }
            let mut decl = if self.decls { self.decl_text(start, self.pos, name.as_ref().map(|n| n.1)) } else { None };
            self.skip_value();
            // A typedef of a function or an array type (`fn f`, `vec3 v`): the pointer it is.
            if self.decls && ty == base {
                match &base {
                    CTy::Func(_) => decl = decl.map(|d| d.replace('@', "* @").into()),
                    CTy::Array(..) => decl = Some(format!("__typeof__((*({}*)0)[0])* @", specs.spelling).into()),
                    _ => {}
                }
            }
            // C++'s texts and vectors in a compiled head: 15.3's table.
            let own = match &specs.base {
                Base::CppString => Some((CType::Str, CHAR, true)),
                Base::CppVector(item) => Some((CType::Ptr, item.clone(), specs.is_const || !specs.spelling.ends_with('&'))),
                _ => None,
            };
            if let Some((ty, item, konst)) = own.filter(|_| ty == base) {
                let slice = ty == CType::Ptr;
                if slice {
                    // (For `layouts`; a text's items are the vector's own there.)
                    decl = decl.filter(|_| !specs.spelling.contains("string")).map(|_| format!("{}::value_type * @", vector_type(&specs.spelling)).into());
                }
                let c = CTy::Ptr { to: Rc::new(item), konst };
                params.push(Param { ty, spelling: specs.spelling.clone().into(), name: name.map(|(n, ..)| n), non_null: true, char_buffer: false, c, decl, slice });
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
            let mut spelling = spell(&specs, &base, &ty);
            if let Some((_, f)) = specs.spelling.split_once("std::function<") {
                // It takes the pointer that V2 has.
                let f = &f[..f.rfind('>').unwrap_or(f.len())];
                decl = decl.map(|_| format!("std::add_pointer<{f}>::type @").into());
            }
            // A C++ reference is the pointer that it is to C, and `const int&` just an int.
            let value = reference == Some(true) && matches!(ty, CTy::Bool | CTy::Int { .. } | CTy::F32 | CTy::F64 | CTy::Ptr { .. });
            let mut non_null = false;
            let ty = if let Some(konst) = reference {
                spelling.push('&');
                decl = decl.map(|d| d.replace("& @", if value { "@" } else { "* @" }).into());
                non_null = !value;
                if value { ty } else { CTy::Ptr { to: Rc::new(settle(ty)), konst } }
            } else {
                ty
            };
            if let Some(why) = self.callback_problem(&ty) {
                return Err(CdeclError::new(why, specs.lo, specs.hi));
            }
            let c = value_type(&ty, false).map_err(|m| CdeclError::new(self.refused_why(&ty, m), specs.lo, specs.hi))?;
            let byte_pointer = matches!(&ty, CTy::Ptr { to, konst: false } if matches!(**to, CTy::Int { size: 1, .. }));
            let char_buffer = !specs.is_const && byte_pointer;
            params.push(Param { ty: c, spelling: spelling.into(), name: name.map(|(n, ..)| n), non_null, char_buffer, c: settle(ty), decl, slice: false });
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

/// The name that a typedef gives, for one that V2 can't read: `cb` of `(*cb)`, else the last before its `;` or `[`.
fn typedef_name<'a>(item: &[Tok<'a>]) -> Option<&'a str> {
    let word = |t: &Tok<'a>| if let CT::Ident(w) = t.kind { Some(w) } else { None };
    // (Its own `typedef`: one in a namespace, which is skipped whole, names nothing here.)
    let item = &item[item.iter().take_while(|t| t.kind != CT::Punct('{')).position(|t| word(t) == Some("typedef"))? + 1..];
    let pointer = item.windows(3).find(|w| w[0].kind == CT::Punct('(') && w[1].kind == CT::Punct('*'));
    pointer.and_then(|w| word(&w[2])).or_else(|| item.iter().take_while(|t| t.kind != CT::Punct('[')).filter_map(word).last())
}

/// The name of `t`, when that is all V2 has of it.
fn opaque_name(t: &CTy) -> Option<&Rc<str>> {
    match t.get() {
        CTy::Opaque(n) => Some(n),
        CTy::Later(l) => Some(&l.name),
        _ => None,
    }
}

fn unknown_type(n: &str) -> String {
    format!("unknown type '{n}' — declare it with a typedef, or remove macros from copied declarations")
}

/// Why a type V2 doesn't know the inside of can't be a value, by its name (16.3): through a
/// typedef too.
fn opaque_reason(n: &str) -> String {
    if n.starts_with("union ") {
        "unions are not supported in extern: pass a pointer to one, or wrap the function in a @c block".into()
    } else if n == "long double" || UNSUPPORTED.contains(&n) || n.contains("std::") {
        format!("type '{n}' is not supported")
    } else if n.starts_with("struct ") {
        format!("{n} is declared without its fields, so it can only be pointed at: declare its fields, as in struct point {{ int x; int y; }};")
    } else if n.starts_with("enum ") {
        format!("V2 couldn't work out the values of {n}, so it doesn't know its size: declare it with numbers")
    } else {
        unknown_type(n)
    }
}

/// The arguments of a `#pragma pack(…)` line (`push`, `1`), or `None` for another line.
fn pragma_pack(line: &str) -> Option<Vec<String>> {
    let rest = line.strip_prefix('#')?.trim_start().strip_prefix("pragma")?.trim_start().strip_prefix("pack")?.trim();
    let inner = rest.strip_prefix('(')?.trim_end().strip_suffix(')')?;
    Some(inner.split(',').map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).collect())
}

/// An integer as C computes with it: its value, and whether its type is `long` rather than `int`
/// and unsigned.
#[derive(Clone, Copy)]
struct Num {
    n: i128,
    long: bool,
    unsigned: bool,
}

impl Num {
    /// `n` in that type, wrapped as C does.
    fn of(n: i128, long: bool, unsigned: bool) -> Num {
        let n = match (long, unsigned) {
            (false, false) => i128::from(n as i32),
            (false, true) => i128::from(n as u32),
            (true, false) => i128::from(n as i64),
            (true, true) => i128::from(n as u64),
        };
        Num { n, long, unsigned }
    }

    /// `n` in the first type that holds it, as an enumerator has it.
    fn new(n: i128) -> Num {
        let long = n < i128::from(i32::MIN) || n > i128::from(u32::MAX);
        Num::of(n, long, n > i128::from(if long { i64::MAX } else { i64::from(i32::MAX) }))
    }

    /// A literal, by its suffix (`u`, `l`) and its base: only hex and octal take an unsigned type unasked.
    fn literal(text: &str) -> Option<Num> {
        let n = int_literal(text)? as i128;
        let (u, l) = (text.contains(['u', 'U']), text.contains(['l', 'L']));
        let hex = text.len() > 1 && text.starts_with('0');
        let long = l || n > i128::from(if u || hex { u32::MAX } else { i32::MAX as u32 });
        let most = i128::from(if long { i64::MAX } else { i64::from(i32::MAX) });
        Some(Num::of(n, long, u || hex && n > most))
    }

    /// Both in the type that C computes in.
    fn common(self, o: Num) -> (Num, Num) {
        let long = self.long || o.long;
        let unsigned = [self, o].iter().any(|x| x.unsigned && x.long == long);
        (Num::of(self.n, long, unsigned), Num::of(o.n, long, unsigned))
    }
}

/// An integer constant expression of C (16.8, 16.11) over numbers, characters, earlier enumerators
/// and casts to integer types, without `sizeof`. `None` when V2 can't work it out.
struct Expr<'p, 'a> {
    p: &'p P<'a>,
    at: usize,
    end: usize,
}

impl Expr<'_, '_> {
    /// The value, when there is nothing after it.
    fn whole(&mut self) -> Option<i128> {
        self.ternary().filter(|_| self.at == self.end).map(|n| n.n)
    }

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

    fn ternary(&mut self) -> Option<Num> {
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
        let (a, b) = a.common(self.ternary()?);
        Some(if c.n != 0 { a } else { b })
    }

    fn binary(&mut self, min: u8) -> Option<Num> {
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
            if let "<<" | ">>" = op {
                let by = u32::try_from(r.n).ok().filter(|s| *s < if l.long { 64 } else { 32 })?;
                l = Num::of(if op == "<<" { l.n << by } else { l.n >> by }, l.long, l.unsigned);
                continue;
            }
            let (a, b) = l.common(r);
            let as_is = |n: i128| Num::of(n, a.long, a.unsigned);
            let truth = |t: bool| Num::new(i128::from(t));
            l = match op {
                "*" => as_is(a.n.wrapping_mul(b.n)),
                "/" => as_is(a.n.checked_div(b.n)?),
                "%" => as_is(a.n.checked_rem(b.n)?),
                "+" => as_is(a.n + b.n),
                "-" => as_is(a.n - b.n),
                "<" => truth(a.n < b.n),
                ">" => truth(a.n > b.n),
                "<=" => truth(a.n <= b.n),
                ">=" => truth(a.n >= b.n),
                "==" => truth(a.n == b.n),
                "!=" => truth(a.n != b.n),
                "&" => as_is(a.n & b.n),
                "^" => as_is(a.n ^ b.n),
                "|" => as_is(a.n | b.n),
                "&&" => truth(a.n != 0 && b.n != 0),
                _ => truth(a.n != 0 || b.n != 0),
            };
        }
    }

    /// The integer type in parentheses at the cursor, which `(` opened: a cast's.
    fn cast(&mut self) -> Option<(u8, bool)> {
        let words: Vec<&str> = self.p.toks[self.at..self.end].iter().map_while(|t| if let CT::Ident(w) = t.kind { Some(w) } else { None }).collect();
        let ty = match words.as_slice() {
            [] => return None,
            w if w.iter().all(|w| INT_WORDS.contains(w)) => int_base(w)?,
            [w] => match self.p.tables.typedefs.get(*w) {
                Some((CTy::Int { size, signed, .. }, _)) => Base::Int { size: *size, signed: *signed, plain_char: false },
                _ => typedef(w)?,
            },
            _ => return None,
        };
        let Base::Int { size, signed, .. } = ty else { return None };
        (self.p.kind_at(self.at + words.len()) == Some(CT::Punct(')'))).then(|| self.at += words.len() + 1)?;
        Some((size, signed))
    }

    fn unary(&mut self) -> Option<Num> {
        let t = self.p.toks.get(self.at).filter(|_| self.at < self.end)?;
        self.at += 1;
        match t.kind {
            CT::Punct('-') => self.unary().map(|x| Num::of(-x.n, x.long, x.unsigned)),
            CT::Punct('+') => self.unary(),
            CT::Punct('~') => self.unary().map(|x| Num::of(!x.n, x.long, x.unsigned)),
            CT::Punct('!') => Some(Num::new(i128::from(self.unary()?.n == 0))),
            CT::Punct('(') => {
                if let Some((size, signed)) = self.cast() {
                    let n = self.unary()?.n;
                    return Some(match (size, signed) {
                        (1, true) => Num::new(i128::from(n as i8)),
                        (1, false) => Num::new(i128::from(n as u8)),
                        (2, true) => Num::new(i128::from(n as i16)),
                        (2, false) => Num::new(i128::from(n as u16)),
                        _ => Num::of(n, size == 8, !signed),
                    });
                }
                let v = self.ternary()?;
                (self.peek() == Some(CT::Punct(')'))).then(|| self.at += 1)?;
                Some(v)
            }
            CT::Int => Num::literal(&self.p.src[t.lo..t.hi]),
            CT::Literal => {
                match unescaped(self.p.src[t.lo..t.hi].strip_prefix('\'')?.strip_suffix('\'')?)?[..] {
                    [c] => Some(Num::new(i128::from(c as i8))),
                    _ => None,
                }
            }
            CT::Ident(w) => self.p.tables.enumerators.get(w).map(|n| Num::new(*n)),
            _ => None,
        }
    }
}

/// The bytes of a C string or character constant, from between its quotes; `None` where an escape isn't one byte (`\u20ac`).
fn unescaped(text: &str) -> Option<Vec<u8>> {
    let (mut out, mut rest) = (Vec::with_capacity(text.len()), text.as_bytes());
    while let Some((&c, after)) = rest.split_first() {
        rest = after;
        if c != b'\\' {
            out.push(c);
            continue;
        }
        let (&e, after) = rest.split_first()?;
        let (radix, digits, most) = match e {
            b'0'..=b'7' => (8, rest, 3),
            b'x' => (16, after, usize::MAX),
            _ => (0, after, 0),
        };
        let n = digits.iter().take(most).take_while(|d| char::from(**d).is_digit(radix.max(2))).count();
        out.push(match e {
            b'0'..=b'7' | b'x' => u8::from_str_radix(std::str::from_utf8(&digits[..n]).ok()?, radix).ok()?,
            b'n' => b'\n',
            b't' => b'\t',
            b'r' => b'\r',
            b'a' => 7,
            b'b' => 8,
            b'v' => 11,
            b'f' => 12,
            b'e' => 27,
            b'\\' | b'\'' | b'"' | b'?' => e,
            _ => return None,
        });
        rest = &digits[n..];
    }
    Some(out)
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

/// `char`, `unsigned short int`, `long long`, … (any C-valid mix). Plain `char` is signed, `long`
/// 8 bytes (16.4).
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
        return Some(Base::Int { size: 1, signed: unsigned == 0, plain_char: signed + unsigned == 0 });
    }
    if short == 1 && long > 0 {
        return None;
    }
    let size = if short == 1 {
        2
    } else if long > 0 {
        8
    } else {
        4
    };
    Some(Base::Int { size, signed: unsigned == 0, plain_char: false })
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
        let own = |text: &str| parse_with_header("", text).map(|_| ()).map_err(|e| e.message);
        for (def, why) in [
            ("struct s { char c; int i; } __attribute__((packed));", "'packed' changes how the type is laid out"),
            ("struct __attribute__((packed)) s { char c; int i; };", "'packed' changes how the type is laid out"),
            ("struct s { int i __attribute__((aligned(16))); };", "'aligned' changes how the type is laid out"),
            ("struct __attribute__((scalar_storage_order(\"big-endian\"))) s { int i; };", "'scalar_storage_order' changes how the type is laid out"),
            ("#pragma pack(push, 1)\nstruct s { char c; int i; };\n#pragma pack(pop)\n", "this struct is laid out under #pragma pack(1)"),
            ("struct s { int a : 3; };", "bitfields are not supported"),
            ("struct s { union { int a; float b; } u; };", "field 'u': unions are not supported"),
            ("struct s { struct in { int a : 3; } i; };", "field 'i': struct in is refused: bitfields are not supported"),
            ("struct in { int a : 3; }; struct s { struct in i[2]; };", "field 'i': struct in is refused: bitfields are not supported"),
            ("struct s { int a;\n#ifdef X\nint b;\n#endif\n};", "this struct has an #if or #include among its fields"),
            ("struct s { int a;\n#if 0\n#else\nint b;\n#endif\n};", "this struct has an #if or #include among its fields"),
            ("struct s { int a;\n#include \"x.h\"\nint b; };", "this struct has an #if or #include among its fields"),
        ] {
            assert_eq!(own(&format!("{def} int f(struct s* p);")), Ok(()), "{def}");
            let e = own(&format!("{def} int f(struct s p);")).unwrap_err();
            assert!(e.starts_with(&format!("struct s is refused: {why}")), "{def}: {e}");
        }
        assert!(own("typedef int v4 __attribute__((vector_size(16))); v4 f(void);").unwrap_err().starts_with("'vector_size' changes"));
        assert_eq!(own("#pragma pack(push, 1)\n#pragma pack(pop)\nstruct pp { char c; int i; };\nint f(struct pp p);"), Ok(()));
        assert_eq!(own("#pragma pack(4)\nstruct pp { char c; int i; };\nint f(struct pp p);"), Ok(()), "no field is aligned past 4");
        assert_eq!(own("#if 1\nstruct s {\n#define A 1\nint a;\n#ifndef B\n#define B 1\n#endif\n};\n#endif\nint f(struct s p);"), Ok(()), "no field is under an #if");
        // A mistake is one, also behind a pointer.
        assert_eq!(err("struct s { nosuch b; }; int f(struct s* p);"), "unknown type 'nosuch' — declare it with a typedef, or remove macros from copied declarations");
        let (h, ..) = parse_with_header("#pragma pack(1)\nstruct pp { char c; int i; };\nint f(struct pp* p);\nint g(struct pp p);", "").unwrap();
        assert_eq!(names(&h), ["f"]);
        // A use by value says why, by the struct's name or its typedef's.
        let rich = |before: &str, head: &str, d| parse_rich_head(before, head, d, &[]).unwrap_err();
        for (before, d, name) in [("typedef struct { int a : 3; } t;", Dialect::C, "the result: t"), ("struct t { int a : 3; };", Dialect::Cpp, "t"), ("typedef struct u { int a : 3; } __attribute__((unused)) t;", Dialect::C, "the result: struct u")] {
            assert!(rich(before, "t f(void)", d).starts_with(&format!("{name} is refused: bitfields are not supported")), "{before}");
            assert!(parse_rich_head(before, "int f(t* p)", d, &[]).is_ok(), "{before}");
        }
        // C++ has two structs of one name, each in another one: V2 never takes one's fields for the other's.
        let (read, not) = ("struct A { struct U { int a, b; } u; };", "struct B { struct U { int a : 3; } u; };");
        for before in [format!("{read} {not}"), format!("{not} {read}")] {
            let to = |head: &str| match parse_rich_head(&before, head, Dialect::Cpp, &[]).unwrap().params[0].c.clone() {
                CTy::Ptr { to, .. } => matches!(to.get(), CTy::Struct(_)),
                c => panic!("{c:?}"),
            };
            assert_eq!((to("int f(A* a)"), to("int f(B* b)")), (true, false), "{before}");
        }
        assert_eq!(rich("struct vec { double x; private: double y; };", "double f(vec v)", Dialect::Cpp), "vec is refused: it has private fields: pass a pointer to it");
        // An item that can't be read takes nothing of the next one with it.
        let (h, ..) = parse_with_header("__attribute__((aligned(16))) typedef int aint; struct s { char c; aint a; }; struct s* make(void); int g(struct s v); int h(void);", "").unwrap();
        assert_eq!(names(&h), ["make", "h"]);
        // An enum is the integer type that holds its values (gcc's), or C23's own.
        let (h, ..) = parse_with_header("enum big { A = 0, B = 0x100000000 }; enum small : unsigned char { S1, S2 = S1 + 2 }; enum neg { N = -1, M = 1 << 3 }; enum u { U = 0xffffffff }; enum big f(enum small s, enum neg n, enum u x);", "").unwrap();
        assert_eq!((&h[0].ret_c, &h[0].params[0].c, &h[0].params[1].c, &h[0].params[2].c), (&int(8, true), &int(1, false), &int(4, true), &int(4, false)));
        let (h, ..) = parse_with_header("enum t { T1 = (3 > 2 ? 1ll << 40 : 0) | 'a' }; enum t f(void);", "").unwrap();
        assert_eq!(h[0].ret_c, int(8, true));
        // An enumerator V2 can't work out: in a header, what uses the enum by value is skipped.
        let (h, ..) = parse_with_header("enum s { A = sizeof(int) }; int f(enum s x); int g(void);", "").unwrap();
        assert_eq!(names(&h), ["g"]);
        assert_eq!(err("enum s { A = sizeof(int) }; int f(int x);"), "V2 can't work out the value of 'A': write it as a number");
        // One with an attribute before its name isn't the `int` that one defined nowhere is.
        let (h, ..) = parse_with_header("enum __attribute__((packed)) k { K }; struct s { char c; enum k k; }; enum __attribute__((unused)) u { U = 0xffffffff }; int f(enum k x); int g(struct s x); enum u h(void);", "").unwrap();
        assert_eq!(names(&h), ["h"]);
        assert_eq!(h[0].ret_c, int(4, false));
        // glibc's `__extension__ typedef`, and a header's typedef of a name V2 also knows.
        let (h, ..) = parse_with_header("__extension__ typedef struct { long long quot; long long rem; } lldiv_t; lldiv_t lldiv(long long a, long long b); typedef long unsigned int size_t; size_t big(void);", "").unwrap();
        assert_eq!(names(&h), ["lldiv", "big"]);
        assert_eq!(h[1].ret_c, int(8, false));
        assert_eq!(err("unsigned size_t f(void);"), "cannot read the type 'unsigned size_t'", "only a typedef names V2's own typedef names again");
        // A later declaration's `__asm__` label names the symbol, and the body's own declaration keeps it.
        let decl = "long strtol(const char* s, char** e, int b)";
        let (h, own, _) = parse_with_header(&format!("{decl}; {decl} __asm__(\"\" \"__isoc23_strtol\");"), &format!("{decl};")).unwrap();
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

    #[test]
    fn types_the_compiler_has_otherwise() {
        let before = "typedef int word; typedef struct s { word n; } *at; enum e { E }; struct t { struct s s; }; typedef void (*cb)(word);";
        let parse = |head: &str, unlike: &[&str], d| parse_rich_head(before, head, d, &unlike.iter().map(|u| u.to_string()).collect::<Vec<_>>());
        let ty = |head: &str, unlike: &[&str]| parse(head, unlike, Dialect::C).unwrap().params[0].c.clone();
        let opaque = |t: &CTy| matches!(t, CTy::Ptr { to, .. } if matches!(to.get(), CTy::Opaque(_) | CTy::Later(_)));
        // Behind a pointer, a native one; so is a struct with a field of it.
        for (head, name) in [("int f(word* p)", "word"), ("int f(struct s* p)", "struct s"), ("int f(at p)", "at"), ("int f(at p)", "struct s"), ("int f(enum e* p)", "enum e"), ("int f(struct t* p)", "struct s"), ("int f(struct s* p)", "word")] {
            assert!(!opaque(&ty(head, &[])) && opaque(&ty(head, &[name])), "{head} {name}");
        }
        // By value, and in a callback, it is refused by name.
        for (head, name, said) in [
            ("int f(word a)", "word", "word is refused: "),
            ("word f(void)", "word", "the result: word is refused: "),
            ("int f(struct t v)", "struct s", "struct t is refused: field 's': struct s is refused: "),
            ("int f(enum e v)", "enum e", "enum e is refused: "),
            ("int f(cb g)", "word", "cb is refused: word is refused: "),
        ] {
            assert_eq!(parse(head, &[name], Dialect::C).unwrap_err(), format!("{said}{UNLIKE}"), "{head}");
        }
        // A typedef that V2 can't read is declared all the same.
        for (def, said) in [("typedef std::map<int, int> t;", "type 'std::map' is not supported"), ("typedef int (*t)(std::map<int, int>);", "type 'std::map' is not supported"), ("typedef long double real; typedef real (*t)(real x[2], real y);", "type 'long double' is not supported")] {
            assert_eq!(parse_rich_head(def, "int f(t v)", Dialect::Cpp, &[]).unwrap_err(), format!("t is refused: {said}"), "{def}");
        }
        // One in a namespace, which V2 skips, isn't known.
        assert!(parse_rich_head("namespace n { typedef double t; }", "int f(t v)", Dialect::Cpp, &[]).unwrap_err().starts_with("unknown type 't'"));
        // C++'s own way to say a tag.
        assert!(parse("int f(s v)", &["s"], Dialect::Cpp).unwrap_err().ends_with(UNLIKE));
        // Only a type of the text's own has a name to give.
        for (spelling, name) in [("const word*", Some("word")), ("struct s*", Some("struct s")), ("unsigned long*", None), ("const char* const*", None), ("double[3]", None), ("size_t", None)] {
            assert_eq!(own_name(spelling).as_deref(), name, "{spelling}");
        }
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
        assert_eq!(one("long f(void);").ret, CType::Int { size: 8, signed: true });
        assert_eq!(one("unsigned char f(void);").ret, CType::Int { size: 1, signed: false });
        assert_eq!(one("int f(int a[]);").params[0].ty, CType::Ptr);
        assert_eq!(one("void APIENTRY glClear(unsigned int mask);").name.as_ref(), "glClear");
        assert_eq!(one("__declspec(dllimport) int __cdecl f(void);").name.as_ref(), "f");
        assert_eq!(one("int __fastcall g(int a);").name.as_ref(), "g");
        assert_eq!(one("int f(register const char* s, register int n);").params.iter().map(|p| &*p.spelling).collect::<Vec<_>>(), ["const char*", "int"]);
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
        assert_eq!(err("struct s { int x : 3; }; int f(struct s x);"), "struct s is refused: bitfields are not supported in extern: pass a pointer to the struct, or wrap the function in a @c block");
        assert_eq!(err("int f(int a) { return a; }"), "a function's body can't be in extern: declare it, and define it in a @c block");
        assert_eq!(err("void f(int (*cb)(int, ...));"), "a callback can't take `...`");
        assert_eq!(err("struct s { struct t inner; };"), "field 'inner' has type struct t, which V2 can't lay out: declare its fields first, or make the field a pointer");
        assert_eq!(err("extern int errno;"), "only functions can be declared in extern");
        assert_eq!(err("SQLITE_API int sqlite3_open(const char* f, sqlite3** db);"), "unknown type 'SQLITE_API' — declare it with a typedef, or remove macros from copied declarations");
        // Windows' names have other sizes in Linux libraries (pcsc-lite's `LONG` has 64 bits).
        assert_eq!(err("LONG f(void);"), "unknown type 'LONG' — declare it with a typedef, or remove macros from copied declarations");
        assert_eq!(one("typedef long LONG; LONG f(void);").ret, CType::Int { size: 8, signed: true });
        assert_eq!(err("long double f(void);"), "type 'long double' is not supported");
        assert_eq!(err("wchar_t f(void);"), "type 'wchar_t' is not supported");
        assert_eq!(err("int a(void), b(void);"), "declare one function per declaration");
        assert_eq!(err("int& f(void);"), "cannot read this declaration");
        assert_eq!(err("int A::f(void);"), "cannot read this declaration");
        assert_eq!(err("int f(void); int f(void);"), "'f' is declared twice in this extern block");
        assert_eq!(err("double cos(double x)"), "expected `;` after the declaration");
        // `register` is a parameter's alone, among its type's words.
        assert!(parse_extern("int f(const register int x, int register y);").is_ok());
        for t in ["struct s { register int x; };", "typedef register int n;", "register int f(void);"] {
            assert_eq!(err(t), "unknown type 'register' — declare it with a typedef, or remove macros from copied declarations", "{t}");
        }
        assert_eq!(err("int f(int * register p);"), "cannot read this declaration");
        assert_eq!(err("int f(int x) register;"), "expected `;` after the declaration");
    }

    /// The error in a text that holds a `^` where the error is told, without the `^`.
    fn at_mark(marked: &str) -> String {
        let e = parse_extern(&marked.replace('^', "")).unwrap_err();
        assert_eq!(Some(e.lo), marked.find('^'), "{marked}: {e:?}");
        e.message
    }

    #[test]
    fn a_missing_semicolon_is_told_where_it_is_missing() {
        // 16.3: at the end of its line, not at the next declaration, which has one.
        for text in [
            "int abs(int a)^\n    long labs(long a);",
            "int abs(int a)^   // the absolute value\n\n    // for a long\n    long labs(long a);",
            "\n    int abs(int a)^\n",
            " int abs(int a)^ ",
            "int abs(int a)^\n    const char* getenv(const char* name);",
            "int abs(int a)^\n    extern long labs(long a);",
            "int abs(int a) ^long labs(long a);",
            "int abs(int a) ^const char* getenv(const char* name);",
        ] {
            assert_eq!(at_mark(text), "expected `;` after the declaration", "{text}");
        }
        for text in ["struct p {\n    int x^\n    int y;\n};", "struct p {\n    int x^\n    const char* name;\n};", "struct p {\n    int x^\n};", "struct p { int x ^};"] {
            assert_eq!(at_mark(text), "expected `;` after the field", "{text}");
        }
        assert_eq!(at_mark("typedef int number^\nint abs(number a);"), "expected `;` after the typedef");
        // After a definition's `}`, whatever the next declaration starts with.
        for next in ["int abs(int a);", "const char* f(void);", "FILE* f(void);", "number f(void);", "static int f(void);", "struct q { int y; };", "typedef struct p p;", ""] {
            assert_eq!(at_mark(&format!("typedef int number; struct p {{ int x; }}^\n    {next}")), "expected `;` after the struct", "{next}");
        }
        assert_eq!(at_mark("struct p { int x; } ^int f(void);"), "expected `;` after the struct");
        assert_eq!(at_mark("enum c { RED, GREEN }^\nint f(enum c x);"), "expected `;` after the enum");
        assert_eq!(at_mark("union u { int a; }^\nint f(union u* x);"), "expected `;` after the union");
        assert_eq!(at_mark("typedef struct { int x; }^\nint f(void);"), "expected a name after the struct");
        // A function may follow it, and an error in it is its own.
        assert_eq!(parse_extern("struct pair { int quot; int rem; } div(int a, int b); struct p { int x; }\n*f(void);").unwrap().sigs.len(), 2);
        assert_eq!(at_mark("struct p { int x; } ^origin;"), "only functions can be declared in extern");
        assert!(at_mark("struct p { int x; } WINAPI f(^foo a);").starts_with("unknown type 'foo'"));
        assert!(at_mark("struct p { ^foo x; }\nint f(void);").starts_with("unknown type 'foo'"));
        assert!(at_mark("struct p { int x; };\n^foo f(void);").starts_with("unknown type 'foo'"));
    }

    #[test]
    fn a_bracket_never_closed_is_told_at_the_bracket() {
        // 16.3: a `;` in the parameters is allowed (man pages'), so a missing `)` was told at the end.
        for text in [
            "double cos^(double x;\ndouble sin(double x);",
            "double sin(double x);\ndouble cos^(double x;\n",
            "double cos^(double x\ndouble sin(double x);",
            "int getpid^(;",
            "void qsort^(void* xs, size_t n, size_t size, int (*cmp)(const void*, const void*);\nint abs(int a);",
            "void* memset^(size_t n; char buf[n], int c, size_t n;",
        ] {
            assert_eq!(at_mark(text), "`(` is never closed", "{text}");
        }
        assert_eq!(at_mark("int sum(int a^[3, int n);\nint abs(int a);"), "`[` is never closed");
        assert!(parse_extern("void* memset(size_t n; char buf[n], int c, size_t n);").is_ok());
    }

    #[test]
    fn a_hash_that_is_no_directive_is_a_comment_s() {
        // 16.11: with a `#` line the body waits for its headers, so this is told first.
        let comments = "comments start with //, in an extern body too";
        for (text, message, hint) in [
            ("^# the cosine\ndouble cos(double x);", "C has no directive `#the`", comments.to_string()),
            ("double cos(double x);  ^# the cosine", "C has no directive `#the`", comments.to_string()),
            ("#include <math.h>\ndouble cos(double x); ^# größe", "C has no directive `#größe`", comments.to_string()),
            ("^# is it right?", "C has no directive `#is`", comments.to_string()),
            ("^#inlcude <math.h>", "C has no directive `#inlcude`", format!("did you mean '#include'? ({comments})")),
            ("^# 1. the cosine", "unexpected character '#'", comments.to_string()),
            ("^##### math #####", "unexpected character '#'", comments.to_string()),
        ] {
            assert_eq!(at_mark(text), message, "{text}");
            assert_eq!(parse_extern(&text.replace('^', "")).unwrap_err().hint, Some(hint), "{text}");
        }
        for text in ["#include <math.h>", "#\tdefine N \\\n  4", "#", "# 12 \"math.h\"", "# /* the cosine */", "#if 0\n# the cosine\n#endif", "// # one\n/* # two\n# three */\n#pragma once"] {
            assert!(parse_extern(text).is_ok(), "{text}");
        }
    }

    #[test]
    fn single_heads() {
        assert_eq!(parse_definition_head("int mul(int a, int b)", Dialect::C).unwrap().params.len(), 2);
        assert_eq!(parse_definition_head("int mul(int a) extra", Dialect::C).unwrap_err().message, "its signature cannot be read");
        // Any word is a name and any number a size; what is left to the rich head is refused.
        let s = parse_definition_head("char* bool(const char default[0b11], int for)", Dialect::C).unwrap();
        assert_eq!((&*s.name, s.params[0].ty, s.params[0].name.as_deref(), s.params[1].name.as_deref()), ("bool", CType::Str, Some("default"), Some("for")));
        for t in ["int f(enum e x)", "int f(struct s x)", "int f(int (*g)(int))", "int f(struct s { int a; } x)", "int f(int x __attribute__((unused)))"] {
            assert!(parse_definition_head(t, Dialect::C).is_err(), "{t}");
        }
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
        assert_eq!(at("int SQLITE_STDCALL f(void);"), ("unknown type 'SQLITE_STDCALL' — declare it with a typedef, or remove macros from copied declarations".into(), "SQLITE_STDCALL".into()));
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
            assert_eq!(parse_definition_head(p, Dialect::C).unwrap_err().message, "expected a type", "{p:?}");
        }
        assert_eq!(parse_definition_head("int f(int a) { return a; }", Dialect::C).unwrap_err().message, "its signature cannot be read");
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
        assert_eq!(cpp("void f(std::string& s)").unwrap_err().message, "V2's texts can't change: take it as const, and return the new one");
        assert_eq!(cpp("int f(int& x)").unwrap_err().message, "cannot read this declaration");
        assert_eq!(cpp("int A::f(void)").unwrap_err().message, "its signature cannot be read");
        for (list, what) in [("const std::string& s", "const std::string&: give it a const char*"), ("int a, std::string s", "std::string: give it a const char*"), ("P& p", "P&: give it a pointer"), ("int a, const int& n", "const int&: give it the value itself"), ("std::vector<int> v", "std::vector<int>: give it a pointer")] {
            let e = parse_rich_head("struct P { int x; };", &format!("int f(int (*cb)({list}))"), Dialect::Cpp, &[]).unwrap_err();
            assert_eq!(e, format!("a callback can't take a {what}"));
        }
        // The C dialect has none of these.
        assert_eq!(parse_definition_head("std::string f(void)", Dialect::C).unwrap_err().message, "cannot read this declaration");
    }

    /// C++'s references, its library's types and its newer forms (16.3), each as the C type that it is to V2.
    #[test]
    fn cpp_types() {
        let read = |before: &str, head: &str| parse_rich_head(before, head, Dialect::Cpp, &[]);
        let one = |before: &str, head: &str| {
            let s = read(before, head).unwrap();
            let p = &s.params[0];
            (p.c.clone(), p.non_null, p.slice, p.spelling.to_string(), p.decl.as_deref().unwrap_or("").to_string())
        };
        let int = || CTy::Int { size: 4, signed: true, plain_char: false };
        let ptr = |to: CTy, konst| CTy::Ptr { to: Rc::new(to), konst };
        // A reference is the pointer under it, one to a constant number or pointer the value.
        for (head, c, non_null, decl) in [
            ("int f(int& a)", ptr(int(), false), true, "int * @"),
            ("int f(const int& a)", int(), false, "const int @"),
            ("int f(int const &a)", int(), false, "int const @"),
            ("int f(int*& a)", ptr(ptr(int(), false), false), true, "int * * @"),
            ("int f(const int*& a)", ptr(ptr(int(), true), false), true, "const int * * @"),
            ("int f(const int* const& a)", ptr(int(), true), false, "const int * const @"),
            ("int f(db& a)", ptr(CTy::Opaque("db".into()), false), true, "db * @"),
            ("int f(const db& a)", ptr(CTy::Opaque("db".into()), true), true, "const db * @"),
        ] {
            let (got, null, slice, _, d) = one("", head);
            assert_eq!((got, null, slice, &*d), (c, non_null, false, decl), "{head}");
        }
        let p = "struct P { int x; };";
        assert!(matches!(one(p, "int f(const P& p)"), (CTy::Ptr { to, konst: true }, true, false, s, d) if matches!(*to, CTy::Struct(_)) && s == "const P&" && d == "const P * @"));
        assert_eq!(read(p, "P& f(int a)").unwrap().ret, CType::Struct);
        for head in ["int f(int&& a)", "int f(int (&a)[3])", "int f(int& __restrict a)", "int f(int& operator+)"] {
            assert!(read("", head).is_err(), "{head}");
        }
        // Vectors are slices, copied back unless constant or by value; an alias of one is one.
        let above = "using namespace std;\nusing Row = std::vector<double>;\ntypedef std::vector<int> Ints;";
        for (ty, item, konst, spelled) in [
            ("std::vector<int>", int(), true, "std::vector<int>"),
            ("const std::vector<int>&", int(), true, "const std::vector<int>&"),
            ("vector<int>&", int(), false, "std::vector<int>&"),
            ("Row&", CTy::F64, false, "std::vector<double>&"),
            ("Ints const&", int(), true, "std::vector<int> const&"),
            ("vector<const int *>", ptr(int(), true), true, "std::vector<const int*>"),
            ("vector< string >", ptr(CHAR, true), true, "std::vector<std::string>"),
        ] {
            let (c, non_null, slice, s, _) = one(above, &format!("int f({ty} a)"));
            assert_eq!((c, non_null, slice, &*s), (ptr(item, konst), true, true, spelled), "{ty}");
        }
        let s = read(above, "vector<string> f(string_view a, size_t n)").unwrap();
        assert_eq!((s.ret, s.ret_slice, &*s.ret_spelling, s.params[0].ty, s.params[0].non_null), (CType::Ptr, true, "std::vector<std::string>", CType::Str, true));
        // A function; a type after the parameters; what can be left out.
        let (c, non_null, _, _, d) = one("using F = std::function<int(int, double)>; struct P { int a; const char* s; };", "auto f(const F& g, int n = 3, P q = {1, \"),\"}) noexcept -> const char*");
        assert!(matches!(c, CTy::Ptr { to, .. } if matches!(*to, CTy::Func(_))) && !non_null);
        assert_eq!(d, "std::add_pointer<int(int, double)>::type @");
        for (head, why) in [
            ("int f(vector<vector<int>> a)", "std::vector<std::vector<int>> is not supported: only one of numbers, bool, pointers, std::string and structs that V2 can read"),
            ("int f(vector<int, my<int>> a)", "cannot read this declaration"),
            ("int f(vector<string>& a)", "V2's texts can't change: take it as const, and return the new one"),
            ("int f(string& a)", "V2's texts can't change: take it as const, and return the new one"),
            ("int f(function<int(int)>& a)", "take the std::function as const"),
            ("string_view f(int a)", "the result: its text may be gone by then: return a std::string"),
            ("int f(std::map<int, int> a)", "type 'std::map' is not supported"),
            ("auto f(int a)", "V2 can't see which type auto is: write it out"),
        ] {
            assert_eq!(read(above, head).unwrap_err(), why, "{head}");
        }
        // A `using`'s name goes where the older form has it.
        let s = read("using V3 = double[3]; using G = int(int); using H = const char* (*)(std::size_t);", "int f(const V3 a, G* g, H h)").unwrap();
        let func = |k: usize| matches!(&s.params[k].c, CTy::Ptr { to, .. } if matches!(**to, CTy::Func(_)));
        assert!(s.params[0].c == ptr(CTy::F64, true) && func(1) && func(2), "{s:?}");
        // Without its `using`, a name of the library's is another type.
        assert!(read("", "int f(vector<int> a)").unwrap_err().starts_with("unknown type 'vector'"));
        assert!(matches!(one("struct vector { int x; };", "int f(const vector& a)"), (CTy::Ptr { to, .. }, ..) if matches!(*to, CTy::Struct(_))));
    }

    /// What a C++ struct has besides its fields, and the names that an array's size may be.
    #[test]
    fn cpp_structs() {
        let size = |before: &str| match parse_rich_head(before, "int f(S s)", Dialect::Cpp, &[]) {
            Ok(s) => match &s.params[0].c {
                CTy::Struct(d) => Ok((d.size, d.fields.iter().map(|f| f.name.to_string()).collect::<Vec<_>>().join(" "))),
                t => panic!("{t:?}"),
            },
            Err(e) => Err(e),
        };
        let ok = |size: usize, fields: &str| Ok((size, fields.to_string()));
        for (body, want) in [
            ("int a = 1, b{2}; double c = g(1, 2);", ok(16, "a b c")),
            ("S() = default; S(int x) : a{x}, b(x) { } int a, b; ~S() { }; bool operator==(const S& o) const { return a == o.a; }", ok(8, "a b")),
            ("explicit operator bool() const { return a; } friend void g(S& s); template <class T> T as() const { return T(a); } int a;", ok(4, "a")),
            ("int get() const noexcept { return a; }; int (*call)(int); int a;", ok(16, "call a")),
            ("enum { N = 3 }; enum class K : char { A }; struct In { short x; }; In i[N]; K k;", ok(8, "i k")),
            ("static constexpr int N = 2 + 1; char name[N]; private: void no(); public: char c;", ok(4, "name c")),
            ("int a; private: int b;", Err("S is refused: it has private fields: pass a pointer to it".into())),
        ] {
            assert_eq!(size(&format!("struct S {{ {body} }};")), want, "{body}");
        }
        assert_eq!(size("class S { public: int a; };"), ok(4, "a"));
        assert_eq!(size("class S { int a; public: int b; };"), Err("S is refused: it has private fields: pass a pointer to it".into()));
        // Numbers by name, in C too.
        let c = |before: &str| parse_rich_head(before, "int f(struct s s)", Dialect::C, &[]).map(|s| s.params[0].c.size_align().unwrap().0);
        for (before, want) in [
            ("#define N 3\nstruct s { char c[N]; };", 3),
            ("#define N (2) // two\n#define M 0x4\nstruct s { char c[N * M + 1]; };", 9),
            ("enum { A, B = 5 };\nstruct s { char c[B - 1][2]; };", 8),
        ] {
            assert_eq!(c(before), Ok(want), "{before}");
        }
        for size in ["n", "sizeof(int)", "-1", "N(2)", ""] {
            assert!(c(&format!("#define N(x) 3\nstruct s {{ char c[{size}]; }};")).is_err(), "{size}");
        }
        assert_eq!(size("constexpr std::size_t N = 4;\nconst int M = N / 2;\nint v = 7;\nstruct S { char c[N + M]; };"), ok(6, "c"));
        assert!(size("int v = 7;\nstruct S { char c[v]; };").is_err());
        // A parameter's own size is any.
        for head in ["int f(int n, int a[n])", "int f(int a[static 3])", "int f(int a[restrict], int b[g(1)[2]])", "int f(int a[*])"] {
            assert!(parse_rich_head("", head, Dialect::C, &[]).is_ok(), "{head}");
        }
        assert!(parse_rich_head("", "int f(int n, int a[n][n])", Dialect::C, &[]).is_err());
    }

    #[test]
    fn round2_0_5_regressions() {
        let cpp = |t: &str| parse_definition_head(t, Dialect::Cpp).unwrap_err();
        let at_cpp = |t: &str| {
            let e = cpp(t);
            (e.message, t[e.lo..e.hi].to_string())
        };
        // One function per head.
        assert_eq!(parse_definition_head("int a(void), b(void)", Dialect::C).unwrap_err().message, "its signature cannot be read");
        // A C++ trailer or an attribute after `)` is not a K&R declaration list.
        assert_eq!(cpp("int f(Foo) noexcept").message, "unknown type 'Foo' — declare it with a typedef, or remove macros from copied declarations");
        assert_eq!(err("int f(x) __attribute__((pure));"), "unknown type 'x' — declare it with a typedef, or remove macros from copied declarations");
        assert_eq!(err("int f(a) register int a;"), "cannot read this declaration");
        // References: only `const std::string&` reads by itself.
        assert_eq!(at_cpp("void f(std::string&& s)"), ("cannot read this declaration".into(), "&".into()));
        assert_eq!(at_cpp("void f(const std::string&& s)"), ("cannot read this declaration".into(), "&".into()));
        assert_eq!(at_cpp("int f(const Foo& x)"), ("cannot read this declaration".into(), "&".into()));
        assert_eq!(at_cpp("Foo& f(void)"), ("cannot read this declaration".into(), "&".into()));
        assert!(parse_definition_head("int f(std::string const& s)", Dialect::Cpp).is_ok());
        // A type word after a complete type is never a name.
        assert_eq!(at("int double f(void);"), ("cannot read the type 'int double'".into(), "double".into()));
        assert_eq!(err("double float(void);"), "cannot read the type 'double float'");
        assert_eq!(err("int f(size_t int);"), "cannot read the type 'size_t int'");
        assert_eq!(err("unsigned size_t f(void);"), "cannot read the type 'unsigned size_t'");
        assert_eq!(err("int return(int x);"), "cannot read this declaration");
        assert_eq!(cpp("std::string int f(void)").message, "cannot read the type 'std::string int'");
        // `int...` is C++'s `int, ...`.
        assert_eq!(cpp("int f(int...)").message, "expected `,` or `)` in the parameter list");
        assert_eq!(cpp("int f(const char* fmt...)").message, "expected `,` or `)` in the parameter list");
        // A function-typed parameter is a function pointer.
        let q = one("void qsort(void* b, size_t n, size_t s, int compar(const void*, const void*));");
        assert!(matches!(&q.params[3].c, CTy::Ptr { to, .. } if matches!(**to, CTy::Func(_))));
    }

    #[test]
    fn spellings_are_the_type_as_written() {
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

    /// Values and types of C's integer constants (checked against gcc), pointers, and what is no constant.
    #[test]
    fn constants_of_headers() {
        let enums = "enum color { RED = 1, GREEN, BLUE = 1u << 31, LAST = BLUE - 1 }; typedef unsigned short word; typedef void (*done)(void*);";
        let of = |text: &str| {
            let (.., found) = parse_with_header(&format!("{enums}\n#define X {text}\n"), "").unwrap();
            found.iter().find(|(n, _)| &**n == "X").map(|(_, v)| match v {
                Value::Int(n) => n.to_string(),
                Value::Float(x) => format!("{x:?}"),
                Value::Str(s) => format!("{:?}", &**s),
                Value::Null => "null".into(),
                Value::Handle(h) => format!("{} {:x}", h.type_name, h.id),
                _ => unreachable!("{v:?}"),
            })
        };
        for (text, want) in [
            ("42", "42"), ("(-1)", "-1"), ("0x10u", "16"), ("017", "15"), ("'a'", "97"), ("GREEN", "2"), ("(RED | GREEN)", "3"),
            // Unsigned and `long` arithmetic; `int` wraps as gcc has it.
            ("~0U", "4294967295"), ("~0", "-1"), ("-1U", "4294967295"), ("1 << 31", "-2147483648"), ("1u << 31", "2147483648"), ("1L << 40", "1099511627776"),
            ("0x80000000", "2147483648"), ("-0x80000000", "2147483648"), ("2147483648", "2147483648"), ("-2147483648", "-2147483648"), ("2147483647 + 1U", "2147483648"),
            ("0xffffffff + 1", "0"), ("4294967295 + 1", "4294967296"), ("-1 < 0U", "0"), ("-1L < 0U", "1"), ("1 ? -1 : 0U", "4294967295"), ("BLUE", "2147483648"), ("LAST", "2147483647"),
            ("7 / 2 * 2 + 7 % 4", "9"), ("!0 + !5", "1"), ("1 == 1 && 2 > 3 || 4 != 4", "0"), ("-8 >> 1", "-4"), ("6 & 3 ^ 1", "3"),
            // Casts to C's integer types and to the header's.
            ("(int)3000000000U", "-1294967296"), ("(unsigned char)-1", "255"), ("((word)65537)", "1"), ("(uint8_t)300 + 1", "45"), ("(long)-1", "-1"), ("((unsigned int)1 << 31)", "2147483648"),
            ("3.25", "3.25"), ("(-1.5e3)", "-1500.0"), ("2.5L", "2.5"), ("0.1f", "0.10000000149011612"), ("\"a\" \"b c\"", "\"ab c\""), ("(\"a\")", "\"a\""),
            ("((double)1.5e+3L)", "1500.0"), ("(float)0.1", "0.10000000149011612"), ("(float)1", "1.0"), ("(double)-2.5", "-2.5"),
            // C's escapes, in a character as a signed `char`.
            ("'\\n'", "10"), ("'\\0'", "0"), ("'\\x1B'", "27"), ("'\\377'", "-1"), ("'\\''", "39"), ("'\\\\' + 1", "93"), ("\"a\\n\"", "\"a\\n\""), ("\"\\x41\\1012\\?\"", "\"AA2?\""),
            ("(void*)0", "null"), ("((void *)-1)", "void* ffffffffffffffff"), ("((done)-1)", "void (*)(void*) ffffffffffffffff"), ("(((const char*)(RED + 1)))", "const char* 2"),
        ] {
            assert_eq!(of(text).as_deref(), Some(want), "{text}");
        }
        for text in ["18446744073709551615u", "1 << 32", "(void*)x", "(void*)", "", "(word)", "(void)0", "(1", "1 / 0", "NONE", "1.0 + 2", "1e999", "RED GREEN", "sizeof(int)", "'ab'", "'\\400'", "'\\x'", "'\\u20ac'", "\"a\\0b\"", "\"\\xff\"", "(float)", "(double)x", "(struct s)1", "-"] {
            assert_eq!(of(text), None, "{text}");
        }
        // A body's own enumerators, by name.
        let own = parse_extern("enum { B, A = 5 }; int f(void);").unwrap().constants;
        assert_eq!(own.iter().map(|(n, _)| &**n).collect::<Vec<_>>(), ["A", "B"]);
    }

    /// Declarations as man pages and careful headers have them.
    #[test]
    fn declarations_of_man_pages() {
        let sig = |text: &str| parse_extern(text).map(|b| b.sigs[0].0.clone()).map_err(|e| e.message);
        let s = sig("time_t time(time_t *_Nullable tloc);").unwrap();
        assert!(s.ret == CType::Int { size: 8, signed: true } && matches!(&s.params[0].c, CTy::Ptr { to, .. } if matches!(**to, CTy::Int { size: 8, .. })));
        let s = sig("[[deprecated]] char *getcwd(size_t size; char buf[size], size_t size);").unwrap();
        assert_eq!((s.params.len(), &*s.params[0].spelling, &*s.params[1].spelling), (2, "char*", "size_t"));
        assert_eq!(sig("void f(int n, int m; int a[n], int n, int m);").unwrap().params.len(), 3);
        for (text, name) in [("extern int (abs) (int);", "abs"), ("char *(name) (void);", "name"), ("void (*(get) (int))(void);", "get")] {
            assert_eq!(sig(text).map(|s| s.name.to_string()).as_deref(), Ok(name), "{text}");
        }
        assert_eq!(sig("mode_t umask(mode_t mask);").unwrap().ret, CType::Int { size: 4, signed: false });
        // The block's own type of that name counts.
        assert_eq!(sig("typedef double time_t; time_t f(void);").unwrap().ret, CType::F64);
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
        let (found, own, _) = parse_with_header(header, "#include <x.h>\ndiv_t again(div_t d);").unwrap();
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
