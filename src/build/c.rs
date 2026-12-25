//! C and C++ blocks: signature extraction and the export table (INTERNALS 15.2, 15.3).
//!
//! Text analysis only, no toolchain: the body is scanned at depth 0 for definition heads, each
//! read with `cdecl::parse_definition_head`, then lowered to what a compiled export can take.

use crate::ffi::cdecl::{self, group_after, Dialect, Tok, CT};
use crate::ffi::types::{CTy, CType, Sig};

/// A top-level function definition found in a block's body (15.3).
#[derive(Debug)]
pub struct Def {
    pub name: String,
    /// The head read by cdecl, or why it couldn't be.
    pub head: Result<Sig, String>,
    /// A readable head with a type compiled exports can't take (Rust's table, 15.3): why.
    pub unsupported: Option<String>,
    /// Read with 16.8's types (15.3's rich signatures): taken as it is.
    pub rich: bool,
    pub is_static: bool,
    pub is_inline: bool,
    /// The body line of its name: where an error of its code with no line of its own (a C++
    /// exception) is reported (15.4).
    pub line: u32,
}

/// Words that start a statement, never a definition head (15.3).
const STATEMENTS: &[&str] = &["if", "else", "for", "while", "do", "switch", "return", "try", "catch"];

/// Attribute groups and calling conventions, left out when judging a head (15.3).
const ATTRIBUTE_CALLS: &[&str] = &["__declspec", "__attribute__", "alignas", "_Alignas"];
const CALLCONV: &[&str] = &["__cdecl", "_cdecl", "__stdcall", "_stdcall", "__fastcall", "_fastcall", "WINAPI", "WINAPIV", "APIENTRY", "CALLBACK"];

/// Every top-level function definition of `body`, in order (15.3).
pub fn definitions(body: &str, dialect: Dialect) -> Vec<Def> {
    let toks = cdecl::tokenize_in(body, dialect == Dialect::Cpp);
    let mut defs = Vec::new();
    let mut head: Option<usize> = None;
    let mut paren = 0usize;
    let mut i = 0;
    while i < toks.len() {
        match toks[i].kind {
            CT::Preproc => {
                head = None;
                paren = 0;
            }
            CT::Punct(';') if paren == 0 => head = None,
            CT::Punct('{') if paren == 0 => {
                if let Some(start) = head {
                    if let Some(def) = definition(body, &toks[start..i], dialect) {
                        defs.push(def);
                    }
                }
                // The body, a statement block, or a struct's or namespace's contents: skipped.
                i = group_after(&toks, i, '{', '}').unwrap_or(toks.len());
                head = None;
                continue;
            }
            CT::Punct('}') if paren == 0 => head = None,
            kind => {
                head.get_or_insert(i);
                match kind {
                    CT::Punct('(') => paren += 1,
                    CT::Punct(')') => paren = paren.saturating_sub(1),
                    _ => {}
                }
            }
        }
        i += 1;
    }
    defs
}

