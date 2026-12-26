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
    /// An earlier part of the same `#if` opens its `{` too, under another name: C may not have this one.
    pub other: bool,
    /// The body line of its name: where an error of its code with no line of its own (a C++
    /// exception) is reported (15.4).
    pub line: u32,
}

/// Words that start a statement, never a definition head (15.3).
const STATEMENTS: &[&str] = &["if", "else", "for", "while", "do", "switch", "return", "try", "catch"];

/// Attribute groups and calling conventions, left out when judging a head (15.3).
const ATTRIBUTE_CALLS: &[&str] = &["__declspec", "__attribute__", "alignas", "_Alignas"];

/// For each open `#if` of a body, which isn't preprocessed: the parentheses and braces that were open at it, which its
/// other parts start with too, and those that are open after it, which a part that changed them says.
#[derive(Default)]
struct Ifs(Vec<[(usize, usize); 2]>);

impl Ifs {
    /// A preprocessor line, without its `#`.
    fn line(&mut self, line: &str, open: &mut (usize, usize)) {
        let line = line.trim_start();
        let end = line.starts_with("endif");
        if line.starts_with("if") {
            self.0.push([*open; 2]);
        } else if let Some([at, after]) = self.0.last_mut().filter(|_| end || line.starts_with("el")) {
            if *open != *at {
                *after = *open;
            }
            *open = if end { *after } else { *at };
        }
        if end {
            self.0.pop();
        }
    }
}

/// Every top-level function definition of `body`, in order (15.3). `unlike`: the types that the
/// compiler has otherwise than the text says, and functions (`f()`) with one that has no name (15.4).
pub fn definitions(body: &str, dialect: Dialect, unlike: &[String]) -> Vec<Def> {
    let toks = cdecl::without_linkage(cdecl::tokenize_in(body, dialect == Dialect::Cpp));
    let mut defs = Vec::new();
    let mut head: Option<usize> = None;
    // How many parentheses and braces are open.
    let mut open = (0usize, 0usize);
    let mut ifs = Ifs::default();
    for (i, t) in toks.iter().enumerate() {
        match t.kind {
            CT::Preproc => {
                ifs.line(&body[t.lo + 1..t.hi], &mut open);
                // (One in a parameter list is the head's own: V2 can't tell which parameters C builds.)
                if open.0 == 0 {
                    head = None;
                }
            }
            // In a body, a statement block, or a struct's or namespace's contents: skipped.
            CT::Punct('{') if open.1 > 0 => open.1 += 1,
            CT::Punct('}') if open.1 > 0 => open.1 -= 1,
            _ if open.1 > 0 => {}
            CT::Punct(';' | '}') if open.0 == 0 => head = None,
            CT::Punct('{') if open.0 == 0 => {
                let def = head.take().and_then(|start| definition(body, &toks[start..i], dialect, unlike));
                // Of the heads that the parts of an `#if` give one body, the first of each name counts.
                let other = ifs.0.iter().any(|[at, after]| at != after);
                if let Some(def) = def.filter(|new| !other || defs.iter().all(|d: &Def| d.name != new.name)) {
                    defs.push(Def { other, ..def });
                }
                open.1 = 1;
            }
            kind => {
                head.get_or_insert(i);
                match kind {
                    CT::Punct('(') => open.0 += 1,
                    CT::Punct(')') => open.0 = open.0.saturating_sub(1),
                    _ => {}
                }
            }
        }
    }
    defs
}

/// Whether a body names a `main` at depth 0 (15.5): one that isn't among the definitions too, an old-style
/// `int main(argc, argv) int argc; { … }` or one whose `{` comes from a macro.
pub fn names_main(body: &str, dialect: Dialect) -> bool {
    let (mut open, mut ifs, mut before) = ((0usize, 0usize), Ifs::default(), None);
    cdecl::tokenize_in(body, dialect == Dialect::Cpp).windows(2).any(|t| {
        match t[0].kind {
            CT::Preproc => ifs.line(&body[t[0].lo + 1..t[0].hi], &mut open),
            CT::Punct('(' | '{') => open.0 += 1,
            CT::Punct(')' | '}') => open.0 = open.0.saturating_sub(1),
            _ => {}
        }
        // (`app.main()`, `app->main()` and `App::main()` call another.)
        let member = matches!(before.replace(t[0].kind), Some(CT::ColonColon | CT::Punct('.' | '>')));
        open.0 == 0 && !member && t[0].kind == CT::Ident("main") && t[1].kind == CT::Punct('(')
    })
}