/// `head` (the tokens before a depth-0 `{`) as a definition head, if it is one (15.3).
fn definition(body: &str, head: &[Tok<'_>], dialect: Dialect) -> Option<Def> {
    if let Some(CT::Ident(first)) = head.first().map(|t| t.kind) {
        if STATEMENTS.contains(&first) {
            return None;
        }
    }
    // The head without attribute groups and calling conventions.
    let mut kept: Vec<&Tok<'_>> = Vec::new();
    let mut i = 0;
    while i < head.len() {
        match head[i].kind {
            CT::Ident(w) if ATTRIBUTE_CALLS.contains(&w) && matches!(head.get(i + 1).map(|t| t.kind), Some(CT::Punct('('))) => {
                i = group_after(head, i + 1, '(', ')').unwrap_or(head.len());
                continue;
            }
            CT::Ident(w) if CALLCONV.contains(&w) => {}
            // C++ `[[…]]`, which may hold parentheses (`[[deprecated("…")]]`).
            CT::Punct('[') if matches!(head.get(i + 1).map(|t| t.kind), Some(CT::Punct('['))) => {
                i = group_after(head, i, '[', ']').unwrap_or(head.len());
                continue;
            }
            _ => kept.push(&head[i]),
        }
        i += 1;
    }
    let mut depth = 0usize;
    let mut open = None;
    for (k, t) in kept.iter().enumerate() {
        match t.kind {
            CT::Punct('(') => {
                if depth == 0 && open.is_none() {
                    open = Some(k);
                }
                depth += 1;
            }
            CT::Punct(')') => depth = depth.saturating_sub(1),
            // An initializer: not a function.
            CT::Punct('=') if depth == 0 => return None,
            _ => {}
        }
    }
    let open = open?;
    // The name just before the first `(`, with something (a return type) before it.
    if open < 2 {
        return None;
    }
    let CT::Ident(name) = kept[open - 1].kind else { return None };
    // `int Counter::next() {`: a member of a class or namespace, not a top-level function.
    if matches!(kept[open - 2].kind, CT::ColonColon | CT::Punct('~')) {
        return None;
    }
    if cdecl::C_KEYWORDS.contains(&name) || cdecl::INT_WORDS.contains(&name) || matches!(name, "void" | "struct" | "union" | "enum" | "sizeof") {
        return None;
    }
    // `std::vector<decltype(x)> v{…};` in a program is a statement, not a function.
    if dialect == Dialect::Cpp && cdecl::CPP_KEYWORDS.contains(&name) {
        return None;
    }
    let words = |w: &[&str]| kept[..open].iter().any(|t| matches!(t.kind, CT::Ident(x) if w.contains(&x)));
    let text = &body[head[0].lo..head[head.len() - 1].hi];
    let line = body[..kept[open - 1].lo].matches('\n').count() as u32 + 1;
    let mut def = Def { name: name.to_string(), head: Err(String::new()), unsupported: None, rich: false, is_static: words(&["static"]), is_inline: words(&["inline", "__inline", "__inline__"]), line };
    // 15.3's table first, so a plain head keeps its plain shim; otherwise 16.8's types, with the
    // body's types above it.
    let plain = cdecl::parse_definition_head(text, dialect).map_err(|e| e.message);
    // A name of V2's own typedefs (`LONG`) the body typedefs itself is the body's.
    let redefined = || {
        let names = head.iter().filter_map(|t| match t.kind {
            CT::Ident(w) if cdecl::builtin_typedef(w) => Some(w),
            _ => None,
        });
        let mut names = names.peekable();
        names.peek().is_some() && {
            let own = cdecl::typedef_names(&body[..head[0].lo], dialect);
            names.any(|w| own.iter().any(|o| &**o == w))
        }
    };
    if plain.as_ref().is_ok_and(|s| lower(s.clone(), false).is_ok()) && !redefined() {
        def.head = plain;
        return Some(def);
    }
    match cdecl::parse_rich_head(&body[..head[0].lo], text, dialect) {
        Ok(sig) => {
            def.head = Ok(sig);
            def.rich = true;
        }
        Err(why) => {
            if why != "its signature cannot be read" {
                // cdecl speaks of `extern`; this is a compiled block.
                def.unsupported = Some(why.replace(" in extern", "").replace(", or wrap the function in a @c block", ""));
            }
            def.head = Err(why);
        }
    }
    Some(def)
}

/// A head as a compiled export can take it (15.3's table), or why not: `parameter 1 has
/// unsupported type int*`. A rich head (15.3) is taken as it is, a `char*` result owned.
pub fn lower(mut sig: Sig, rich: bool) -> Result<Sig, String> {
    if rich {
        if sig.ret == CType::Ptr && matches!(&sig.ret_c, CTy::Ptr { to, konst: false } if matches!(**to, CTy::Int { plain_char: true, .. })) {
            sig.ret = CType::OwnedStr;
        }
        return Ok(sig);
    }
    for (i, p) in sig.params.iter().enumerate() {
        if p.ty == CType::Ptr {
            return Err(format!("parameter {} has unsupported type {}", i + 1, p.spelling));
        }
    }
    if sig.ret == CType::Ptr {
        // A `char*` result: copied, then freed with the library's own free (15.4).
        if sig.ret_spelling.split_whitespace().collect::<String>() == "char*" {
            sig.ret = CType::OwnedStr;
        } else {
            return Err(format!("the result has unsupported type {}", sig.ret_spelling));
        }
    }
    Ok(sig)
}

/// Why `@export { * }` leaves a function out, or `None` when it exports it (15.2).
pub fn star_skip(defs: &[&Def]) -> Option<String> {
    let first = defs[0];
    if first.name == "main" {
        return Some("it is main".into());
    }
    if defs.iter().any(|d| d.is_static) {
        return Some("it is static".into());
    }
    if defs.iter().any(|d| d.is_inline) {
        return Some("it is inline".into());
    }
    match lowered(defs) {
        Ok(_) => None,
        Err(Unexportable::Unreadable) => Some("its signature cannot be read".into()),
        Err(Unexportable::Several) => Some("it has several definitions".into()),
        Err(Unexportable::Type(why)) => Some(why),
    }
}

/// Why a function can't be exported (15.2's columns).
pub enum Unexportable {
    Unreadable,
    Several,
    /// `parameter 1 has unsupported type int*`.
    Type(String),
}

/// The one lowered signature of a function's definitions: definitions under `#if`/`#else` with
/// identical lowered signatures count as one (15.2).
pub fn lowered(defs: &[&Def]) -> Result<Sig, Unexportable> {
    let mut sigs = Vec::new();
    for d in defs {
        if let Some(why) = &d.unsupported {
            return Err(Unexportable::Type(why.clone()));
        }
        let Ok(sig) = &d.head else { return Err(Unexportable::Unreadable) };
        sigs.push(lower(sig.clone(), d.rich).map_err(Unexportable::Type)?);
    }
    let mut first = sigs.remove(0);
    // A rich type (15.3) is the same by its whole C type too.
    let rich = |t: CType| matches!(t, CType::Ptr | CType::Struct);
    let same = |s: &Sig| {
        s.ret == first.ret
            && (!rich(s.ret) || s.ret_c == first.ret_c)
            && s.params.len() == first.params.len()
            && s.params.iter().zip(&first.params).all(|(a, b)| a.ty == b.ty && a.slice == b.slice && (!rich(a.ty) || a.c == b.c))
    };
    if !sigs.iter().all(same) {
        return Err(Unexportable::Several);
    }
    // An `#ifdef` pair of `const char*` and `const std::string&`: null is refused if either
    // can't take it (the shim passes the `const char*` to whichever the compiler sees).
    for s in &sigs {
        for (p, q) in first.params.iter_mut().zip(&s.params) {
            p.non_null |= q.non_null;
        }
    }
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(body: &str) -> Vec<String> {
        definitions(body, Dialect::C).into_iter().map(|d| d.name).collect()
    }

    #[test]
    fn heads_at_depth_zero_only() {
        // 15.3: prototypes, globals, structs, statements and initializers are not heads; bodies
        // and the contents of braces are skipped.
        let body = "#include <math.h>\n#define TWICE(x) \\\n  ((x) * 2)\nint table[3] = {1, 2, 3};\nstruct point { int x; int y; };\nint proto(int a);\nstatic double hypot3(double x, double y, double z) {\n    if (x > 0) { return 1; }\n    for (int i = 0; i < 3; i++) { }\n    return sqrt(x * x + y * y + z * z);\n}\n__attribute__((noinline)) int __cdecl twice(int x) { return 2 * x; }\nconst char* name(void) { return \"}\"; }\nchar c = '{';\nint main(void) { return 0; }\n";
        assert_eq!(names(body), ["hypot3", "twice", "name", "main"]);
        let defs = definitions(body, Dialect::C);
        assert!(defs[0].is_static && !defs[1].is_static && !defs[0].is_inline);
        assert_eq!(defs[0].head.as_ref().unwrap().params.len(), 3);
        // A statement block at the top level of a program (no main) is no head.
        assert!(names("if (1) { printf(\"x\"); }\nfor (;;) { break; }\nwhile (0) { }\n").is_empty());
    }

    /// The one lowered signature of the last function of `body`, or why not.
    fn low(body: &str, dialect: Dialect) -> Result<Sig, String> {
        let defs = definitions(body, dialect);
        lowered(&[defs.last().unwrap()]).map_err(|e| match e {
            Unexportable::Type(why) => why,
            Unexportable::Several => "several".into(),
            Unexportable::Unreadable => "unreadable".into(),
        })
    }

    #[test]
    fn lowering_follows_the_table() {
        let c = |body: &str| low(body, Dialect::C);
        let plain = c("double f(double x) { }").unwrap();
        assert!(plain.params[0].decl.is_none(), "a plain head keeps the plain shim");
        assert!(c("const char* f(const char* s) { }").is_ok_and(|s| s.ret == CType::Str && s.params[0].ty == CType::Str));
        assert!(c("char* f(void) { }").is_ok_and(|s| s.ret == CType::OwnedStr));
        // 15.3's rich signatures: 16.8's types, each parameter's declaration with `@` for its name.
        let s = c("int f(int* p, char* buf) { }").unwrap();
        assert_eq!((s.params[0].ty, s.params[0].decl.as_deref(), s.params[1].char_buffer), (CType::Ptr, Some("int * @"), true));
        assert!(c("int* f(void) { }").is_ok_and(|s| s.ret == CType::Ptr && matches!(s.ret_c, CTy::Ptr { .. })));
        assert!(c("char* f(int* p) { }").is_ok_and(|s| s.ret == CType::OwnedStr), "a char* result stays owned");
        let s = c("typedef struct { double x, y; } point;\npoint mid(point a, const point b) { }").unwrap();
        assert_eq!((s.ret, s.params[0].ty, s.params[1].decl.as_deref()), (CType::Struct, CType::Struct, Some("const point @")));
        assert!(c("int f(register int x) { }").is_ok_and(|s| s.params[0].decl.is_none()));
        assert_eq!(c("int f(register int* p) { }").unwrap().params[0].decl.as_deref(), Some("int * @"));
        let s = c("int apply(int (*f)(int), const char* out[], int m[][4]) { }").unwrap();
        let decls: Vec<_> = s.params.iter().map(|p| p.decl.as_deref().unwrap()).collect();
        assert_eq!(decls, ["int ( * @ ) ( int )", "const char * ( * @ )", "int ( * @ ) [ 4 ]"]);
        assert!(c("typedef int myint;\nmyint f(myint x) { }").is_ok_and(|s| s.params[0].ty == CType::Int { size: 4, signed: true }), "the body's typedefs above");
        assert!(c("int f(struct later* p) { }\nstruct later { int x; };").is_ok(), "an opaque pointer");
        assert_eq!(c("union u { int a; };\nint f(union u x) { }").unwrap_err(), "unions are not supported: pass a pointer to one");
        assert_eq!(c("int f(int x, ...) { }").unwrap_err(), "it takes ...");
        assert_eq!(low("int f(int (*)(int)) { return 0; }", Dialect::Cpp).unwrap_err(), "name parameter 1 to export it");
        // V2's own typedef names are names too, in a plain head and in a rich one.
        for dialect in [Dialect::C, Dialect::Cpp] {
            let s = low("LONG WORD(int BYTE, const char* CHAR, int* LONG) { }", dialect).unwrap();
            assert_eq!((&*s.name, s.ret, &*s.params[0].spelling, s.params[0].name.as_deref()), ("WORD", CType::Int { size: 4, signed: true }, "int", Some("BYTE")));
            assert_eq!((s.params[1].name.as_deref(), s.params[2].decl.as_deref()), (Some("CHAR"), Some("int * @")));
            assert!(low("int WORD(int BYTE) { }", dialect).is_ok_and(|s| s.params[0].decl.is_none()));
        }
        // C++: std::string beside a rich parameter; references refused.
        let s = low("#include <string>\nstruct P { int x; };\nstd::string f(const std::string& s, P* p) { return s; }", Dialect::Cpp).unwrap();
        assert_eq!((s.ret, s.params[0].ty, s.params[0].non_null, s.params[1].ty), (CType::OwnedStr, CType::Str, true, CType::Ptr));
        assert!(low("struct P { int x; };\nint f(const P& p) { return p.x; }", Dialect::Cpp).is_err());
        // C++'s attributes after a name and after the parameters.
        let s = low("int f(int* p [[maybe_unused]], int m[2][3] [[maybe_unused]], int n [[maybe_unused]]) [[gnu::pure]] { return n; }", Dialect::Cpp).unwrap();
        let decls: Vec<_> = s.params.iter().map(|p| p.decl.as_deref().unwrap()).collect();
        assert_eq!(decls, ["int * @", "int ( * @ ) [ 3 ]", "int @"]);
        // One that changes how a type is laid out or called refuses the type, as `__attribute__` does.
        let typed = |body: &str| low(&format!("{body}\nint f(rec r) {{ return 0; }}"), Dialect::Cpp);
        for t in ["struct rec { char c; int x [[maybe_unused]]; };", "struct rec { [[maybe_unused]] static int n; [[maybe_unused]] char c; int x; };"] {
            assert!(typed(t).is_ok_and(|s| matches!(&s.params[0].c, CTy::Struct(d) if d.size == 8 && d.fields.len() == 2)), "{t}");
        }
        for (t, word) in [
            ("struct rec { char c; int x [[gnu::packed]]; };", "packed"),
            ("struct rec { char c; int x [[using gnu: aligned(16)]]; };", "aligned"),
            ("struct rec { char c; [[gnu::packed]] int x; };", "packed"),
            ("struct rec { [[maybe_unused]] [[gnu::ms_abi]] int (*x)(int); };", "ms_abi"),
        ] {
            assert!(typed(t).unwrap_err().starts_with(&format!("rec is refused: '{word}' changes how")), "{t}");
        }
        for t in [
            "typedef int rec [[gnu::mode(DI)]];",
            "typedef float rec [[__gnu__::__vector_size__(16)]];",
            "typedef int (*rec)(int) [[gnu::ms_abi]];",
            "typedef int (*rec [[gnu::ms_abi]])(int);",
        ] {
            assert_eq!(typed(t).unwrap_err(), "unknown type 'rec' — remove macros from copied declarations", "{t}");
        }
        assert_eq!(low("int f(int* p [[gnu::aligned(16)]]) { return 0; }", Dialect::Cpp).unwrap_err(), "'aligned' changes how the type is laid out, which V2 can't follow: pass a pointer to it");
        assert_eq!(low("int f(int (*g)(int) [[gnu::ms_abi]]) { return 0; }", Dialect::Cpp).unwrap_err(), "'ms_abi' changes how the function is called, which V2 can't follow");
        // A function named as a type or a qualifier is to V2 can't be read, whatever its parameters are.
        for head in ["char* bool(int* p)", "int* _Nonnull(int g[2][2])", "int* _Nonnull(int x)"] {
            assert_eq!(c(&format!("{head} {{ }}")).unwrap_err(), "unreadable", "{head}");
        }
        // A template is unreadable, in a `@c` block too; a C type can be named `template`.
        assert!(c("typedef struct { int x; } template;\ntemplate* f(template t) { }").is_ok());
        for dialect in [Dialect::C, Dialect::Cpp] {
            assert_eq!(low("template <class T> T* f(T* x) { return x; }", dialect).unwrap_err(), "unreadable");
        }
    }

    #[test]
    fn what_star_leaves_out() {
        let defs = definitions("static int s(void) { }\ninline int i(void) { }\nint main(void) { }\nint p(int* x) { }\n#ifdef A\nint two(int a) { }\n#else\nint two(double a) { }\n#endif\n#ifdef B\nint same(int a) { }\n#else\nint same(int b) { }\n#endif\nint ok(int a) { }\n", Dialect::C);
        let reason = |name: &str| star_skip(&defs.iter().filter(|d| d.name == name).collect::<Vec<_>>());
        assert_eq!(reason("s").as_deref(), Some("it is static"));
        assert_eq!(reason("i").as_deref(), Some("it is inline"));
        assert_eq!(reason("main").as_deref(), Some("it is main"));
        assert_eq!(reason("p"), None, "a pointer is a rich parameter (15.3)");
        assert_eq!(reason("two").as_deref(), Some("it has several definitions"));
        assert_eq!(reason("same"), None);
        assert_eq!(reason("ok"), None);
    }

    #[test]
    fn the_cpp_dialect() {
        // 15.3 and 3.8: a raw string's braces and quotes are text, a digit separator is no char
        // literal, `[[…]]` and `noexcept` are read, and members defined outside their class or
        // namespace are no top-level functions.
        let body = "const char* doc = R\"x({ \"k\": \"}\" })x\";\nint after_raw(int a) { return a; }\nconst char* b2 = R\"({)\";\nlong big = 1'000'000;\nint after_sep(int a) { return a; }\nlong k = 1'000; int on_line(int a) { return a; }\n[[nodiscard]] int thrice(int x) noexcept { return 3 * x; }\nnamespace n { int inner(int x) { return x; } }\nstruct S { int get(); ~S(); };\nint S::get() { return 1; }\nS::~S() { }\nint n2::f(int x) { return x; }\nchar c = '{';\nint last(void) { return 0; }\n";
        let defs = definitions(body, Dialect::Cpp);
        let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["after_raw", "after_sep", "on_line", "thrice", "last"]);
        assert!(defs.iter().all(|d| d.head.is_ok()), "{defs:?}");
        // In C, `R"…"` is a name and a string, as the compiler reads it.
        assert_eq!(cdecl::tokenize_in("R\"(x)\"", false).len(), 2);
        assert_eq!(cdecl::tokenize_in("R\"(x)\"", true).len(), 1);
        // A delimiter longer than 16 characters is no raw string.
        assert_eq!(cdecl::tokenize_in("R\"aaaaaaaaaaaaaaaaa(x)aaaaaaaaaaaaaaaaa\"", true).len(), 2);
        // std::string in and out (15.3's table).
        let one = |body: &str| definitions(body, Dialect::Cpp).remove(0).head.unwrap();
        let g = one("std::string greet(const std::string& name) { return name; }");
        assert_eq!((g.ret, g.params[0].ty, g.params[0].non_null), (CType::OwnedStr, CType::Str, true));
    }
}