/// `head` (the tokens before a depth-0 `{`) as a definition head, if it is one (15.3).
fn definition(body: &str, head: &[Tok<'_>], dialect: Dialect, unlike: &[String]) -> Option<Def> {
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
            CT::Ident(w) if cdecl::CALLCONV.contains(&w) => {}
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
    let mut def = Def { name: name.to_string(), head: Err(String::new()), unsupported: None, rich: false, is_static: words(&["static"]), is_inline: words(&["inline", "__inline", "__inline__"]), other: false, line };
    if head.iter().any(|t| t.kind == CT::Preproc) {
        return Some(def);
    }
    if unlike.iter().any(|u| u.strip_suffix("()") == Some(name)) {
        def.unsupported = Some(format!("one of its types: {}", cdecl::UNLIKE));
        return Some(def);
    }
    // 15.3's table first, so a plain head keeps its plain shim; otherwise 16.8's types, with the
    // body's types above it.
    let plain = cdecl::parse_definition_head(text, dialect).map_err(|e| e.message);
    if plain.as_ref().is_ok_and(|s| lower(s.clone(), false).is_ok()) {
        def.head = plain;
        return Some(def);
    }
    match cdecl::parse_rich_head(&body[..head[0].lo], text, dialect, unlike) {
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
        if sig.ret == CType::Ptr && !sig.ret_slice && matches!(&sig.ret_c, CTy::Ptr { to, konst: false } if matches!(**to, CTy::Int { plain_char: true, .. })) {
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
    if first.other {
        return Some("another part of an #if gives it another name".into());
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
            && s.ret_slice == first.ret_slice
            && (!rich(s.ret) || s.ret_c == first.ret_c)
            && s.params.len() == first.params.len()
            && s.params.iter().zip(&first.params).all(|(a, b)| a.ty == b.ty && a.slice == b.slice && (!rich(a.ty) || a.c == b.c && a.spelling.ends_with('&') == b.spelling.ends_with('&')))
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
        definitions(body, Dialect::C, &[]).into_iter().map(|d| d.name).collect()
    }

    #[test]
    fn heads_at_depth_zero_only() {
        // 15.3: prototypes, globals, structs, statements and initializers are not heads; bodies
        // and the contents of braces are skipped.
        let body = "#include <math.h>\n#define TWICE(x) \\\n  ((x) * 2)\nint table[3] = {1, 2, 3};\nstruct point { int x; int y; };\nint proto(int a);\nstatic double hypot3(double x, double y, double z) {\n    if (x > 0) { return 1; }\n    for (int i = 0; i < 3; i++) { }\n    return sqrt(x * x + y * y + z * z);\n}\n__attribute__((noinline)) int __cdecl twice(int x) { return 2 * x; }\nconst char* name(void) { return \"}\"; }\nchar c = '{';\nint main(void) { return 0; }\n";
        assert_eq!(names(body), ["hypot3", "twice", "name", "main"]);
        let defs = definitions(body, Dialect::C, &[]);
        assert!(defs[0].is_static && !defs[1].is_static && !defs[0].is_inline);
        assert_eq!(defs[0].head.as_ref().unwrap().params.len(), 3);
        // A statement block at the top level of a program (no main) is no head.
        assert!(names("if (1) { printf(\"x\"); }\nfor (;;) { break; }\nwhile (0) { }\n").is_empty());
    }

    /// The one lowered signature of the last function of `body`, or why not.
    fn low(body: &str, dialect: Dialect) -> Result<Sig, String> {
        let defs = definitions(body, dialect, &[]);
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
        // C++: std::string beside a rich parameter; a reference is one.
        let s = low("#include <string>\nstruct P { int x; };\nstd::string f(const std::string& s, P* p) { return s; }", Dialect::Cpp).unwrap();
        assert_eq!((s.ret, s.params[0].ty, s.params[0].non_null, s.params[1].ty), (CType::OwnedStr, CType::Str, true, CType::Ptr));
        assert!(low("struct P { int x; };\nint f(const P& p) { return p.x; }", Dialect::Cpp).is_ok_and(|s| s.params[0].decl.as_deref() == Some("const P * @")));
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
        for (t, word) in [
            ("typedef int rec [[gnu::mode(DI)]];", "mode"),
            ("typedef float rec [[__gnu__::__vector_size__(16)]];", "vector_size"),
            ("typedef int (*rec)(int) [[gnu::ms_abi]];", "ms_abi"),
            ("typedef int (*rec [[gnu::ms_abi]])(int);", "ms_abi"),
        ] {
            assert!(typed(t).unwrap_err().starts_with(&format!("rec is refused: '{word}' changes how")), "{t}");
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
    fn an_if_in_a_parameter_list_leaves_the_head_unreadable() {
        // Its name is known, so an export says that its signature can't be read; what follows is found.
        for list in ["int a\n#ifdef A\n, int b\n#endif\n", "int a,\n#ifdef A\nint b\n#else\nlong b\n#endif\n"] {
            let defs = definitions(&format!("int f({list}) {{ return a; }}\nint g(void) {{ return 1; }}\n"), Dialect::C, &[]);
            assert_eq!(defs.iter().map(|d| (&*d.name, d.head.is_ok())).collect::<Vec<_>>(), [("f", false), ("g", true)], "{list}");
            assert_eq!(star_skip(&[&defs[0]]).as_deref(), Some("its signature cannot be read"));
        }
        // Parentheses that each part opens are open once.
        assert_eq!(names("#if A\nint f(int a,\n#elif B\nint f(long a,\n#else\nint f(\n#endif\n int b) { }\nint g(void) { }"), ["f", "g"]);
        assert_eq!(names("#endif\n#else\nint f(int a) { }"), ["f"]);
        // Braces the same, in a body too; one that not every part opens is closed where another `#if` closes it.
        for (body, found) in [
            ("#if A\nint f(int a) {\n#else\nint g(int a) {\n#endif\n return a; }\nint h(void) { }", &["f", "g", "h"][..]),
            ("int f(int a) {\n#if A\n if (a) {\n#elif B\n if (!a) {\n#else\n while (a) {\n#endif\n } }\nint g(void) { }", &["f", "g"]),
            ("int f(int a) {\n#if A\n {\n#else\n a++;\n#endif\n#if A\n }\n#endif\n int inner(void) { }\n}\nint g(void) { }", &["f", "g"]),
            ("int f(int a) {\n#if A\n a++;\n#else\n {\n#endif\n#if !A\n }\n#endif\n int inner(void) { }\n}\nint g(void) { }", &["f", "g"]),
        ] {
            assert_eq!(names(body), found, "{body}");
        }
    }

    #[test]
    fn types_that_are_others_for_the_compiler() {
        // 15.4: such a type is a pointer's target only; `f()` is a function with one that has no name.
        let body = "typedef struct { int a; } t;\nint at(t* p) { }\nint by(t v) { }\nint fn(int (*g)(int)) { }\nint ok(int a) { }";
        let defs = definitions(body, Dialect::C, &["fn()".into(), "t".into()]);
        let why = |k: usize| star_skip(&[&defs[k]]);
        assert_eq!((why(0), why(3)), (None, None));
        assert_eq!(why(1).unwrap(), format!("t is refused: {}", cdecl::UNLIKE));
        assert_eq!(why(2).unwrap(), format!("one of its types: {}", cdecl::UNLIKE));
        assert!(definitions(body, Dialect::C, &[]).iter().all(|d| star_skip(&[d]).is_none()));
    }

    #[test]
    fn the_inside_of_extern_c_is_top_level() {
        let guarded = "#ifdef __cplusplus\nextern \"C\" {\n#endif\ntypedef struct { int x; } spot;\nint f(const spot* s) { }\n#ifdef __cplusplus\n}\n#endif\nint g(spot s) { }";
        for dialect in [Dialect::C, Dialect::Cpp] {
            let defs = definitions(guarded, dialect, &[]);
            assert_eq!(defs.iter().map(|d| (&*d.name, d.head.is_ok(), d.line)).collect::<Vec<_>>(), [("f", true, 5), ("g", true, 9)]);
        }
        // Only that brace and its own end are dropped, and only a linkage's.
        assert_eq!(names("extern \"C\" { int f(int a) { if (a) { } } }\nint g(void) { }"), ["f", "g"]);
        assert_eq!(names("struct s { int (*f)(int); };\nint g(void) { }"), ["g"]);
    }

    #[test]
    fn a_main_that_no_definition_shows() {
        for body in [
            "int main(void) { return 0; }",
            "int twice(x) int x; { return 2 * x; }\nint main(argc, argv)\nint argc;\nchar **argv;\n{ return 0; }",
            "#define BEGIN {\nint main(void) BEGIN return 0; }",
        ] {
            assert!(names_main(body, Dialect::C) && names_main(body, Dialect::Cpp), "{body}");
        }
        for body in ["printf(\"main(\"); // main(", "int main = 3; f(main);", "if (x) { main(); }", "f(main());", "app.main();", "app->main();", "App::main();"] {
            assert!(!names_main(body, Dialect::C) && !names_main(body, Dialect::Cpp), "{body}");
        }
    }

    #[test]
    fn what_star_leaves_out() {
        let defs = definitions("static int s(void) { }\ninline int i(void) { }\nint main(void) { }\nint p(int* x) { }\n#ifdef A\nint two(int a) { }\n#else\nint two(double a) { }\n#endif\n#ifdef B\nint same(int a) { }\n#else\nint same(int b) { }\n#endif\nint ok(int a) { }\n", Dialect::C, &[]);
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
        let defs = definitions(body, Dialect::Cpp, &[]);
        let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["after_raw", "after_sep", "on_line", "thrice", "last"]);
        assert!(defs.iter().all(|d| d.head.is_ok()), "{defs:?}");
        // In C, `R"…"` is a name and a string, as the compiler reads it.
        assert_eq!(cdecl::tokenize_in("R\"(x)\"", false).len(), 2);
        assert_eq!(cdecl::tokenize_in("R\"(x)\"", true).len(), 1);
        // A delimiter longer than 16 characters is no raw string.
        assert_eq!(cdecl::tokenize_in("R\"aaaaaaaaaaaaaaaaa(x)aaaaaaaaaaaaaaaaa\"", true).len(), 2);
        // std::string in and out (15.3's table).
        let one = |body: &str| definitions(body, Dialect::Cpp, &[]).remove(0).head.unwrap();
        let g = one("std::string greet(const std::string& name) { return name; }");
        assert_eq!((g.ret, g.params[0].ty, g.params[0].non_null), (CType::OwnedStr, CType::Str, true));
    }
}
