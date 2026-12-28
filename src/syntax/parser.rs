//! Recursive-descent parser (INTERNALS 4.1, 4.2).
//!
//! Parsing stops at the first error (4.5). Checks that need the whole tree (labels, scopes,
//! `break`/`return` placement) run afterwards in `check.rs` and report every violation.

use std::rc::Rc;

use super::ast::*;
use super::directives;
use super::lexer::{decimal_comma_hint, format_hint, lex, name_text, names_text, quote_hint, DIVISION_HINT, KWARGS_HINT, LABEL_HINT, MERGE_HINT, ONLY_FIXED};
use super::span::{SourceMap, Span};
use super::token::{BraceKind, Delim, FPartTok, Kw, Op, Tok, Token};
use super::Diag;
use crate::ffi::cdecl;

/// Past this many nested expressions, bodies and interpolations the parser stops (4.1).
const MAX_DEPTH: u32 = 256;

/// Past this height of operator and postfix nodes in one expression tree (counting the
/// expression it sits in) the parser stops (4.1): `a + b + …` builds a tree as deep as the chain
/// is long, and later passes recurse over it.
const MAX_LINKS: u32 = 10_000;

pub fn parse_program(sm: &SourceMap, toks: Vec<Token>) -> Result<Vec<Stmt>, Diag> {
    let mut p = Parser { sm, toks, pos: 0, depth: 0, links: 0, peak: 0 };
    let result = p.program();
    result.map_err(|d| misspelled(&p.toks, d.span, sm).unwrap_or_else(|| Diag { hint: d.hint.or_else(|| habit(&p.toks, d.span, sm)), ..d }))
}

/// The error in a file whose tokens the lexer ended at `stop`, mostly a bracket that closes nothing, if
/// the ones before it settle one (3.3): it is where the parser stopped, or at the token before, or
/// others follow. `try { … }` at the end isn't one, as its `catch` could come, nor one whose `catch`
/// comes after a `}` too many; and for `import a, b }` and `(a, b)) => a` the bracket says it better.
/// (Without a `stop` it is any error. `misspelled` isn't asked: it calls the lexer, which calls this.)
pub fn error_before_end(sm: &SourceMap, toks: Vec<Token>, stop: Option<&Diag>) -> Option<Diag> {
    let mut p = Parser { sm, toks, pos: 0, depth: 0, links: 0, peak: 0 };
    let mut d = p.program().err()?;
    let Some(stop) = stop else { return Some(Diag { hint: d.hint.or_else(|| habit(&p.toks, d.span, sm)), ..d }) };
    // The `@export` of a compiled block that ended early comes after it: the error is there.
    let export = p.toks[p.pos..].iter().position(|t| matches!(t.tok, Tok::DirExport));
    if let Some(k) = export.filter(|_| d.message.starts_with("a compiled block without @export")) {
        p.pos += k;
        d = p.program().err()?;
    }
    let (lo, i) = (d.span.lo, p.toks.partition_point(|t| t.span.lo < d.span.lo));
    let follow = p.toks[p.pos..].iter().any(|t| !matches!(t.tok, Tok::Newline | Tok::Semi | Tok::Eof));
    let settled = follow || (lo >= p.prev_span().lo && p.toks.last().is_some_and(|end| lo < end.span.lo));
    let after_names = p.toks[i..].iter().map(|t| &t.tok).find(|t| !matches!(t, Tok::Ident(_) | Tok::Op(Op::Comma) | Tok::Kw(Kw::As)));
    let names = matches!(p.toks[..i].last().map(|t| &t.tok), Some(Tok::Kw(Kw::Import))) && matches!(after_names, Some(Tok::RBrace | Tok::Eof));
    let lost = |k: usize| matches!(p.toks[k].tok, Tok::Kw(Kw::Catch | Kw::Finally)) && !matches!(closed_by(&p.toks, k), Some(Kw::Try | Kw::Catch));
    let rest = sm.file(stop.span.file).text[stop.span.hi as usize..].trim_start();
    let has_catch = d.message.starts_with("try needs a catch") && ((p.pos..p.toks.len()).any(lost) || rest.starts_with("catch") || rest.starts_with("finally"));
    if !settled || names || has_catch || rest.starts_with("=>") && d.span.line == stop.span.line {
        return None;
    }
    let text = |s: Span| &sm.file(s.file).text[s.lo as usize..s.hi as usize];
    let stray = stop.message.starts_with("unmatched");
    // The same bracket right before the error may be the one too many: `max(len("ab")), 3)`, `}} else {`.
    let before = p.toks[..i].iter().rfind(|t| !matches!(t.tok, Tok::Newline));
    let extra = stray
        && before.is_some_and(|t| text(t.span) == text(stop.span))
        && matches!(p.toks.get(i).map(|t| &t.tok), Some(Tok::Op(Op::Comma | Op::FatArrow) | Tok::Kw(Kw::Elif | Kw::Else | Kw::Catch)));
    let hint = d.hint.take().or_else(|| habit(&p.toks, d.span, sm));
    let ended = ended_early(&p.toks, d.span, hint.is_some() && stray, sm);
    d.hint = hint.filter(|_| !extra && ended.is_none());
    if let Some((what, close)) = ended {
        d = d.note(format!("the {what} ended here"), close);
    }
    if stray {
        d = d.note(format!("this `{}` closes nothing", text(stop.span)), stop.span);
    }
    Some(d)
}

/// The block or extern before the error at `at`, and its `}`, if that `}` ended it early, at a `{`
/// missing in its code or a `}` too many: V2 then reads the rest of that code as its own (3.3). It did
/// if an `@export` or `@import` comes after it, if the `}` stands further in or out than the first line,
/// or if the error, with a hint for V2 code (`hinted`), is in the first statement after it, which stands
/// as far in as the block's code.
fn ended_early(toks: &[Token], at: Span, hinted: bool, sm: &SourceMap) -> Option<(String, Span)> {
    let i = toks.partition_point(|t| t.span.lo < at.lo);
    let head = toks[..i].iter().rposition(|t| matches!(t.tok, Tok::BlockHead { .. } | Tok::Kw(Kw::Extern)))?;
    let body = head + toks[head..i].iter().position(|t| matches!(t.tok, Tok::BlockBody(_) | Tok::ExternBody(_)))?;
    let (Tok::BlockBody(raw) | Tok::ExternBody(raw)) = &toks[body].tok else { return None };
    if raw.delim != Delim::Brace || raw.close.lo > at.lo {
        return None;
    }
    let text = &sm.file(raw.close.file).text;
    let indent = |s: Span| text[..s.lo as usize].rsplit('\n').next().map_or(0, |line| line.len() - line.trim_start().len());
    let mut depth = 0;
    let mut after = toks[body + 1..i].iter().skip_while(|t| matches!(t.tok, Tok::Newline | Tok::Semi));
    let next = !after.any(|t| {
        depth += matches!(t.tok, Tok::LBrace(_)) as i32 - matches!(t.tok, Tok::RBrace) as i32;
        depth == 0 && matches!(t.tok, Tok::Newline | Tok::Semi)
    });
    // (One with code on a line of its own is whole: `@py { print(1) }`, not `@py {}` or `@py { // }`.)
    let empty = raw.text.trim().is_empty() || raw.text.trim_start().starts_with("//");
    let whole = !raw.text.contains('\n') && !empty && raw.close.line != at.line;
    let code = raw.text.lines().skip(1).find(|l| !l.trim().is_empty()).map(|l| l.len() - l.trim_start().len());
    let then = toks[body + 1..].iter().find(|t| !matches!(t.tok, Tok::Newline | Tok::Semi)).map(|t| indent(t.span));
    let mut rest = toks[body + 1..].iter().take_while(|t| !matches!(t.tok, Tok::BlockBody(_) | Tok::ExternBody(_)));
    let early = rest.any(|t| matches!(t.tok, Tok::DirExport | Tok::DirImport)) || !whole && (indent(raw.close) != indent(toks[head].span) || next && hinted && code <= then);
    let what = match &toks[head].tok {
        Tok::BlockHead { tag, .. } => format!("@{tag} block"),
        _ => "extern".into(),
    };
    early.then_some((what, raw.close))
}

/// Python's `def f(a, **kwargs)`, written as `func f(a, **kw)` or `(**kw) => …` (2.4).
const KWARGS_PARAM_HINT: &str = "V2 has no **kwargs parameter: take the options as one dict parameter, as in func f(a, opts) { … }";

/// Python's `for root, dirs, files in os.walk(d)` and `for i, (a, b) in …`: V2's loop names one
/// or two (2.4).
const FOR_NAMES_HINT: &str = "a for loop takes one name, or two (index or key, then item): for e in walk(d) { let root = e[0] … }, or loop in a @py block";

/// For a type written after or before a name (2.4).
const NO_TYPES: &str = "V2 has no type annotations";

/// For a word, which may be a type or not, after a function's parameters (2.4).
const NOTHING_BETWEEN: &str = "nothing goes between the ) and the {";

const COLON_HINT: &str = "V2 puts a block in { }, not after a colon: if x > 1 { ... }";

/// Words that are a type where another language declares a name: `let int x`, `f(a string)` (2.4).
const TYPE_WORDS: [&str; 17] =
    ["int", "integer", "float", "double", "number", "string", "str", "bool", "boolean", "char", "long", "auto", "any", "list", "dict", "array", "object"];

const ARROW_TYPES_HINT: &str = "V2 has no type annotations: the parameters are names, as in (a, b) => a + b";

const ELSIF_HINT: &str = "V2 writes elif: } elif x > 0 { ... }";

const EXPORT_HINT: &str = "modules export every top-level name not starting with _";

/// V2's own error types (DOCS 3.9 and 10), which are no names for a `catch` (4.1).
const ERROR_TYPES: [&str; 21] = [
    "Error", "TypeError", "ValueError", "KeyError", "IndexError", "NameError", "ArityError", "IOError", "RecursionError", "ImportError", "AssertionError",
    "UnknownLangError", "LangNotFoundError", "LangCrashError", "TimeoutError", "ExitError", "ConvertError", "BuildError", "ForeignError", "ProtocolError", "LibraryError",
];

/// For a `catch` that names the error's type; `None` for several of them, or a condition (2.4). (An error of
/// another language has its type there in `foreign_type`.)
pub(super) fn catch_hint(kind: Option<&str>) -> String {
    match kind {
        // Other languages' types of every error.
        Some("Error" | "Exception" | "Throwable" | "BaseException" | "unknown" | "any") => "V2 catches every error: catch e { … }".into(),
        Some(kind) if ERROR_TYPES.contains(&kind) => format!("V2 catches every error: catch e {{ if e.type == \"{kind}\" {{ … }} else {{ throw e }} }}"),
        _ => "V2 catches every error: catch e { … }, then test e.type, or e.foreign_type for an error of another language".into(),
    }
}

/// What V2 writes for Python or JavaScript written out of habit, from the tokens where a syntax
/// error stopped (4.3): `def f(`, `var x`, `and`, `x is None`, `i++`, `i--`, `===`, `if x:`,
/// `function(x) {`, `class P {`, `switch x {`.
fn habit(toks: &[Token], at: Span, sm: &SourceMap) -> Option<String> {
    let i = toks.iter().position(|t| t.span.file == at.file && t.span.lo == at.lo)?;
    let tok = |back: usize| i.checked_sub(back).map(|j| &toks[j].tok);
    let word = |back: usize| match tok(back) {
        Some(Tok::Ident(w)) => Some(&**w),
        _ => None,
    };
    let op = |back: usize| match tok(back) {
        Some(Tok::Op(o)) => Some(*o),
        _ => None,
    };
    let next = toks.get(i + 1).map(|t| &t.tok);
    let next_op = match next {
        Some(Tok::Op(o)) => Some(*o),
        _ => None,
    };
    // The word before is the name that this `let` or `const` declares.
    let declares = match tok(2) {
        Some(Tok::Kw(kw @ (Kw::Let | Kw::Const))) => Some(*kw),
        _ => None,
    };
    // No space between a token and the one after it.
    let touching = |j: usize| toks.get(j + 1).is_some_and(|t| t.span.lo == toks[j].span.hi);
    let ends_line = matches!(tok(0), Some(Tok::Newline | Tok::Semi | Tok::Eof | Tok::RBrace));
    // `Let x = 1`, `} Else {`: a keyword written with a capital, at a statement's start.
    let starts = |back: usize| i.checked_sub(back + 1).is_none_or(|j| matches!(toks[j].tok, Tok::Newline | Tok::Semi | Tok::RBrace | Tok::LBrace(_)));
    let capital = |w: Option<&str>| {
        const KEYWORDS: [&str; 15] = ["let", "const", "func", "return", "if", "elif", "else", "while", "for", "break", "continue", "try", "catch", "finally", "throw"];
        w.filter(|w| w.chars().next().is_some_and(char::is_uppercase)).map(str::to_lowercase).filter(|l| KEYWORDS.contains(&l.as_str()))
    };
    if let Some(kw) = capital(word(1)).filter(|_| starts(1)).or_else(|| capital(word(0)).filter(|_| starts(0))) {
        return Some(format!("V2's own words are written in small letters: {kw}"));
    }
    // The bracket still open where the parser stopped (`idxmax()` before it is closed).
    let (open_at, start) = around(toks, i);
    let opener = open_at.map(|j| &toks[j].tok);
    let paren = open_at.filter(|_| matches!(opener, Some(Tok::Op(Op::LParen))));
    // It is a call's or an index's, not one that groups or starts a list.
    let applied = open_at.and_then(|j| j.checked_sub(1)).is_some_and(|j| matches!(toks[j].tok, Tok::Ident(_) | Tok::Op(Op::RParen | Op::RBracket) | Tok::Str(_)));
    let after_value = match tok(1) {
        Some(Tok::Int(_) | Tok::Float(_) | Tok::Str(_) | Tok::Bytes(_) | Tok::FStr(_) | Tok::Ident(_) | Tok::BlockBody(_) | Tok::RBrace) => true,
        Some(Tok::Kw(kw)) => matches!(kw, Kw::True | Kw::False | Kw::Null),
        Some(Tok::Op(op)) => matches!(op, Op::RParen | Op::RBracket),
        _ => false,
    };
    let close = paren.and_then(|j| closing(toks, j));
    let closes_typed = !applied && close.is_some_and(|k| return_type(toks, k + 1));
    // `xs.sort((a, b)) => b - a)`: a function's parameters, and a bracket too many after them.
    let before_arrow = close.and_then(|k| toks[k..].iter().find(|t| !matches!(t.tok, Tok::Op(Op::RParen)))).is_some_and(|t| matches!(t.tok, Tok::Op(Op::FatArrow)));
    // Python's tuples, comprehensions and unpacking.
    match tok(0) {
        // `[1,, 2]`, `f(, 1)`: a value is missing.
        Some(Tok::Op(Op::Comma)) if !after_value => return None,
        // `(a, b): number => …`: a return type.
        Some(Tok::Op(Op::Comma)) if closes_typed => return Some(ARROW_TYPES_HINT.into()),
        Some(Tok::Op(Op::Comma)) if before_arrow => return None,
        Some(Tok::Op(Op::Comma)) if paren.is_some() => return Some("V2 has no tuples: write a list, as in [1, 2]".into()),
        // `df.loc[r, "col"]`, `a[i, j]`: an index takes one key.
        Some(Tok::Op(Op::Comma)) if matches!(opener, Some(Tok::Op(Op::LBracket))) && applied => {
            return Some("an index takes one key: write x[a][b], or, for a pandas or numpy handle, do it in a block, as in @py(df) { df.loc[r, \"col\"] }".into())
        }
        // `let preis = 19,99`, `x = 2,5`, `if x > 2,5 {`: a decimal comma where one expression ends
        // (`1,500`: or thousands).
        Some(Tok::Op(Op::Comma)) if decimal_comma(toks, i, sm).is_some() => return decimal_comma(toks, i, sm),
        Some(Tok::Op(Op::Comma)) if opener.is_none() && matches!(toks[start].tok, Tok::Kw(Kw::Let | Kw::Const)) => {
            return Some("V2 declares one name per let: let a = 1, then let b = 2 (or one list, let ab = [1, 2])".into())
        }
        Some(Tok::Op(Op::Comma)) if opener.is_none() && matches!(toks[start].tok, Tok::Kw(Kw::Return)) => {
            return Some("V2 returns one value: return a list, as in return [a, b]".into())
        }
        Some(Tok::Kw(Kw::For)) if opener.is_some() && after_value => {
            return Some("V2 has no comprehensions: write xs.map(x => x * 2), or xs.filter(x => x > 0)".into())
        }
        _ => {}
    }
    let hint = match (word(1), word(0), op(0)) {
        (Some("fn" | "def" | "function" | "fun" | "sub"), Some(name), _) => format!("V2 writes functions as func {name}(a, b) {{ ... }}"),
        (Some("var"), Some(_), _) => "V2 declares variables with let: let x = 1".into(),
        // Rust's `let mut n = 0`.
        (Some("mut"), Some(name), _) if declares.is_some() => format!("V2 has no mut: a let can change, so write let {name} = …"),
        // `let int x = 5`, `let x int = 5`; `let mein name = 1`, `let mein-name = 1`: a name is one
        // word.
        (Some(first), Some(second), _) if declares.is_some() => {
            let (kw, two) = (declares.unwrap_or(Kw::Let).as_str(), format!("{first}_{second}"));
            match [(first, second), (second, first)].into_iter().find(|(ty, _)| TYPE_WORDS.contains(ty) && next_op != Some(Op::FatArrow)) {
                Some((_, name)) => format!("{NO_TYPES}: write {kw} {name} = … (or, for a name of two words, {kw} {two} = …)"),
                None => format!("a name is one word, without spaces: {two}"),
            }
        }
        // C's `int x = 5` and `int f(int a) {`.
        (Some(ty), Some(name), _) if starts(1) && TYPE_WORDS.contains(&ty) && next_op == Some(Op::Eq) => format!("{NO_TYPES}: write let {name} = …"),
        (Some(ty), Some(name), _) if starts(1) && TYPE_WORDS.contains(&ty) && next_op == Some(Op::LParen) => format!("V2 writes functions as func {name}(a, b) {{ ... }}"),
        (Some(first), _, Some(Op::Minus)) if declares.is_some() && matches!(toks.get(i + 1).map(|t| &t.tok), Some(Tok::Ident(_))) => {
            let second = match toks.get(i + 1).map(|t| &t.tok) {
                Some(Tok::Ident(w)) => w.to_string(),
                _ => "name".into(),
            };
            format!("a name can't have a - in it: {first}_{second}")
        }
        // `elif` or `else` with no `if` before it, or a second `else`.
        _ if matches!(tok(0), Some(Tok::Kw(Kw::Elif))) && starts(0) => "elif goes right after an if's }: if x { ... } elif y { ... }".into(),
        _ if matches!(tok(0), Some(Tok::Kw(Kw::Else))) && starts(0) => match closed_by(toks, i) {
            Some(Kw::Else) => "an if has one else, at its end: for more cases, put elif x { ... } before it",
            // Python's `for … else` and `try … except … else`.
            Some(Kw::For | Kw::While) => "V2's loops have no else: set a variable in the loop, and test it after",
            Some(Kw::Try | Kw::Catch | Kw::Finally) => "V2's try has no else: put that code at the end of the try's body",
            _ => "else goes right after an if's }: if x { ... } else { ... }",
        }
        .into(),
        _ if matches!(tok(0), Some(Tok::Kw(Kw::Catch))) && closed_by(toks, i) == Some(Kw::Catch) => {
            "a try has one catch, for every error: catch e { … }, then test e.type".into()
        }
        _ if matches!(tok(0), Some(Tok::Kw(Kw::Catch))) && closed_by(toks, i) == Some(Kw::Finally) => "the catch goes before the finally: try { ... } catch e { ... } finally { ... }".into(),
        // Python's `raise` and Ruby's, alone.
        _ if ends_line && matches!(tok(1), Some(Tok::Kw(Kw::Throw))) => "throw needs an error: throw e passes a caught one on, throw error(\"ValueError\", \"text\") makes a new one".into(),
        // `quadrat(x) {`: a function written without func.
        _ if matches!(tok(0), Some(Tok::LBrace(_))) && matches!(tok(1), Some(Tok::Op(Op::RParen))) && {
            let j = line_start(toks, i);
            // Other languages' statements that look the same keep their own hints.
            let other = matches!(&toks[j].tok, Tok::Ident(w) if matches!(&**w, "switch" | "match" | "foreach" | "elseif" | "elsif" | "unless" | "until" | "with" | "using" | "lock" | "synchronized"));
            matches!(toks[j].tok, Tok::Ident(_)) && !other && parameters(toks, j + 1).is_some()
        } =>
        {
            let name = first_word_of_line(toks, i).unwrap_or("name");
            format!("a function is written with func: func {name}(…) {{ ... }}")
        }
        // JavaScript's and Python's `await f()`.
        (Some("await"), Some(name), _) => format!("V2 has no await: when a call returns a Promise or a coroutine, V2 waits for its result, so write {name}(…)"),
        (_, Some("and" | "or"), _) => "V2 writes and, or and not as &&, || and !".into(),
        (_, Some("is"), _) => "V2 compares with == and !=, as in x == null".into(),
        (Some("lambda"), Some(_), _) => "V2 writes an anonymous function as x => x * 2".into(),
        // JavaScript's `export { mean }`, `export func f() {`.
        (Some("export"), _, _) if starts(1) => EXPORT_HINT.into(),
        (Some("class"), Some(_), _) => "V2 has no classes: keep the data in a dict and write functions for the rest, or write the class in a @py or @js block".into(),
        // `switch x {`, Python's `match x:`; `switch (x) {` parses as a call, then stops at `{`.
        (Some("switch" | "match"), Some(_), _) => "V2 has no switch or match: write if x == 1 { ... } elif x == 2 { ... } else { ... }".into(),
        _ if matches!(tok(0), Some(Tok::LBrace(_))) && first_word_of_line(toks, i) == Some("switch") => "V2 has no switch or match: write if x == 1 { ... } elif x == 2 { ... } else { ... }".into(),
        // `throw new Error("bad")`, `raise new Error("bad")`.
        (Some("new"), Some(_), _) if matches!(tok(2), Some(Tok::Kw(Kw::Throw))) => without_new(toks, i, sm),
        (Some("raise"), Some("new"), _) if matches!(next, Some(Tok::Ident(_))) => without_new(toks, i + 1, sm),
        // `raise ValueError("bad")`; `raise e` and `raise error("T", "m")` keep their value, and Ruby's
        // `raise "bad" if x < 0` its condition.
        (Some("raise"), _, _) if matches!(tok(0), Some(Tok::Ident(_) | Tok::Str(_) | Tok::FStr(_))) => {
            let (value, end) = expression(toks, i, sm);
            let throw = match error_type(toks, i) {
                Some((kind, at)) => format!("throw error(\"{kind}\", {})", message_after(toks, at, sm)),
                None => format!("throw {value}"),
            };
            match toks.get(end).map(|t| &t.tok) {
                Some(Tok::Kw(Kw::If)) => format!("V2 writes the condition first: if {} {{ {throw} }}", expression(toks, end + 1, sm).0),
                _ => format!("V2 throws an error with {throw}"),
            }
        }
        // `new Error("bad")` as a value, `new Foo()`.
        (Some("new"), Some(kind), _) if ERROR_TYPES.contains(&kind) => format!("V2 has no new: make an error with error(\"{kind}\", {})", message_after(toks, i, sm)),
        (Some("new"), Some(kind), _) => format!("V2 has no new: call it, as in {kind}(…)"),
        // JavaScript's `===`, `!==` and `a ??= 5`, Rust's `..=`; `x =< 2`, `x < = 2`.
        (_, _, Some(Op::Eq)) if op(1) == Some(Op::EqEq) => "V2 compares with == (there is no ===)".into(),
        (_, _, Some(Op::Eq)) if op(1) == Some(Op::Ne) => "V2 compares with != (there is no !==)".into(),
        (_, _, Some(Op::Eq)) if op(1) == Some(Op::QQ) => format!("V2 has no ??=: write {0} = {0} ?? …", word(2).unwrap_or("x")),
        (_, _, Some(Op::Eq)) if op(1) == Some(Op::DotDot) => "a..b leaves out b: for 1, 2 and 3 write 1..4".into(),
        (_, _, Some(Op::Eq)) if next_op == Some(Op::Lt) => "V2 compares with <= (there is no =<)".into(),
        (_, _, Some(Op::Eq)) if op(1) == Some(Op::Lt) => "<= is one sign, without a space: x <= 2".into(),
        (_, _, Some(Op::Eq)) if op(1) == Some(Op::Gt) => ">= is one sign, without a space: x >= 2".into(),
        // Python's `f(x, key=1)`.
        (Some(name), _, Some(Op::Eq)) if paren.is_some() && applied && matches!(op(2), Some(Op::Comma | Op::LParen)) => format!("V2 writes a named argument as name: value, as in f(x, {name}: 2)"),
        // `if x = 2 {`, `while x = 1 {`: a comparison written with one `=`, unless its value is
        // compared, as in C's `while ((line = input()) != null) {`.
        (_, _, Some(Op::Eq)) if matches!(toks[start].tok, Tok::Kw(Kw::If | Kw::Elif | Kw::While)) => match paren.and_then(|j| after_parens(toks, j)) {
            Some(Tok::Op(Op::EqEq | Op::Ne | Op::Lt | Op::Gt | Op::Le | Op::Ge)) => "V2 has no assignment inside an expression: write it on a line of its own",
            _ if next_op == Some(Op::Bang) && touching(i) => "V2 compares with != (there is no =!)",
            _ => "V2 compares with ==, as in if x == 2 { ... }",
        }
        .into(),
        // Python's `"big" if x > 2 else "small"`.
        _ if matches!(tok(0), Some(Tok::Kw(Kw::If))) && !matches!(tok(1), None | Some(Tok::Newline | Tok::Semi | Tok::LBrace(_) | Tok::RBrace | Tok::Kw(Kw::Else | Kw::Func))) => {
            "V2 writes a conditional value as cond ? a : b, as in x > 2 ? \"big\" : \"small\"".into()
        }
        (Some("print"), _, _) if matches!(tok(0), Some(Tok::Str(_) | Tok::FStr(_) | Tok::Ident(_) | Tok::Int(_) | Tok::Float(_))) => {
            "print is a function in V2: print(\"hello\")".into()
        }
        _ if matches!(tok(0), Some(Tok::Kw(Kw::From))) && matches!(tok(1), None | Some(Tok::Newline | Tok::Semi)) => {
            from_import_hint(&toks[i + 1..]).unwrap_or_else(|| "V2 imports a name with import mean from py.statistics".into())
        }
        // `js.date-fns`: a package name with `-` goes in quotes, the whole name as written.
        (_, _, Some(Op::Minus)) if word(1).is_some() && op(2) == Some(Op::Dot) && matches!(word(3), Some("js" | "py" | "ts")) => {
            let name = dashed_name(&sm.file(toks[i - 1].span.file).text, toks[i - 1].span.lo as usize);
            format!("a package name with - goes in quotes: {}.\"{name}\"", word(3).unwrap_or("js"))
        }
        // `if len(x) => 1 {`, `else => {`, `catch e => {`.
        (_, _, Some(Op::FatArrow)) if opener.is_none() && matches!(toks[start].tok, Tok::Kw(Kw::If | Kw::Elif | Kw::Else | Kw::While | Kw::For | Kw::Try | Kw::Catch | Kw::Finally)) => {
            arrow_hint(toks, i, "if")
        }
        // `f(x) => …`: something other than parameters before `=>`.
        (_, _, Some(Op::FatArrow)) => "the parameters come before =>: x => x * 2, or (a, b) => a + b".into(),
        // Python's `xs[::2]`, `xs[1:5:2]`.
        (_, _, Some(Op::Colon)) if slice_step(toks, i) => {
            "V2 slices have no step: xs[a:b] takes the items from a up to b (a @py block has xs[::2])".into()
        }
        // JavaScript's `[0, ...a]`.
        (_, _, Some(Op::Ellipsis)) if matches!(op(1), Some(Op::Comma | Op::LBracket)) => "... spreads a list into a call's arguments only: join lists with +, as in [0] + a".into(),
        // Python's `f(x, **opts)` and `def f(a, **kwargs)`; a grouping's `(**x)` gets neither.
        (_, _, Some(Op::StarStar)) if matches!(op(1), Some(Op::Comma | Op::LParen)) && paren.is_some() => {
            let before = |back: usize| open_at.and_then(|j| j.checked_sub(back)).map(|j| &toks[j].tok);
            match (before(2), before(1)) {
                (Some(Tok::Kw(Kw::Func)), Some(Tok::Ident(_))) => KWARGS_PARAM_HINT.into(),
                _ if open_at.is_some_and(|j| matches!(after_parens(toks, j), Some(Tok::Op(Op::FatArrow)))) => KWARGS_PARAM_HINT.into(),
                _ if applied => KWARGS_HINT.into(),
                _ => return None,
            }
        }
        // `i++`, `++i`.
        (_, _, Some(Op::Plus)) if (op(1) == Some(Op::Plus) && touching(i - 1)) || (next_op == Some(Op::Plus) && touching(i)) => "V2 has no ++: write x += 1".into(),
        // Ruby's and Perl's `elsif`, after the `}` or on a line of its own.
        (_, Some("elsif" | "elseif"), _) if matches!(tok(1), Some(Tok::RBrace)) => ELSIF_HINT.into(),
        _ if matches!(&toks[start].tok, Tok::Ident(w) if matches!(&**w, "elsif" | "elseif")) => ELSIF_HINT.into(),
        // Python's and Go's `x := 1`.
        (Some(name), _, Some(Op::Colon)) if next_op == Some(Op::Eq) => format!("V2 declares a name with let {name} = …, and assigns to it with {name} = …"),
        // `let x: number = 5`, `x: int = 5`, `(x: number) => …`, `(x): number => …`.
        (Some(name), _, Some(Op::Colon)) if declares.is_some() => format!("{NO_TYPES}: write {} {name} = …", declares.unwrap_or(Kw::Let).as_str()),
        (Some(name), _, Some(Op::Colon)) if starts(1) && typed_name(toks, i) => format!("{NO_TYPES}: write let {name} = …"),
        (_, _, Some(Op::Colon))
            if closes_typed
                || (op(1) == Some(Op::RParen) && return_type(toks, i))
                || (word(1).is_some() && !applied && matches!(paren.and_then(|j| after_parens(toks, j)), Some(Tok::Op(Op::FatArrow)))) =>
        {
            ARROW_TYPES_HINT.into()
        }
        _ if ends_line && op(1) == Some(Op::Minus) && op(2) == Some(Op::Minus) => "V2 has no --: write x -= 1".into(),
        // `:` continues its line (3.3), so the next token is on a later line.
        (_, _, Some(Op::Colon)) if toks.get(i + 1).is_none_or(|t| matches!(t.tok, Tok::Eof) || t.span.line > at.line) => {
            COLON_HINT.into()
        }
        _ if matches!(tok(0), Some(Tok::LBrace(_))) && anonymous_function_before(toks, i) => {
            "V2 writes an anonymous function as (x) => { ... }".into()
        }
        // `"He said "hi" to me"`: the quote that ends the quotation follows (`"Hello "name` lacks a sign).
        _ => {
            let text = &sm.file(at.file).text;
            let line = text[at.lo as usize..].split('\n').next().unwrap_or("");
            let quoted = line.split_once(['"', '\'']).is_some_and(|(said, _)| said.ends_with(|c: char| c.is_alphanumeric() || ".,!?)…%".contains(c)));
            return quote_hint(text, toks, i).filter(|_| quoted);
        }
    };
    Some(hint)
}

/// The error at `at` where a misspelled keyword is behind it: `whlie n < 3 {`, `retrun x`, `} esle {`. The word starts the statement
/// that V2 can't read, or follows a body's `}`; with the keyword in its place V2 reads on past that line; and the file has the word
/// nowhere as a name (2.4).
fn misspelled(toks: &[Token], at: Span, sm: &SourceMap) -> Option<Diag> {
    const STARTS: [Kw; 15] = [Kw::Let, Kw::Const, Kw::Func, Kw::Return, Kw::If, Kw::Elif, Kw::Else, Kw::While, Kw::For, Kw::Try, Kw::Catch, Kw::Finally, Kw::Throw, Kw::Import, Kw::Extern];
    let i = toks.iter().position(|t| t.span.file == at.file && t.span.lo == at.lo)?;
    let found = match toks[i].tok {
        // `try { … }` without the rest: what comes after it.
        Tok::Kw(Kw::Try) => {
            let mut open = 0i32;
            let end = i + 1 + toks[i + 1..].iter().position(|t| {
                open += matches!(t.tok, Tok::LBrace(_)) as i32 - matches!(t.tok, Tok::RBrace) as i32;
                open == 0
            })?;
            end + 1 + toks[end + 1..].iter().position(|t| !matches!(t.tok, Tok::Newline))?
        }
        _ => i,
    };
    let starts = |j: usize| j.checked_sub(1).is_none_or(|j| matches!(toks[j].tok, Tok::Newline | Tok::Semi | Tok::RBrace | Tok::LBrace(BraceKind::Body)));
    let source = sm.file(at.file);
    // The name `w` at `toks[k]`: inside a statement, called on a line of its own, or in a text's `${…}`.
    let uses = |k: usize, w: &str| match &toks[k].tok {
        Tok::Ident(n) if &**n == w => {
            let called = matches!(toks[k + 1].tok, Tok::Op(Op::LParen));
            !starts(k) || called && matches!(after_parens(toks, k + 1), Some(Tok::Newline | Tok::Semi | Tok::RBrace | Tok::Eof))
        }
        Tok::FStr(_) => {
            let text = &source.text[toks[k].span.lo as usize..toks[k].span.hi as usize];
            let mut code = text.split("${").skip(1).filter_map(|part| part.split('}').next());
            code.any(|c| c.split(|c: char| c != '_' && !c.is_alphanumeric()).any(|n| n == w))
        }
        _ => false,
    };
    [found, around(toks, i).1].into_iter().find_map(|j| {
        let (Tok::Ident(w), word) = (&toks[j].tok, toks[j].span) else { return None };
        // (One letter is a name. The other words have hints of their own.)
        if w.chars().nth(1).is_none() || matches!(&**w, "export" | "match" | "fun" | "elsif" | "elseif") || (0..toks.len()).any(|k| uses(k, w)) {
            return None;
        }
        let next = |n: usize| toks.get(j + n).map(|t| &t.tok);
        // `it "adds" {`, `it("adds") {`: a text alone is no condition.
        let k = 1 + matches!(next(1), Some(Tok::Op(Op::LParen))) as usize;
        let text_alone = matches!(next(k), Some(Tok::Str(_) | Tok::FStr(_))) && matches!(next(2 * k), Some(Tok::LBrace(_)));
        let fits = |kw: &Kw| match kw {
            // `ret s` and `len xs` declare nothing, but `lte x` has the letters of let.
            Kw::Let | Kw::Const => matches!(next(2), Some(Tok::Op(Op::Eq | Op::Colon))) || crate::runtime::error::reordered(w, [kw.as_str()]).is_some(),
            Kw::If | Kw::While => !text_alone,
            _ => true,
        };
        let reads_on = |kw: &Kw| {
            let text = format!("{}{}{}", &source.text[..word.lo as usize], kw.as_str(), &source.text[word.hi as usize..]);
            let mut other = SourceMap::new();
            let id = other.add(source.path.clone(), source.display.clone(), &text);
            let Ok(toks) = lex(&other, id) else { return false };
            let mut p = Parser { sm: &other, toks, pos: 0, depth: 0, links: 0, peak: 0 };
            p.program().err().is_none_or(|d| {
                // An error in the word's own list isn't past the word: `report {`, `a,`, `}`.
                let statement = around(&p.toks, p.toks.partition_point(|t| t.span.lo < d.span.lo)).1;
                let in_list = matches!(next(1), Some(Tok::LBrace(_))) && p.toks[statement].span.lo == word.lo;
                // (Python's `:` for a body is a mistake of its own.)
                let left = &text[d.span.lo as usize..];
                !in_list && (d.span.line > at.line.max(word.line) || left.starts_with(':') && left.len() < source.text.len() - at.lo as usize)
            })
        };
        let (kw, mut hint) = near_keyword(w, STARTS.into_iter().filter(|kw| near_keyword(w, [*kw]).is_some() && fits(kw) && reads_on(kw)))?;
        // `white(x) {` may be a function without its func.
        if matches!(kw, Kw::If | Kw::While) && hint.starts_with("did") && parameters(toks, j + 1).is_some() && matches!(after_parens(toks, j + 1), Some(Tok::LBrace(_))) {
            hint += &format!(" (a function is written with func: func {w}(…) {{ ... }})");
        }
        Some(Diag::new(format!("expected a keyword, found name `{w}`"), word).hint(hint))
    })
}

/// The one of `kws` that `word` is with one or two mistakes, and the hint that names it. (Three, as
/// other names of its length may have, would make a `return` of `require`: 5.9.)
pub(super) fn near_keyword(word: &str, kws: impl IntoIterator<Item = Kw>) -> Option<(Kw, String)> {
    use crate::runtime::error::{did_you_mean, osa, reordered};
    let kws: Vec<&str> = kws.into_iter().map(Kw::as_str).collect();
    let near = did_you_mean(word, kws.iter().copied()).or_else(|| reordered(word, kws.iter().copied()))?;
    let lower = word.to_lowercase();
    let chars = |s: &str| s.chars().collect::<Vec<_>>();
    if osa(&chars(&lower), &chars(near), 2) > 2 {
        return None;
    }
    let hint = if lower == near { format!("V2's own words are written in small letters: {near}") } else { format!("did you mean '{near}'?") };
    Some((Kw::from_text(near)?, hint))
}

/// The bracket still open before `toks[i]` (`(`, `[` or a dict's `{`), and the first token of the
/// statement it is in.
fn around(toks: &[Token], i: usize) -> (Option<usize>, usize) {
    let (mut depth, mut open) = (0usize, None);
    for j in (0..i).rev() {
        match toks[j].tok {
            Tok::Op(Op::RParen | Op::RBracket) | Tok::RBrace => depth += 1,
            Tok::Op(Op::LParen | Op::LBracket) | Tok::LBrace(_) if depth > 0 => depth -= 1,
            Tok::Newline | Tok::Semi | Tok::LBrace(BraceKind::Body) if depth == 0 => return (open, j + 1),
            Tok::Op(Op::LParen | Op::LBracket) | Tok::LBrace(BraceKind::Dict) if open.is_none() => open = Some(j),
            _ => {}
        }
    }
    (open, 0)
}

/// The word whose body the `}` before `toks[i]` closed (`if`, `else`, `for`, `try`, …), on the same
/// line or above it; `None` for a short function's or a dict's, and where no `}` comes before.
fn closed_by(toks: &[Token], i: usize) -> Option<Kw> {
    let end = (0..i).rev().find(|&j| !matches!(toks[j].tok, Tok::Newline))?;
    if !matches!(toks[end].tok, Tok::RBrace) {
        return None;
    }
    // Back over the body, then over its head to the word that starts it.
    let (mut depth, mut head) = (0usize, false);
    for t in toks[..end].iter().rev() {
        match t.tok {
            Tok::Op(Op::RParen | Op::RBracket) | Tok::RBrace => depth += 1,
            Tok::Op(Op::LParen | Op::LBracket) | Tok::LBrace(_) if depth > 0 => depth -= 1,
            Tok::LBrace(BraceKind::Body) if !head => head = true,
            Tok::Kw(kw @ (Kw::If | Kw::Elif | Kw::Else | Kw::While | Kw::For | Kw::Try | Kw::Catch | Kw::Finally | Kw::Func)) if head && depth == 0 => return Some(kw),
            Tok::Op(Op::LParen | Op::LBracket) | Tok::LBrace(_) => return None,
            Tok::Newline | Tok::Semi | Tok::Op(Op::FatArrow) if head && depth == 0 => return None,
            _ => {}
        }
    }
    None
}

/// Whether the `:` at `toks[i]` has a type and an `=` after it on its line: `x: int = 5`.
fn typed_name(toks: &[Token], i: usize) -> bool {
    let line = toks[i].span.line;
    let after = toks[i + 1..].iter().take_while(|t| t.span.line == line && !matches!(t.tok, Tok::Newline | Tok::Semi));
    matches!(toks.get(i + 1).map(|t| &t.tok), Some(Tok::Ident(_) | Tok::Str(_))) && after.clone().any(|t| matches!(t.tok, Tok::Op(Op::Eq)))
}

/// Whether `toks[k]`, after a `)`, is the `:` of a short function's return type, `(x): number => …`.
fn return_type(toks: &[Token], k: usize) -> bool {
    let line = toks[k - 1].span.line;
    let mut after = toks[k..].iter().take_while(|t| t.span.line == line && !matches!(t.tok, Tok::Newline | Tok::Semi | Tok::Op(Op::Comma)));
    after.next().is_some_and(|t| matches!(t.tok, Tok::Op(Op::Colon))) && after.any(|t| matches!(t.tok, Tok::Op(Op::FatArrow)))
}

/// How many parameters the brackets that open at `toks[j]` hold, if a function's could hold what is
/// in them: names, with a default or a type, and `...rest`.
fn parameters(toks: &[Token], j: usize) -> Option<usize> {
    let end = if matches!(toks.get(j)?.tok, Tok::Op(Op::LParen)) { closing(toks, j)? } else { return None };
    let (mut depth, mut item, mut count) = (0usize, true, 0usize);
    for k in j + 1..end {
        match toks[k].tok {
            Tok::Op(Op::Comma) if depth == 0 => item = true,
            Tok::Op(Op::Ellipsis) if item => {}
            Tok::Ident(_) if item && matches!(toks[k + 1].tok, Tok::Op(Op::Comma | Op::RParen | Op::Eq | Op::Colon)) => {
                item = false;
                count += 1;
            }
            _ if item => return None,
            Tok::Op(Op::LParen | Op::LBracket) | Tok::LBrace(_) => depth += 1,
            Tok::Op(Op::RParen | Op::RBracket) | Tok::RBrace => depth -= 1,
            _ => {}
        }
    }
    Some(count)
}

/// The `,` at `toks[i]` between two number literals, with no space on either side (`19,99`): a
/// decimal comma, or thousands (`1,500`, `1,500,250`, `1,234,567.89`: the whole run of them), and
/// the hint for the number (2.4).
fn decimal_comma(toks: &[Token], i: usize, sm: &SourceMap) -> Option<String> {
    let text = &sm.file(toks.get(i)?.span.file).text;
    let literal = |t: &Token| match t.tok {
        Tok::Int(_) | Tok::Float(_) => text.get(t.span.lo as usize..t.span.hi as usize),
        _ => None,
    };
    // The `,` at `toks[k]` joins two such literals.
    let joins = |k: usize| match (k.checked_sub(1).and_then(|j| toks.get(j)), toks.get(k), toks.get(k + 1)) {
        (Some(a), Some(comma), Some(b)) => {
            matches!(comma.tok, Tok::Op(Op::Comma)) && a.span.hi == comma.span.lo && comma.span.hi == b.span.lo && literal(a).is_some() && literal(b).is_some()
        }
        _ => false,
    };
    if !joins(i) {
        return None;
    }
    let (mut first, mut last) = (i, i);
    while first >= 2 && joins(first - 2) {
        first -= 2;
    }
    while joins(last + 2) {
        last += 2;
    }
    let groups: Vec<&str> = (first - 1..=last + 1).step_by(2).filter_map(|k| literal(&toks[k])).collect();
    decimal_comma_hint(&groups)
}

/// Python's `from os.path import join, exists as e` as V2 writes it:
/// `V2 imports names with import { join, exists as e } from py.os.path`; `None` for another shape.
fn from_import_hint(toks: &[Token]) -> Option<String> {
    let mut it = toks.iter().map(|t| &t.tok).peekable();
    let Some(Tok::Ident(first)) = it.next() else { return None };
    let mut module = first.to_string();
    while matches!(it.peek(), Some(Tok::Op(Op::Dot))) {
        it.next();
        let Some(Tok::Ident(seg)) = it.next() else { return None };
        module.push('.');
        module.push_str(seg);
    }
    if !matches!(it.next(), Some(Tok::Kw(Kw::Import))) {
        return None;
    }
    let mut names = Vec::new();
    while let Some(Tok::Ident(n)) = it.next() {
        let mut item = n.to_string();
        if matches!(it.peek(), Some(Tok::Kw(Kw::As))) {
            it.next();
            let Some(Tok::Ident(alias)) = it.next() else { return None };
            item = format!("{item} as {alias}");
        }
        names.push(item);
        if !matches!(it.peek(), Some(Tok::Op(Op::Comma))) {
            break;
        }
        it.next();
    }
    if names.is_empty() {
        return None;
    }
    // (`from py.statistics import mean`: already as V2 writes the module.)
    let py = if ["py.", "js.", "ts.", "lua."].iter().any(|l| module.starts_with(l)) { "" } else { "py." };
    Some(format!("V2 imports names with import {} from {py}{module}", names_text(&names)))
}

/// The error type that `raise ValueError(…)` or `throw new errors.NotFound(…)` names at `toks[i]`,
/// and where its last word is: a name with a capital that is no variable, parameter or function of
/// this file. (An import may be: V2 can't throw what another language's class makes.)
fn error_type(toks: &[Token], i: usize) -> Option<(&str, usize)> {
    let mut at = i;
    while let (Some(Tok::Op(Op::Dot)), Some(Tok::Ident(_))) = (toks.get(at + 1).map(|t| &t.tok), toks.get(at + 2).map(|t| &t.tok)) {
        at += 2;
    }
    // (Ruby's `ArgumentError.new("bad")`.)
    let name = if at > i && matches!(&toks[at].tok, Tok::Ident(w) if &**w == "new") { at - 2 } else { at };
    let Tok::Ident(w) = &toks[name].tok else { return None };
    // With let, const or func; a catch's or a loop's; a parameter.
    let declared = |k: usize| {
        let before = |j: usize, back: usize| j.checked_sub(back).map(|j| &toks[j].tok);
        matches!(before(k, 1), Some(Tok::Kw(Kw::Let | Kw::Const | Kw::Func | Kw::Catch | Kw::For)))
            || matches!(toks[k + 1].tok, Tok::Op(Op::FatArrow) | Tok::Kw(Kw::In))
            || around(toks, k).0.filter(|&j| matches!(toks[j].tok, Tok::Op(Op::LParen))).is_some_and(|j| {
                matches!(before(j, 1), Some(Tok::Kw(Kw::Catch))) || matches!(before(j, 2), Some(Tok::Kw(Kw::Func))) || matches!(after_parens(toks, j), Some(Tok::Op(Op::FatArrow)))
            })
    };
    let own = name == i && (0..toks.len()).any(|k| matches!(&toks[k].tok, Tok::Ident(n) if n == w) && declared(k));
    (w.starts_with(char::is_uppercase) && !own).then_some((&**w, at))
}

/// The code at `span` as it is written, or `…` where it goes over several lines.
fn written(sm: &SourceMap, span: Span) -> &str {
    let text = &sm.file(span.file).text[span.lo as usize..span.hi as usize];
    if text.contains('\n') { "…" } else { text }
}

/// The expression that starts at `toks[i]`, as written, and where the token after it is; `…` where
/// more than Ruby's `if` or Python's `from` comes after it.
fn expression<'a>(toks: &[Token], i: usize, sm: &'a SourceMap) -> (&'a str, usize) {
    let mut p = Parser { sm, toks: toks[i..].to_vec(), pos: 0, depth: 0, links: 0, peak: 0 };
    let whole = p.expr().is_ok() && matches!(p.peek(), Tok::Newline | Tok::Semi | Tok::RBrace | Tok::Eof | Tok::Kw(Kw::If | Kw::From));
    (if whole { written(sm, toks[i].span.to(p.prev_span())) } else { "…" }, i + p.pos)
}

/// The message of `raise ValueError("bad")` as written, `…` for one that isn't a string alone
/// (`"no " + name`), and `"text"` where there is none.
fn message_after<'a>(toks: &[Token], i: usize, sm: &'a SourceMap) -> &'a str {
    let tok = |after: usize| toks.get(i + after).map(|t| &t.tok);
    match (tok(1), tok(2), tok(3)) {
        (Some(Tok::Op(Op::LParen)), Some(Tok::Str(_) | Tok::FStr(_)), Some(Tok::Op(Op::RParen | Op::Comma))) => written(sm, toks[i + 2].span),
        (Some(Tok::Op(Op::LParen)), Some(first), _) if !matches!(first, Tok::Op(Op::RParen)) => "…",
        _ => "\"text\"",
    }
}

/// For `throw new ValueError("bad")`, with the name at `toks[i]` (2.4).
fn without_new(toks: &[Token], i: usize, sm: &SourceMap) -> String {
    match error_type(toks, i) {
        Some((kind, at)) => {
            let message = message_after(toks, at, sm);
            format!("V2 has no new: throw error(\"{kind}\", {message}), or throw {message} for a plain Error")
        }
        None => format!("V2 has no new: throw {}", expression(toks, i, sm).0),
    }
}

/// The package name written at byte `lo` of `text`, with its dashes and digits (`date-fns`,
/// `utf-8-validate`, `is-in-browser`), up to a space or a character no package name has.
fn dashed_name(text: &str, lo: usize) -> String {
    let rest = &text[lo..];
    let end = rest.find(|c: char| c.is_whitespace() || "{}()[],;\"'".contains(c)).unwrap_or(rest.len());
    rest[..end].trim_end_matches('.').to_string()
}

/// A package selector as V2 writes it, from the text after `from` (2.4): `py.os.path`,
/// `js."date-fns"` (a name V2 can't read bare goes in quotes), and a quoted name, JavaScript's
/// `from "dayjs"` or a selector quoted whole, as `js.dayjs`; `None` for anything else (a block
/// label, `@py`).
pub(crate) fn package_selector(text: &str) -> Option<String> {
    let inner = text.strip_prefix('"').and_then(|t| t.strip_suffix('"'));
    let (lang, rest) = match (inner, inner.unwrap_or(text).split_once('.')) {
        (_, Some((lang @ ("py" | "js" | "ts"), rest))) if !rest.is_empty() => (lang, rest),
        (Some(name), _) if !name.is_empty() => ("js", name),
        _ => return None,
    };
    let quote = |name: &str| {
        if name.starts_with('"') || super::lexer::is_plain_name(name) {
            name.to_string()
        } else {
            format!("\"{name}\"")
        }
    };
    if lang != "py" {
        // An npm name is one segment, dots and all.
        return Some(format!("{lang}.{}", quote(rest)));
    }
    let (mut segments, mut cur, mut quoted) = (Vec::new(), String::new(), false);
    for c in rest.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                cur.push(c);
            }
            '.' if !quoted => segments.push(quote(&std::mem::take(&mut cur))),
            _ => cur.push(c),
        }
    }
    segments.push(quote(&cur));
    Some(format!("py.{}", segments.join(".")))
}

/// Another .v2 file, named where a package goes: V2's own import of it, the whole file, with
/// `alias` or the file's name, and how a name from it is reached (2.4).
pub(crate) fn v2_file_hint(path: &str, alias: Option<&str>, name: Option<&str>) -> String {
    let stem = path.rsplit('/').next().unwrap_or(path).trim_end_matches(".v2");
    let alias = alias.map_or_else(|| alias_for(stem), str::to_string);
    let then = name.map(|n| format!(", then {alias}.{n}(…)")).unwrap_or_default();
    format!("another .v2 file is imported whole: import {} as {alias}{then}", crate::runtime::value::quoted_text(path))
}

/// Python's `import numpy as np` (or `import os.path`) as V2 writes it.
fn python_module_hint(module: &str, alias: &str) -> String {
    format!("a Python module is imported with import py.{module} as {alias}; another .v2 file with import \"./util.v2\" as util")
}

/// A name for `import js."date-fns" as …`: the package's last part, with other characters as `_`.
pub(crate) fn alias_for(package: &str) -> String {
    let last = package.rsplit('/').next().unwrap_or(package);
    let alias: String = last.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect();
    if super::lexer::is_plain_name(&alias) {
        alias
    } else {
        format!("m_{alias}")
    }
}

/// Whether `toks[i]`, a `:`, is a second one inside `[ ]` on its line: a slice with a step.
fn slice_step(toks: &[Token], i: usize) -> bool {
    let (mut depth, mut colons) = (0usize, 0usize);
    for t in toks[..i].iter().rev() {
        match t.tok {
            Tok::Op(Op::RParen | Op::RBracket) | Tok::RBrace => depth += 1,
            Tok::Op(Op::LParen) | Tok::LBrace(_) if depth == 0 => return false,
            Tok::Op(Op::LBracket) if depth == 0 => return colons > 0,
            Tok::Op(Op::LParen | Op::LBracket) | Tok::LBrace(_) => depth -= 1,
            Tok::Op(Op::Colon) if depth == 0 => colons += 1,
            Tok::Newline | Tok::Semi => return false,
            _ => {}
        }
    }
    false
}

/// The index of the token that starts the statement of token `i` on its line.
fn line_start(toks: &[Token], i: usize) -> usize {
    let line = toks[i].span.line;
    let mut j = i;
    while j > 0 && toks[j - 1].span.line == line && !matches!(toks[j - 1].tok, Tok::Newline | Tok::Semi) {
        j -= 1;
    }
    j
}

/// The name that starts the line of token `i`, if a name does.
fn first_word_of_line(toks: &[Token], i: usize) -> Option<&str> {
    let j = line_start(toks, i);
    match &toks[j].tok {
        Tok::Ident(w) => Some(w),
        _ => None,
    }
}

/// Whether the line before `toks[i]` (a `{`) is `function(…)` or `fn(…)`, another language's
/// anonymous function.
fn anonymous_function_before(toks: &[Token], i: usize) -> bool {
    let line = toks[i].span.line;
    let mut j = i;
    while j > 0 && toks[j - 1].span.line == line {
        j -= 1;
        if let (Tok::Ident(w), Some(Tok::Op(Op::LParen))) = (&toks[j].tok, toks.get(j + 1).map(|t| &t.tok)) {
            if matches!(&**w, "function" | "fn") {
                return true;
            }
        }
    }
    false
}

/// Where the head that goes on after `toks[i]` with a type or a value ends: at the body's `{`, on that
/// line or below it, or at Python's `:`. (After the `>` of `list<int>` the lexer takes the `{` for a
/// dict's.)
fn head_end(toks: &[Token], i: usize) -> Option<usize> {
    let line = toks[i].span.line;
    // (The `{` of `: if a {` and of `=> f() else {` is another head's.)
    let goes_on = |&k: &usize| match toks[k].tok {
        Tok::Kw(kw) => matches!(kw, Kw::In | Kw::Null | Kw::True | Kw::False),
        _ => toks[k].span.line == line || matches!(toks[k - 1].tok, Tok::Newline),
    };
    (i + 1..toks.len()).take_while(goes_on).find(|&k| match toks[k].tok {
        Tok::LBrace(kind) => (kind == BraceKind::Body || matches!(toks[k - 1].tok, Tok::Op(Op::Gt) | Tok::Newline)) && around(toks, k).0.is_none(),
        Tok::Op(Op::Colon) => toks.get(k + 1).is_none_or(|t| matches!(t.tok, Tok::Eof) || t.span.line > line),
        _ => false,
    })
}

/// For the `=>` at `toks[i]` in a body's head: `if x == 1 => {`; `if len(x) => 1 {`, a comparison;
/// `if x == 1 => print(1)`, which could be either.
fn arrow_hint(toks: &[Token], i: usize, what: &str) -> String {
    match head_end(toks, i) {
        Some(end) if end == i + 1 => "leave out the =>: a body starts with {".into(),
        Some(_) => format!("V2 compares with >=, as in {what} x >= 3 {{ ... }}"),
        None => "a body starts with {, not with =>".into(),
    }
}

/// The `)` that closes the `(` at `toks[j]`.
fn closing(toks: &[Token], j: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (k, t) in toks.iter().enumerate().skip(j) {
        match t.tok {
            Tok::Op(Op::LParen) => depth += 1,
            Tok::Op(Op::RParen) => {
                depth -= 1;
                if depth == 0 {
                    return Some(k);
                }
            }
            _ => {}
        }
    }
    None
}

/// The token after the `)` that closes the `(` at `toks[j]`: `=>` after a short function's
/// parameters (4.1).
fn after_parens(toks: &[Token], j: usize) -> Option<&Tok> {
    closing(toks, j).and_then(|k| toks.get(k + 1)).map(|t| &t.tok)
}

/// A parameter list: the parameters with their defaults, and `...rest`.
type Params = (Vec<(Name, Option<Expr>)>, Option<Name>);

struct Parser<'a> {
    sm: &'a SourceMap,
    toks: Vec<Token>,
    pos: usize,
    depth: u32,
    /// The height, in chain links (binary operators, postfix steps), at which the node being
    /// parsed will sit: the chains it is an operand of, with their operands so far.
    links: u32,
    /// The highest `links` reached under the operand being measured; a chain's first operand
    /// and each later operand are measured alone, so a finished operand's height is
    /// `peak - links` (see `chain_begin`).
    peak: u32,
}

/// Where a chain started: `links` there, and the caller's `peak`.
struct ChainMark {
    links: u32,
    peak: u32,
}

fn name_of(t: &Token) -> Option<Name> {
    match &t.tok {
        Tok::Ident(n) => Some(Name::new(n.clone(), t.span)),
        _ => None,
    }
}

impl<'a> Parser<'a> {
    // -- token helpers ------------------------------------------------------------------------

    fn peek(&self) -> &Tok {
        &self.toks[self.pos].tok
    }

    fn peek_at(&self, n: usize) -> &Tok {
        &self.toks[(self.pos + n).min(self.toks.len() - 1)].tok
    }

    /// At `(` after the name `lambda`: does a parenthesized list follow that ends in `=>` or a
    /// body `{`, as in another language's `lambda(x) => …`? (16: V2 writes `(x) => …`.)
    fn lambda_follows(&self) -> bool {
        self.at_op(Op::LParen) && matches!(after_parens(&self.toks, self.pos), Some(Tok::Op(Op::FatArrow) | Tok::LBrace(_)))
    }

    /// After `(`: is it a short function's parameter list, closed by a `)` that `=>` follows
    /// (4.1)? Only one that starts as a list of names is looked through (`)`, `...`, a name
    /// before `,`, `)` or `=`, or Python's `*` and `**`); else the `(` groups.
    fn arrow_params(&self) -> bool {
        let starts = matches!(
            (self.peek(), self.peek_at(1)),
            (Tok::Op(Op::RParen | Op::Ellipsis | Op::Star | Op::StarStar), _) | (Tok::Ident(_), Tok::Op(Op::Comma | Op::RParen | Op::Eq))
        );
        starts && matches!(after_parens(&self.toks, self.pos - 1), Some(Tok::Op(Op::FatArrow)))
    }

    fn span(&self) -> Span {
        self.toks[self.pos].span
    }

    fn prev_span(&self) -> Span {
        self.toks[self.pos.saturating_sub(1)].span
    }

    fn bump(&mut self) -> Token {
        // An f-string token holds the tokens of its interpolations: move them out, so nested
        // f-strings are not copied once per level.
        let t = match &mut self.toks[self.pos].tok {
            Tok::FStr(parts) => Token { tok: Tok::FStr(std::mem::take(parts)), span: self.toks[self.pos].span },
            _ => self.toks[self.pos].clone(),
        };
        if self.pos + 1 < self.toks.len() {
            self.pos += 1;
        }
        t
    }

    fn at_op(&self, op: Op) -> bool {
        matches!(self.peek(), Tok::Op(o) if *o == op)
    }

    fn at_kw(&self, kw: Kw) -> bool {
        matches!(self.peek(), Tok::Kw(k) if *k == kw)
    }

    fn expect_op(&mut self, op: Op) -> Result<Span, Diag> {
        if self.at_op(op) {
            Ok(self.bump().span)
        } else {
            Err(Diag::new(format!("expected `{}`, found {}", op.as_str(), self.peek()), self.span()))
        }
    }

    /// After an item of a list: its comma, or nothing where the list's `close` follows (`end`).
    fn comma_or(&mut self, end: bool, close: char) -> Result<(), Diag> {
        if self.at_op(Op::Comma) {
            self.bump();
        } else if !end {
            return Err(Diag::new(format!("expected `,` or `{close}`, found {}", self.peek()), self.span()));
        }
        Ok(())
    }

    fn expect_name(&mut self, what: &str) -> Result<Name, Diag> {
        let t = self.bump();
        name_of(&t).ok_or_else(|| {
            let d = Diag::new(format!("expected {what}, found {}", t.tok), t.span);
            match &t.tok {
                Tok::Kw(k) => d.hint(format!("{} is one of V2's own words: pick another name, as in {}_", k.as_str(), k.as_str())),
                _ => d,
            }
        })
    }

    fn skip_separators(&mut self) {
        while matches!(self.peek(), Tok::Newline | Tok::Semi) {
            self.bump();
        }
    }

    /// Whether the current token starts on the line where the previous token ends. A token
    /// never ends with its own line break, so its `hi` (a char boundary) is on its last line.
    fn on_previous_tokens_line(&self) -> bool {
        let prev = self.prev_span();
        let cur = self.span();
        let (end_line, _) = self.sm.line_col(prev.file, prev.hi);
        prev.file != cur.file || end_line == cur.line
    }

    /// Skip line breaks if the next real token is `kw` (`elif`, `else`, `catch`, `finally`).
    fn newlines_before(&mut self, kw: Kw) -> bool {
        let mut k = self.pos;
        while matches!(self.toks[k].tok, Tok::Newline) && k + 1 < self.toks.len() {
            k += 1;
        }
        if matches!(&self.toks[k].tok, Tok::Kw(x) if *x == kw) {
            self.pos = k;
            true
        } else {
            false
        }
    }

    fn deeper(&mut self) -> Result<(), Diag> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(Diag::new("nested too deeply", self.span()));
        }
        Ok(())
    }

    // A left-associative chain builds its tree bottom-up: the chain so far becomes the left
    // child of each new node. So the height of what is already built (`cur`) is measured, and
    // every node checks its own height on top of where the chain sits.

    /// Start a chain; its first operand is measured alone.
    fn chain_begin(&mut self) -> ChainMark {
        let mark = ChainMark { links: self.links, peak: self.peak };
        self.peak = self.links;
        mark
    }

    /// The height of the operand just parsed.
    fn operand_height(&self) -> u32 {
        self.peak - self.links
    }

    /// A new node above the chain so far (height `cur`): check the limit, and measure the next
    /// operand alone, at the node's depth.
    fn chain_link(&mut self, mark: &ChainMark, cur: u32) -> Result<(), Diag> {
        self.links = mark.links + cur + 1;
        if self.links > MAX_LINKS {
            return Err(Diag::new("expression too long", self.span()).hint("split it into several statements with let"));
        }
        self.peak = self.links;
        Ok(())
    }

    /// The chain's height after a node and its operand (if any).
    fn after_link(&self, cur: u32) -> u32 {
        self.operand_height().max(cur) + 1
    }

    /// End a chain of height `cur`; the caller sees its height through `peak`.
    fn chain_end(&mut self, mark: ChainMark, cur: u32) {
        self.links = mark.links;
        self.peak = mark.peak.max(mark.links + cur);
    }

    /// A binary-only operator: one that can't start an expression (3.3).
    fn binary_only(t: &Tok, next: &Tok) -> bool {
        matches!(
            t,
            Tok::Op(
                Op::Plus
                    | Op::Star
                    | Op::Slash
                    | Op::Percent
                    | Op::StarStar
                    | Op::EqEq
                    | Op::Ne
                    | Op::Lt
                    | Op::Gt
                    | Op::Le
                    | Op::Ge
                    | Op::AndAnd
                    | Op::OrOr
                    | Op::QQ
                    | Op::Question
            ) | Tok::Kw(Kw::In)
        ) || (matches!(t, Tok::Kw(Kw::Not)) && matches!(next, Tok::Kw(Kw::In)))
    }

    /// A line that starts with a binary-only operator does not continue the previous one (3.3).
    fn leading_operator(&self, what: String) -> Diag {
        Diag::new(what, self.span()).hint("end the previous line with the operator")
    }

    // -- statements ---------------------------------------------------------------------------

    /// The whole file.
    fn program(&mut self) -> Result<Vec<Stmt>, Diag> {
        let stmts = self.stmts(false)?;
        match self.peek() {
            Tok::Eof => Ok(stmts),
            other => Err(Diag::new(format!("unexpected {other}"), self.span())),
        }
    }

    /// Statements up to `}` (when `in_body`) or the end of the file (4.1 `stmts`).
    fn stmts(&mut self, in_body: bool) -> Result<Vec<Stmt>, Diag> {
        let mut out = Vec::new();
        loop {
            self.skip_separators();
            match self.peek() {
                Tok::Eof => return Ok(out),
                Tok::RBrace if in_body => return Ok(out),
                _ => {}
            }
            out.push(self.statement()?);
            match self.peek() {
                Tok::Newline | Tok::Semi | Tok::Eof => {}
                Tok::RBrace if in_body => {}
                other => {
                    let mut d = Diag::new(format!("expected end of line, found {other}"), self.span());
                    if self.at_op(Op::DotDot) {
                        d = Diag::new("a..b is only allowed in a for head; use range(a, b)", self.span());
                    }
                    return Err(d);
                }
            }
        }
    }

    /// `{ stmts }` after a header (`what` names it for the hint).
    fn body(&mut self, what: &str) -> Result<Body, Diag> {
        self.deeper()?;
        let misplaced = |p: &Parser| Diag::new("expected {", p.span()).hint(format!("put {{ at the end of the {what} line"));
        let open = match self.peek() {
            // Inside ( [ or a dict no Newline is emitted (3.3), so compare lines directly.
            Tok::LBrace(BraceKind::Body) if self.pos > 0 && !self.on_previous_tokens_line() => return Err(misplaced(self)),
            Tok::LBrace(BraceKind::Body) => self.bump().span,
            Tok::Newline if matches!(self.peek_at(1), Tok::LBrace(_)) => {
                self.bump();
                return Err(misplaced(self));
            }
            Tok::Newline if Self::binary_only(self.peek_at(1), self.peek_at(2)) => {
                self.bump();
                let found = self.peek().clone();
                return Err(self.leading_operator(format!("expected {{, found {found} on the next line")));
            }
            // `if (x == 1) print(x)`: a body on the header's line, without braces.
            Tok::Ident(w) if self.on_previous_tokens_line() && !matches!(&**w, "and" | "or" | "is" | "not" | "then" | "do") && matches!(self.peek_at(1), Tok::Op(Op::LParen | Op::Eq | Op::Dot | Op::PlusEq)) => {
                let d = Diag::new(format!("expected {{, found {}", self.peek()), self.span());
                return Err(d.hint(format!("the body goes in braces, even for one statement: {what} … {{ ... }}")));
            }
            Tok::Kw(Kw::Return | Kw::Break | Kw::Continue | Kw::Throw | Kw::Let) if self.on_previous_tokens_line() => {
                let d = Diag::new(format!("expected {{, found {}", self.peek()), self.span());
                return Err(d.hint(format!("the body goes in braces, even for one statement: {what} … {{ ... }}")));
            }
            other => {
                let d = Diag::new(format!("expected {{, found {other}"), self.span());
                // `if x // y == 3 {`: the `{` is in a comment (3.2).
                let head = self.prev_span();
                let rest = self.sm.file(head.file).text[head.hi as usize..].split('\n').next().unwrap_or("").trim_start();
                return Err(if rest.starts_with("//") && rest.contains('{') { d.hint(DIVISION_HINT) } else { d });
            }
        };
        let stmts = self.stmts(true)?;
        if !matches!(self.peek(), Tok::RBrace) {
            return Err(Diag::new(format!("expected }}, found {}", self.peek()), self.span()));
        }
        let close = self.bump().span;
        self.depth -= 1;
        let funcs = stmts.iter().enumerate().filter(|(_, s)| matches!(s.kind, StmtKind::Func(_))).map(|(i, _)| i).collect();
        Ok(Body { stmts, funcs, layout: None, reusable: false, region: std::cell::OnceCell::new(), span: open.to(close) })
    }

    fn statement(&mut self) -> Result<Stmt, Diag> {
        let start = self.span();
        let kind = match self.peek() {
            Tok::Kw(Kw::Let) => {
                self.bump();
                let name = self.expect_name("a name after `let`")?;
                let value = if self.at_op(Op::Eq) {
                    self.bump();
                    Some(self.expr()?)
                } else {
                    None
                };
                StmtKind::Let(name, value)
            }
            Tok::Kw(Kw::Const) => {
                self.bump();
                let name = self.expect_name("a name after `const`")?;
                if matches!(self.peek(), Tok::Newline | Tok::Semi | Tok::RBrace | Tok::Eof) {
                    return Err(Diag::new("a const needs a value: const NAME = value", self.span()));
                }
                self.expect_op(Op::Eq)?;
                StmtKind::Const(name, self.expr()?)
            }
            Tok::Kw(Kw::If) => {
                self.bump();
                let mut arms = vec![(self.condition("if")?, self.body("if")?)];
                let mut else_ = None;
                loop {
                    if self.newlines_before(Kw::Elif) {
                        self.bump();
                        arms.push((self.condition("elif")?, self.body("elif")?));
                    } else if self.newlines_before(Kw::Else) {
                        self.bump();
                        if self.at_kw(Kw::If) {
                            return Err(Diag::new("V2 writes `else if` as `elif`", self.span()));
                        }
                        else_ = Some(self.body("else")?);
                        break;
                    } else {
                        break;
                    }
                }
                StmtKind::If { arms, else_ }
            }
            Tok::Kw(Kw::While) => {
                self.bump();
                let cond = self.condition("while")?;
                StmtKind::While { cond, body: self.body("while")? }
            }
            Tok::Kw(Kw::For) => self.for_stmt()?,
            Tok::Kw(Kw::Break) => {
                self.bump();
                StmtKind::Break
            }
            Tok::Kw(Kw::Continue) => {
                self.bump();
                StmtKind::Continue
            }
            Tok::Kw(Kw::Return) => {
                self.bump();
                if matches!(self.peek(), Tok::Newline | Tok::Semi | Tok::RBrace | Tok::Eof) {
                    StmtKind::Return(None)
                } else {
                    StmtKind::Return(Some(self.expr()?))
                }
            }
            Tok::Kw(Kw::Throw) => {
                self.bump();
                StmtKind::Throw(self.expr()?)
            }
            Tok::Kw(Kw::Try) => {
                self.bump();
                let body = self.body("try")?;
                let mut catch = None;
                let mut finally = None;
                if self.newlines_before(Kw::Catch) {
                    self.bump();
                    // `catch e { }`, `catch (e) { }` or `catch { }` (3.9).
                    let paren = self.at_op(Op::LParen);
                    let name = if paren || matches!(self.peek(), Tok::Ident(_)) {
                        if paren {
                            self.bump();
                        }
                        let n = self.expect_name("a name for the error")?;
                        // No second type follows: `ValueError | KeyError`.
                        let head = self.toks[self.pos..].iter().take_while(|t| t.span.line == n.span.line && !matches!(t.tok, Tok::LBrace(_)));
                        let types = head.filter(|t| matches!(&t.tok, Tok::Ident(w) if w.starts_with(char::is_uppercase))).count();
                        // Python's `except ValueError:`: that name would hold any error.
                        if ERROR_TYPES.contains(&&*n.text) {
                            let d = Diag::new(format!("expected a name for the error, found the error type `{}`", n.text), n.span);
                            return Err(d.hint(catch_hint((types == 0).then_some(&*n.text))));
                        }
                        // TypeScript's `catch (e: Error)`, Java's `catch (Exception e)`, Python's
                        // `Exception as e` and `(A, B)`; `e if …`.
                        if matches!(self.peek(), Tok::Op(Op::Colon | Op::Comma) | Tok::Ident(_) | Tok::Kw(Kw::As | Kw::If)) {
                            let d = Diag::new(format!("expected {}, found {}", if paren { "`)`" } else { "`{`" }, self.peek()), self.span());
                            let kind = match (self.peek(), self.peek_at(1)) {
                                (Tok::Op(Op::Colon), Tok::Ident(kind)) if self.toks[self.pos + 1].span.line == self.span().line && types < 2 => Some(&**kind),
                                (Tok::Ident(_) | Tok::Kw(Kw::As), _) => Some(&*n.text),
                                _ => None,
                            };
                            return Err(d.hint(catch_hint(kind)));
                        }
                        if paren {
                            self.expect_op(Op::RParen)?;
                        }
                        Some(n)
                    } else {
                        None
                    };
                    catch = Some((name, self.body("catch")?));
                }
                if self.newlines_before(Kw::Finally) {
                    self.bump();
                    finally = Some(self.body("finally")?);
                }
                if catch.is_none() && finally.is_none() {
                    let d = Diag::new("try needs a catch or a finally", start);
                    // Python's `except`, on the same line or the next.
                    let mut k = 0;
                    while matches!(self.peek_at(k), Tok::Newline) {
                        k += 1;
                    }
                    let except = matches!(self.peek_at(k), Tok::Ident(w) if &**w == "except");
                    return Err(if except { d.hint("V2 writes except as catch: try { ... } catch e { ... }") } else { d });
                }
                StmtKind::Try { body, catch, finally }
            }
            Tok::Kw(Kw::Func) if !matches!(self.peek_at(1), Tok::Op(Op::LParen)) => {
                self.bump();
                let name = self.expect_name("a function name after `func`")?;
                let f = self.func_rest(name, start)?;
                StmtKind::Func(Rc::new(f))
            }
            // `import { names } from SELECTOR`, `import NAME from SELECTOR` and `import py.numpy as np` (4.1).
            Tok::Kw(Kw::Import) if matches!(self.peek_at(1), Tok::LBrace(_) | Tok::Ident(_) | Tok::AtTag(_) | Tok::Op(Op::Star)) || self.imports_one() => {
                StmtKind::EngineImport(Rc::new(self.engine_import()?))
            }
            Tok::Kw(Kw::Import) => {
                self.bump();
                let t = self.bump();
                let Tok::Str(path) = t.tok else {
                    return Err(Diag::new(format!("expected a path string after import, found {}", t.tok), t.span).hint("import \"./util.v2\" as util"));
                };
                if !self.at_kw(Kw::As) {
                    return Err(Diag::new("expected `as NAME` after the import path", self.span()).hint("import \"./util.v2\" as util"));
                }
                self.bump();
                StmtKind::Import { path, alias: self.expect_name("a name after `as`")? }
            }
            // Before 11.8 V2 code imported from blocks and packages with `@import`.
            Tok::DirImport => return Err(Diag { hint: self.rewritten_import(), ..Diag::new("in V2 code, @import is written import now", self.span()) }),
            Tok::DirExport => {
                return Err(Diag::new("@export is only valid inside an embedded block", self.span())
                    .hint(EXPORT_HINT))
            }
            Tok::Kw(Kw::Extern) => StmtKind::Extern(Rc::new(self.extern_stmt()?)),
            Tok::BlockHead { .. } => {
                let b = self.block()?;
                self.no_postfix_after_block()?;
                StmtKind::Block(b)
            }
            // `lang NAME { … }`; anywhere else `lang` is a name (4.1).
            Tok::Ident(w) if &**w == "lang" && matches!(self.peek_at(1), Tok::Ident(_)) => self.lang_stmt()?,
            _ => self.expr_or_assign()?,
        };
        Ok(Stmt { kind, span: start.to(self.prev_span()) })
    }

    /// `lang NAME { key: value, … }` (4.1, 17.2): the entries are a dict's, their keys checked
    /// here; the values are expressions, evaluated when the statement runs.
    fn lang_stmt(&mut self) -> Result<StmtKind, Diag> {
        use crate::engines::spec::CUSTOM_KEYS;
        self.bump();
        let name = self.expect_name("a language tag after `lang`")?;
        let tag = name.text.clone();
        if !matches!(self.peek(), Tok::LBrace(BraceKind::Dict)) {
            let d = Diag::new(format!("expected {{ after lang {tag}, found {}", self.peek()), self.span());
            return Err(d.hint(format!("lang {tag} {{ run: \"{tag} {{file}}\" }}")));
        }
        self.bump();
        let mut entries: Vec<(Name, Expr)> = Vec::new();
        for (key, value) in self.dict_entries()? {
            let (key, span) = match key {
                DictKey::Str(k, span) => (k, span),
                DictKey::Computed(e) => return Err(Diag::new(format!("a lang entry's key is one of {}", CUSTOM_KEYS.join(", ")), e.span)),
            };
            if !CUSTOM_KEYS.contains(&&*key) {
                let d = Diag::new(format!("unknown key '{key}' in lang {tag}"), span);
                // define_engine's keys (before 11.6).
                return Err(match &*key {
                    "kind" | "command" => d.hint(format!("the command is the value of run: (a command with {{file}}) or adapter: (the command that starts an adapter), as in lang {tag} {{ run: \"{tag} {{file}}\" }}")),
                    _ => match crate::runtime::error::did_you_mean(&key, CUSTOM_KEYS.iter().copied()) {
                        Some(near) => d.hint(format!("did you mean '{near}'?")),
                        None => d.hint(format!("lang takes {}", CUSTOM_KEYS.join(", "))),
                    },
                });
            }
            if entries.iter().any(|(k, _)| k.text == key) {
                return Err(Diag::new(format!("'{key}' is given twice in lang {tag}"), span));
            }
            entries.push((Name::new(key, span), value));
        }
        let has = |k: &str| entries.iter().any(|(n, _)| &*n.text == k);
        let adapter_at = || entries.iter().find(|(n, _)| &*n.text == "adapter").map_or(name.span, |(n, _)| n.span);
        match (has("run"), has("build"), has("adapter")) {
            (true, _, true) => Err(Diag::new(format!("lang {tag} takes run: or adapter:, not both"), adapter_at())),
            (false, true, true) => Err(Diag::new(format!("lang {tag} takes build: with run: or alone, not with adapter: (an adapter runs the code itself)"), adapter_at())),
            (false, false, false) => Err(Diag::new(format!("lang {tag} needs run: (a command with {{file}}), build: (a command with {{file}} and {{out}}) or adapter: (the command that starts an adapter)"), name.span)
                .hint(format!("lang {tag} {{ run: \"{tag} {{file}}\" }}"))),
            _ => Ok(StmtKind::Lang { name, entries }),
        }
    }

    fn for_stmt(&mut self) -> Result<StmtKind, Diag> {
        self.bump();
        // `for (x in xs) { }`: a head may be wrapped in parentheses (3.7).
        let paren = self.at_op(Op::LParen);
        if paren {
            self.bump();
        }
        // `for [a, b] in …`, `for i, (a, b) in …`: a loop variable that would unpack.
        let unpacks = |at: bool| move |d: Diag| if at { d.hint(FOR_NAMES_HINT) } else { d };
        let at = self.at_op(Op::LBracket);
        // C's `for (let i = 0; i < n; i++)`; `for in xs`.
        let no_name = (paren && !at) || (self.at_kw(Kw::In) && !matches!(self.peek_at(1), Tok::Kw(Kw::In)));
        let first = self.expect_name("a loop variable after `for`").map_err(|d| if no_name { d.hint("for x in xs { … }") } else { unpacks(at)(d) })?;
        let second = if self.at_op(Op::Comma) {
            self.bump();
            let at = self.at_op(Op::LParen) || self.at_op(Op::LBracket);
            Some(self.expect_name("a second loop variable").map_err(unpacks(at))?)
        } else {
            None
        };
        if !self.at_kw(Kw::In) {
            let d = Diag::new(format!("expected `in`, found {}", self.peek()), self.span());
            // Python's `for root, dirs, files in os.walk(d)`: a third name; `for (a, b) in pairs`:
            // no unpacking (2.4).
            let names = second.is_some() && (self.at_op(Op::Comma) || (paren && self.at_op(Op::RParen)));
            // Go's `for i, x := range xs`, C's `for (int i = 0; …)`, Lua's `for i = 1, 3 do`.
            let assigns = self.at_op(Op::Eq) || matches!((self.peek(), self.peek_at(1)), (Tok::Op(Op::Colon) | Tok::Ident(_), Tok::Op(Op::Eq)));
            return Err(match () {
                _ if names => d.hint(FOR_NAMES_HINT),
                _ if assigns => d.hint("V2 counts with for i in 0..10 { … }, and goes over a list with for x in xs { … }"),
                _ => d,
            });
        }
        self.bump();
        self.deeper()?;
        let start = self.ternary()?;
        self.depth -= 1;
        let iter = if self.at_op(Op::DotDot) {
            let dots = self.bump().span;
            if second.is_some() {
                return Err(Diag::new("a range loop takes one variable", dots));
            }
            ForIter::Range(start, self.expr()?)
        } else {
            ForIter::Value(start)
        };
        if paren {
            self.expect_op(Op::RParen)?;
        }
        let body = self.body("for")?;
        Ok(StmtKind::For { first, second, iter, body })
    }

    /// The condition of `if`, `elif` or `while`; a `{` right away means there is none.
    fn condition(&mut self, what: &str) -> Result<Expr, Diag> {
        if matches!(self.peek(), Tok::LBrace(_)) {
            return Err(Diag::new(format!("{what} needs a condition before its {{"), self.span()).hint(format!("as in {what} x < 3 {{ ... }}")));
        }
        let first = self.pos;
        let cond = self.expr()?;
        // `if x => 1 {`, meant as `>=`; `if x => {`.
        if let (ExprKind::Func(_), Some(arrow)) = (&cond.kind, (first..self.pos).find(|&k| matches!(self.toks[k].tok, Tok::Op(Op::FatArrow)))) {
            let d = Diag::new("this condition is a function, which is always true", self.toks[arrow].span);
            return Err(d.hint(arrow_hint(&self.toks, arrow, what)));
        }
        Ok(cond)
    }

    /// After a `{` that follows an operator, so that it reads as a dict's (3.3): that operator,
    /// where the `{` is the body's of an `if`, `elif`, `while` or `for` with a value missing before
    /// it (`if age >= {`).
    fn value_missing(&self) -> Option<&'static str> {
        let at = self.pos - 1;
        let sign = match self.toks[at.checked_sub(1)?].tok {
            Tok::Kw(Kw::In) => "in",
            Tok::Op(Op::Eq | Op::Colon | Op::Comma | Op::LParen | Op::LBracket) => return None,
            Tok::Op(op) => op.as_str(),
            _ => return None,
        };
        // What it holds starts as a dict's entry, or as a statement (an empty body over two lines).
        let entry = match (self.peek(), self.peek_at(1)) {
            (Tok::RBrace, _) => self.span().line == self.toks[at].span.line,
            (Tok::Kw(Kw::True | Kw::False | Kw::Null), _) | (Tok::Kw(_), Tok::Op(Op::Colon)) => true,
            (Tok::Ident(_), Tok::Op(Op::Colon | Op::Comma | Op::FatArrow) | Tok::RBrace) => true,
            (first, _) => !matches!(first, Tok::Kw(_) | Tok::Ident(_) | Tok::BlockHead { .. }),
        };
        if entry {
            return None;
        }
        let (open, start) = around(&self.toks, at);
        if open.is_some() || !matches!(self.toks[start].tok, Tok::Kw(Kw::If | Kw::Elif | Kw::While | Kw::For)) {
            return None;
        }
        // Its `}` ends the statement; after a dict's, the head goes on (`if p == {x = 1} {`).
        let mut depth = 1usize;
        let end = self.toks[self.pos..].iter().position(|t| {
            match t.tok {
                Tok::LBrace(_) => depth += 1,
                Tok::RBrace => depth -= 1,
                _ => {}
            }
            depth == 0
        })?;
        matches!(self.peek_at(end + 1), Tok::Newline | Tok::Semi | Tok::RBrace | Tok::Eof | Tok::Kw(Kw::Elif | Kw::Else)).then_some(sign)
    }

    /// `( params ) body` of a `func` statement.
    fn func_rest(&mut self, name: Name, start: Span) -> Result<FuncDecl, Diag> {
        // `func hallo {`: the brackets are needed, empty or not.
        if matches!(self.peek(), Tok::LBrace(_)) {
            return Err(Diag::new("expected `(`, found `{`", self.span()).hint(format!("a function has brackets for its parameters, even none: func {}() {{ ... }}", name.text)));
        }
        self.expect_op(Op::LParen)?;
        let open = self.prev_span();
        let (params, rest) = self.params()?;
        let as_written = |p: &Self| written(p.sm, Span { lo: open.hi, hi: p.prev_span().lo, ..open });
        if self.at_op(Op::FatArrow) {
            let (f, args) = (&name.text, as_written(self));
            return Err(Diag::new("expected {, found `=>`", self.span())
                .hint(format!("a named function has a {{ }} body: func {f}({args}) {{ return … }}, or write let {f} = ({args}) => …")));
        }
        // After a type (`: number {`, `-> int:`) the head ends, but not after `: return a` or `-> a + 1`;
        // Go's `int {` looks like Java's `throws {`.
        let form = |why: &str| Some(format!("{why}: write func {}({}) {{ … }}", name.text, as_written(self)));
        let typed = head_end(&self.toks, self.pos).is_some();
        let hint = match (self.peek(), self.peek_at(1), self.peek_at(2)) {
            (Tok::Op(Op::Colon), Tok::LBrace(_), _) | (Tok::Op(Op::Minus), Tok::Op(Op::Gt), Tok::LBrace(_)) => form(NOTHING_BETWEEN),
            (Tok::Op(Op::Colon), ..) if !typed => Some(COLON_HINT.into()),
            (Tok::Op(Op::Colon), ..) => form(NO_TYPES),
            (Tok::Op(Op::Minus), Tok::Op(Op::Gt), _) => form(if typed { NO_TYPES } else { NOTHING_BETWEEN }),
            (Tok::Ident(_), ..) if typed => form(NOTHING_BETWEEN),
            _ => None,
        };
        if hint.is_some() {
            return Err(Diag { hint, ..Diag::new(format!("expected {{, found {}", self.peek()), self.span()) });
        }
        let body = FuncBody::Block(self.body("func")?);
        Ok(FuncDecl { name: Some(name), params, rest, body, layout: Layout::default(), span: start.to(self.prev_span()), anon_name: std::cell::OnceCell::new(), code: std::cell::OnceCell::new(), window: std::cell::Cell::new(0) })
    }

    /// A short function from its `=>` (4.1): `=> expr`, or `=> { stmts }`. `start` is its
    /// first token, the parameter or the `(`. The tree is the one anonymous `func(…)` made
    /// before the syntax refresh (ROADMAP 11.1).
    fn arrow(&mut self, (params, rest): Params, start: Span) -> Result<Expr, Diag> {
        self.expect_op(Op::FatArrow)?;
        let body = if matches!(self.peek(), Tok::LBrace(_)) {
            // `=> {a: 1}`: a body can't start with a dict entry.
            let mut k = 1;
            while matches!(self.peek_at(k), Tok::Newline | Tok::Semi) {
                k += 1;
            }
            if matches!(self.peek_at(k), Tok::Ident(_) | Tok::Str(_) | Tok::Kw(_)) && matches!(self.peek_at(k + 1), Tok::Op(Op::Colon)) {
                return Err(Diag::new("a `{` after `=>` starts a function body, not a dict", self.span()).hint("a dict after => needs parentheses: => ({a: 1})"));
            }
            FuncBody::Block(self.body("=>")?)
        } else {
            FuncBody::Expr(self.expr()?)
        };
        let f = FuncDecl { name: None, params, rest, body, layout: Layout::default(), span: start.to(self.prev_span()), anon_name: std::cell::OnceCell::new(), code: std::cell::OnceCell::new(), window: std::cell::Cell::new(0) };
        let span = f.span;
        Ok(Expr { kind: ExprKind::Func(Rc::new(f)), span })
    }

    /// Parameters through the closing `)` (4.1, 4.5).
    fn params(&mut self) -> Result<Params, Diag> {
        let mut params: Vec<(Name, Option<Expr>)> = Vec::new();
        let mut rest: Option<Name> = None;
        loop {
            if self.at_op(Op::RParen) {
                self.bump();
                return Ok((params, rest));
            }
            if let Some(r) = &rest {
                return Err(Diag::new("...rest must be the last parameter", r.span));
            }
            if self.at_op(Op::Ellipsis) {
                self.bump();
                let n = self.expect_name("a name after `...`")?;
                self.check_dup_param(&params, &n)?;
                rest = Some(n);
            } else {
                // Python's `def f(*args)`; its keyword-only `*` alone (`def f(a, *, b)`) isn't one.
                let star = match (self.peek(), self.peek_at(1)) {
                    (Tok::Op(Op::Star), Tok::Ident(w)) => Some(w.to_string()),
                    _ => None,
                };
                let n = self.expect_name("a parameter name").map_err(|d| match &star {
                    Some(rest) => d.hint(format!("V2 collects extra arguments with ...{rest}")),
                    None => d,
                })?;
                self.check_dup_param(&params, &n)?;
                let default = if self.at_op(Op::Eq) {
                    self.bump();
                    Some(self.expr()?)
                } else {
                    if params.iter().any(|(_, d)| d.is_some()) {
                        return Err(Diag::new("a parameter without a default can't follow one with a default", n.span));
                    }
                    None
                };
                params.push((n, default));
            }
            // `x: int`, C's `int x`, Go's `x int`.
            let type_word = |t: &Tok| matches!(t, Tok::Ident(w) if TYPE_WORDS.contains(&&**w));
            let typed = self.at_op(Op::Colon) || (matches!(self.peek(), Tok::Ident(_)) && (type_word(self.peek()) || type_word(&self.toks[self.pos - 1].tok)));
            self.comma_or(self.at_op(Op::RParen), ')')
                .map_err(|d| if typed { d.hint(format!("{NO_TYPES}; a default is written with =, as in func f(x, key = 1)")) } else { d })?;
        }
    }

    fn check_dup_param(&self, params: &[(Name, Option<Expr>)], n: &Name) -> Result<(), Diag> {
        match params.iter().find(|(p, _)| p.text == n.text) {
            Some((p, _)) => Err(Diag::new(format!("duplicate parameter '{}'", n.text), n.span).note("first declared here", p.span)),
            None => Ok(()),
        }
    }

    fn expr_or_assign(&mut self) -> Result<StmtKind, Diag> {
        let target = self.expr()?;
        let op = match self.peek() {
            Tok::Op(Op::Eq) => None,
            Tok::Op(Op::PlusEq) => Some(BinOp::Add),
            Tok::Op(Op::MinusEq) => Some(BinOp::Sub),
            Tok::Op(Op::StarEq) => Some(BinOp::Mul),
            Tok::Op(Op::SlashEq) => Some(BinOp::Div),
            Tok::Op(Op::PercentEq) => Some(BinOp::Rem),
            _ => return Ok(StmtKind::Expr(target)),
        };
        let op = op.map(|o| (o, self.span()));
        self.bump();
        let span = target.span;
        let target = match target.kind {
            ExprKind::Name(n, _) => Target::Name(Name::new(n, span), Loc::Unresolved),
            ExprKind::Member { obj, name, optional: false } => Target::Member(obj, name),
            ExprKind::Index { obj, index, bracket } => Target::Index(obj, index, bracket),
            ExprKind::OptChain(_) => return Err(Diag::new("cannot assign through ?.", span)),
            _ => return Err(Diag::new("cannot assign to this expression", span)),
        };
        let value = self.expr()?;
        Ok(StmtKind::Assign { target, op, value })
    }

    // -- import, extern -----------------------------------------------------------------------

    /// Whether the `import` where the parser stands is one of a name without braces: a `from` follows in the statement, after the
    /// name (which may be `from` itself). A name with a dot after it is a package (`import py.math as from`).
    fn imports_one(&self) -> bool {
        if matches!(self.peek_at(2), Tok::Op(Op::Dot)) {
            return false;
        }
        let mut open = 0usize;
        for t in self.toks.iter().skip(self.pos + 2) {
            match t.tok {
                Tok::Kw(Kw::From) => return true,
                Tok::LBrace(_) => open += 1,
                Tok::RBrace if open > 0 => open -= 1,
                // (`[() => { import "a" as b }, …]`: no line break ends it in a list.)
                Tok::RBrace | Tok::Newline | Tok::Semi | Tok::Eof => return false,
                _ => {}
            }
        }
        false
    }

    /// `import { items } from SELECTOR`, `import NAME from SELECTOR` or `import PACKAGE as NAME` (4.1). The parser stands at
    /// `import`.
    fn engine_import(&mut self) -> Result<EngineImport, Diag> {
        let one = self.imports_one();
        let start = self.bump().span;
        // Python's `from math import *`, written as `import * from py.math`, and JavaScript's
        // `import * as m from "x"`.
        if self.at_op(Op::Star) {
            let d = Diag::new("import needs a list of names, or a module and a name for it", self.span());
            self.bump();
            let alias = match (self.peek(), self.peek_at(1)) {
                (Tok::Kw(Kw::As), Tok::Ident(a)) => a.to_string(),
                _ => return Err(d.hint("V2 has no import *: list the names, import { sqrt, pi } from py.math, or import the module, import py.math as math")),
            };
            self.bump();
            self.bump();
            let whole = |sel: Option<String>| match sel {
                Some(sel) => format!("V2 imports a whole package with import {sel} as {alias}"),
                None => "V2 imports a whole package with import js.package as name".into(),
            };
            let hint = match self.at_kw(Kw::From).then(|| self.peek_at(1)) {
                Some(Tok::Str(p)) if p.ends_with(".v2") => v2_file_hint(p, Some(&alias), None),
                Some(Tok::Str(p)) => whole(package_selector(&format!("\"{p}\""))),
                Some(_) => {
                    self.bump();
                    whole(package_selector(&self.written_selector()))
                }
                None => whole(None),
            };
            return Err(d.hint(hint));
        }
        let listed = matches!(self.peek(), Tok::LBrace(_));
        if !listed && !one {
            return self.module_import(start);
        }
        let items = if listed { self.import_list()? } else { vec![self.import_item()?] };
        if !self.at_kw(Kw::From) {
            let after = if listed { "list" } else { "name" };
            let d = Diag::new(format!("expected `from` after the import {after}, found {}", self.peek()), self.span());
            if listed || !self.at_op(Op::Comma) {
                return Err(d);
            }
            // `import a, b from m`, and JavaScript's `import a, { b } from "m"`.
            return Err(d.hint(if matches!(self.peek_at(1), Tok::LBrace(_)) {
                "several names go in braces, a default export too: import { default as a, b } from js.m"
            } else {
                "several names go in braces: import { a, b } from …"
            }));
        }
        self.bump();
        // JavaScript's `import a from "x"`, and another .v2 file named where a package goes.
        if let Tok::Str(p) = self.peek() {
            let d = Diag::new("a block label can't be a string", self.span());
            let whole = items.first().filter(|i| !listed && i.alias.is_none()).map(|i| i.name.clone());
            if p.ends_with(".v2") {
                // `import util from "./util.v2"`: the file's own name is the module's; any other is one from it.
                let name = items.first().map(|i| &*i.name).filter(|n| whole.is_none() || *n != alias_for(p.trim_end_matches(".v2")));
                return Err(d.hint(v2_file_hint(p, None, name)));
            }
            let package = !["py.", "js.", "ts."].iter().any(|l| p.starts_with(l)) && !p.contains(char::is_whitespace);
            if let Some(sel) = package_selector(&format!("\"{p}\"")).filter(|_| package) {
                let written = |i: &ImportItem| i.alias.as_ref().map_or(name_text(&i.name), |a| format!("{} as {}", name_text(&i.name), a.text));
                return Err(d.hint(match whole {
                    Some(name) => format!("V2 imports a JavaScript default export with import default as {name} from {sel}"),
                    None => format!("V2 imports names with import {} from {sel}", names_text(&items.iter().map(written).collect::<Vec<_>>())),
                }));
            }
        }
        let selector = self.selector()?;
        // `import mean from py.statistics as avg`.
        if let ([ImportItem { name, alias: None, .. }], Tok::Kw(Kw::As), Tok::Ident(alias)) = (&items[..], self.peek(), self.peek_at(1)) {
            return Err(Diag::new("expected end of line, found keyword `as`", self.span()).hint(format!("a new name comes right after the old one: import {} as {alias} from …", name_text(name))));
        }
        Ok(EngineImport { items: ImportItems::Names(items), selector, span: start.to(self.prev_span()) })
    }

    /// The names in an import's braces, where the parser stands.
    fn import_list(&mut self) -> Result<Vec<ImportItem>, Diag> {
        let open = self.bump().span;
        if self.at_op(Op::Star) {
            return Err(Diag::new("import needs a list of names", self.span()).hint("list the names: import { mean, median } from …"));
        }
        if matches!(self.peek(), Tok::RBrace) {
            return Err(Diag::new("an import list can't be empty", open));
        }
        let mut items = Vec::new();
        loop {
            items.push(self.import_item()?);
            if !self.at_op(Op::Comma) {
                break;
            }
            self.bump();
            if matches!(self.peek(), Tok::RBrace) {
                break;
            }
        }
        if !matches!(self.peek(), Tok::RBrace) {
            return Err(Diag::new(format!("expected `,` or `}}` in the import list, found {}", self.peek()), self.span()));
        }
        self.bump();
        Ok(items)
    }

    /// `mean`, `mean as avg`, `"$x" as x`, `from as start`: a name that is no V2 name, or a V2 keyword, needs one after `as`.
    fn import_item(&mut self) -> Result<ImportItem, Diag> {
        let t = self.bump();
        let (name, needs): (Rc<str>, _) = match &t.tok {
            Tok::Ident(n) => (n.clone(), None),
            Tok::Str(s) => (s.clone(), (!super::lexer::is_plain_name(s)).then(|| format!("quoted name '{s}' needs an alias: \"{s}\" as NAME"))),
            Tok::Kw(k) => (k.as_str().into(), Some(format!("the V2 keyword '{0}' needs an alias: {0} as NAME", k.as_str()))),
            other => return Err(Diag::new(format!("expected a name to import, found {other}"), t.span)),
        };
        let mut alias = None;
        if self.at_kw(Kw::As) {
            self.bump();
            alias = Some(self.expect_name("a name after `as`")?);
        } else if let Some(message) = needs {
            return Err(Diag::new(message, t.span));
        }
        Ok(ImportItem { name, alias, span: t.span })
    }

    /// `import PACKAGE as NAME`, after its `import` at `start`.
    fn module_import(&mut self, start: Span) -> Result<EngineImport, Diag> {
        let selector = self.selector()?;
        if !matches!(selector, Selector::Module { .. }) {
            let d = Diag::new("only a package selector (py.name, js.name) can be imported as a whole module", self.prev_span());
            return Err(match &selector {
                Selector::Label { label } => {
                    let (alias, after) = match (self.peek(), self.peek_at(1)) {
                        (Tok::Kw(Kw::As), Tok::Ident(a)) => (a.to_string(), 2),
                        _ => (label.text.to_string(), 0),
                    };
                    // `import mean form py.statistics`: a name, and what should be `from`.
                    if let (found @ (Tok::Ident(_) | Tok::Kw(_)), at) = (self.peek_at(after), self.toks[(self.pos + after).min(self.toks.len() - 1)].span) {
                        if !matches!(found, Tok::Kw(Kw::As)) {
                            return Err(Diag::new(format!("expected `from` after the import name, found {found}"), at));
                        }
                    }
                    // Python's `import numpy as np`.
                    d.hint(python_module_hint(&label.text, &alias))
                }
                _ => d,
            });
        }
        if !self.at_kw(Kw::As) {
            let d = Diag::new("expected `as NAME` after the package selector", self.span());
            return Err(match &selector {
                // `js.date-fns`: the whole name, in quotes.
                Selector::Module { lang, path } if self.at_op(Op::Minus) && path.len() == 1 => {
                    let name = dashed_name(&self.sm.file(path[0].span.file).text, path[0].span.lo as usize);
                    // The user's own `as NAME` later on the line, if there is one.
                    let line = path[0].span.line;
                    let alias = self.toks[self.pos..]
                        .windows(2)
                        .take_while(|w| w[0].span.line == line)
                        .find_map(|w| match (&w[0].tok, &w[1].tok) {
                            (Tok::Kw(Kw::As), Tok::Ident(a)) => Some(a.to_string()),
                            _ => None,
                        })
                        .unwrap_or_else(|| alias_for(&name));
                    d.hint(format!("a package name with - goes in quotes: import {}.\"{name}\" as {alias}", lang.text))
                }
                Selector::Module { lang, path } => {
                    let alias = path.last().map(|n| n.text.to_string()).filter(|n| super::lexer::is_plain_name(n)).unwrap_or_else(|| "m".into());
                    let dotted: Vec<&str> = path.iter().map(|n| &*n.text).collect();
                    // Python's `import os.path`: `os` names no language V2 knows.
                    if super::scan::profile_for(&lang.text) == super::scan::Profile::Plain {
                        d.hint(python_module_hint(&format!("{}.{}", lang.text, dotted.join(".")), &alias))
                    } else {
                        d.hint(format!("import {}.{} as {alias}", lang.text, dotted.join(".")))
                    }
                }
                _ => d,
            });
        }
        self.bump();
        let alias = self.expect_name("a name after `as`")?;
        Ok(EngineImport { items: ImportItems::Module(alias), selector, span: start.to(self.prev_span()) })
    }

    /// At a V2-level `@import` (before 11.8): its statement as V2 writes it now, `import …`, when
    /// the statement is on one line.
    fn rewritten_import(&self) -> Option<String> {
        let at = self.span();
        let mut depth = 0usize;
        let mut end = at;
        for t in &self.toks[self.pos + 1..] {
            match t.tok {
                Tok::LBrace(_) => depth += 1,
                Tok::RBrace => depth = depth.saturating_sub(1),
                Tok::Newline | Tok::Semi | Tok::Eof if depth == 0 => break,
                _ => {}
            }
            if t.span.line != at.line {
                return None;
            }
            end = t.span;
        }
        (end.hi > at.hi).then(|| self.sm.file(at.file).text[at.lo as usize + 1..end.hi as usize].to_string())
    }

    /// What was written from the next token to the first space outside quotes (or a `//`
    /// comment): the selector as the user typed it, for hints.
    fn written_selector(&self) -> String {
        let t = &self.toks[self.pos.min(self.toks.len() - 1)];
        if matches!(t.tok, Tok::Eof | Tok::Newline | Tok::Semi) {
            return String::new();
        }
        let text = &self.sm.file(t.span.file).text;
        let rest = &text[t.span.lo as usize..];
        let mut quoted = false;
        let mut end = rest.len();
        for (i, c) in rest.char_indices() {
            if c == '"' {
                quoted = !quoted;
            } else if !quoted && (c.is_whitespace() || rest[i..].starts_with("//")) {
                end = i;
                break;
            }
        }
        rest[..end].to_string()
    }

    /// `@tag`, `@tag.label`, `label`, `lang.seg.seg`, `v2` (4.1).
    fn selector(&mut self) -> Result<Selector, Diag> {
        let t = self.bump();
        match t.tok {
            Tok::AtTag(tag) => {
                let tag = Name::new(tag, t.span);
                if self.at_op(Op::Dot) {
                    self.bump();
                    if let Tok::Str(_) = self.peek() {
                        return Err(Diag::new("a block label can't be a string", self.span()).hint(LABEL_HINT));
                    }
                    let label = self.segment()?;
                    Ok(Selector::Exact { tag, label })
                } else {
                    Ok(Selector::Union { tag })
                }
            }
            Tok::Ident(n) => {
                if self.at_op(Op::Dot) {
                    let lang = Name::new(n, t.span);
                    let mut path = Vec::new();
                    while self.at_op(Op::Dot) {
                        self.bump();
                        path.push(self.segment()?);
                    }
                    // `js."./util.v2"`: Node would read a V2 file as JavaScript.
                    if let [seg] = &path[..] {
                        if seg.text.ends_with(".v2") {
                            return Err(Diag::new(format!("a .v2 file isn't a {} module", if &*lang.text == "py" { "Python" } else { "JavaScript" }), seg.span)
                                .hint(v2_file_hint(&seg.text, None, None)));
                        }
                    }
                    Ok(Selector::Module { lang, path })
                } else if &*n == "v2" {
                    Ok(Selector::V2 { span: t.span })
                } else {
                    Ok(Selector::Label { label: Name::new(n, t.span) })
                }
            }
            // `from "py.statistics"`: the package selector, quoted whole by mistake. (`engine_import`
            // answers a `.v2` path and JavaScript's `from "x"`.)
            Tok::Str(s) if ["py.", "js.", "ts."].iter().any(|p| s.starts_with(p)) => {
                let sel = package_selector(&format!("\"{s}\"")).unwrap_or_else(|| s.to_string());
                let hint = if sel.contains('"') {
                    format!("a package is written {sel}: the quotes go around the name only")
                } else {
                    format!("a package is written {sel}, without quotes")
                };
                Err(Diag::new("a block label can't be a string", t.span).hint(hint))
            }
            Tok::Str(_) => Err(Diag::new("a block label can't be a string", t.span).hint(LABEL_HINT)),
            other => Err(Diag::new(format!("expected a selector (@py, a block label, or py.module), found {other}"), t.span)),
        }
    }

    fn segment(&mut self) -> Result<Name, Diag> {
        let t = self.bump();
        match t.tok {
            Tok::Ident(n) | Tok::Str(n) => Ok(Name::new(n, t.span)),
            other => Err(Diag::new(format!("expected a name after `.`, found {other}"), t.span)),
        }
    }

    /// `extern "lib" [as name] { C declarations }`: the declarations are read now (3.9, 16.1).
    fn extern_stmt(&mut self) -> Result<Extern, Diag> {
        self.bump();
        let t = self.bump();
        let Tok::Str(lib) = t.tok else { unreachable!("the lexer checked the library string") };
        let lib = Name::new(lib, t.span);
        let alias = if self.at_kw(Kw::As) {
            self.bump();
            Some(self.expect_name("a name after `as`")?)
        } else {
            None
        };
        let t = self.bump();
        let Tok::ExternBody(raw) = t.tok else { unreachable!("the lexer captured the extern body") };
        let base = raw.text_span.lo;
        let file = raw.text_span.file;
        let at = |lo: usize, hi: usize| self.sm.span(file, base + lo as u32, base + hi.max(lo + 1) as u32);
        let parsed = cdecl::parse_extern(&raw.text).map_err(|e| {
            let d = Diag::new(e.message, at(e.lo, e.hi)).hint(e.hint.as_deref().unwrap_or("an extern body holds C declarations, as in double cos(double x);"));
            match e.note {
                Some((text, lo, hi)) => d.note(text, at(lo, hi)),
                None => d,
            }
        })?;
        // A header declares many names, which neither this parser nor `v2 check` sees: they go
        // under a name (16.11).
        if let (Some(line), None) = (parsed.preproc.first(), &alias) {
            let lo = raw.text.find(line.as_str()).unwrap_or(0);
            let span = at(lo, lo + line.len());
            let hint = "write extern \"lib\" as name { … } and call them as name.function(…)";
            if parsed.preproc.iter().any(|l| cdecl::directive(l).starts_with("include")) {
                return Err(Diag::new("an extern with #include needs a name for the header's functions", span).hint(hint));
            }
            // (`# if it is negative` reads as a directive too.)
            return Err(Diag::new(format!("an extern with #{} needs a name for its functions", cdecl::directive(line)), span)
                .hint(format!("{hint}; if the line is a comment, start it with //")));
        }
        let decl_spans = parsed.sigs.iter().map(|(_, lo, hi)| self.sm.span(file, base + *lo as u32, base + *hi as u32)).collect();
        let decls = parsed.sigs.into_iter().map(|(s, _, _)| s).collect();
        let preproc = parsed.preproc.into_iter().map(Into::into).collect();
        Ok(Extern { lib, alias, decls, decl_spans, preproc, body: raw.text.clone(), body_span: raw.text_span, constants: parsed.constants, natives: Default::default() })
    }

    // -- blocks -------------------------------------------------------------------------------

    /// After a block value: an operator or postfix needs parentheses (4.1).
    fn no_postfix_after_block(&self) -> Result<(), Diag> {
        if self.at_op(Op::LParen) || self.at_op(Op::Dot) || self.at_op(Op::LBracket) || self.at_op(Op::QDot) {
            return Err(Diag::new("a block value must be in parentheses here: (@py { … }).m()", self.span()));
        }
        Ok(())
    }

    /// `@tag [label] [( args )] body` (4.1).
    fn block(&mut self) -> Result<Rc<EngineBlock>, Diag> {
        let head = self.bump();
        let Tok::BlockHead { tag, label } = head.tok else { unreachable!("called at a block head") };
        let at = head.span;
        let tag_name = Name::new(tag.clone(), Span { hi: at.lo + 1 + tag.len() as u32, ..at });
        let label = label.map(|(text, span)| Name::new(text, span));
        let mut args: Vec<(Name, Expr)> = Vec::new();
        if self.at_op(Op::LParen) {
            let open = self.bump().span;
            if directives::compiled_tag(&tag) && !self.at_op(Op::RParen) {
                return Err(Diag::new("compiled blocks take no args — @export a function and call it with arguments", open));
            }
            loop {
                if self.at_op(Op::RParen) {
                    self.bump();
                    break;
                }
                let t = self.bump();
                // `@py(1 + 2)`, `@py(data.copy())`: a value goes after a name for it (4.1).
                let args_hint = format!("block args are `name` or `name: expr`, as in @{tag}(n: len(xs))");
                let Some(name) = name_of(&t) else {
                    return Err(Diag::new(format!("expected a block arg name, found {}", t.tok), t.span).hint(args_hint));
                };
                let value = if self.at_op(Op::Colon) {
                    self.bump();
                    self.expr()?
                } else {
                    Expr { kind: ExprKind::Name(name.text.clone(), Loc::Unresolved), span: name.span }
                };
                if let Some((prev, _)) = args.iter().find(|(n, _)| n.text == name.text) {
                    return Err(Diag::new(format!("block arg '{}' is given twice", name.text), name.span)
                        .note("first given here", prev.span));
                }
                args.push((name, value));
                self.comma_or(self.at_op(Op::RParen), ')').map_err(|d| d.hint(args_hint))?;
            }
        }
        let body_tok = self.bump();
        let Tok::BlockBody(raw) = body_tok.tok else {
            return Err(Diag::new(format!("expected a block body, found {}", body_tok.tok), body_tok.span));
        };
        let processed = directives::process(self.sm, &raw, &tag)?;
        // A block arg may not share a name with what an inner @import binds (12.1, 13.7).
        for imp in &processed.directives.imports {
            for (name, at) in imp.names() {
                if let Some((arg, _)) = args.iter().find(|(n, _)| n.text == name) {
                    return Err(Diag::new(format!("'{name}' is already declared in this block"), arg.span)
                        .note("also bound by this @import", at));
                }
            }
        }
        Ok(Rc::new(EngineBlock {
            unit_id: UnitId { file: at.file, offset: at.lo },
            tag: tag_name,
            label,
            args,
            body: processed.body,
            loc: processed.loc,
            directives: processed.directives,
            span: at.to(raw.close),
        }))
    }

    // -- expressions (4.2) --------------------------------------------------------------------

    fn expr(&mut self) -> Result<Expr, Diag> {
        let e = self.expr_before_range()?;
        if self.at_op(Op::DotDot) {
            return Err(Diag::new("a..b is only allowed in a for head; use range(a, b)", self.span()));
        }
        Ok(e)
    }

    /// An `expr` that leaves a following `..` to the caller: the else branch of a ternary
    /// that starts a for range (`for i in c ? 0 : 1..10`).
    fn expr_before_range(&mut self) -> Result<Expr, Diag> {
        self.deeper()?;
        let e = if matches!(self.peek(), Tok::BlockHead { .. }) { self.block_value()? } else { self.ternary()? };
        self.depth -= 1;
        Ok(e)
    }

    /// A block used as a value must be an action block (4.5).
    fn block_value(&mut self) -> Result<Expr, Diag> {
        let b = self.block()?;
        if let Some(ex) = &b.directives.exports {
            return Err(Diag::new("a block with @export is a definition block and cannot be used as a value", b.tag.span)
                .note("the @export that makes it one", ex.at.unwrap_or(b.span)));
        }
        self.no_postfix_after_block()?;
        let span = b.span;
        Ok(Expr { kind: ExprKind::Block(b), span })
    }

    fn ternary(&mut self) -> Result<Expr, Diag> {
        let cond = self.coalesce()?;
        if !self.at_op(Op::Question) {
            return Ok(cond);
        }
        self.bump();
        let a = self.expr()?;
        self.expect_op(Op::Colon)?;
        let b = self.expr_before_range()?;
        let span = cond.span.to(b.span);
        Ok(Expr { kind: ExprKind::Ternary(Box::new(cond), Box::new(a), Box::new(b)), span })
    }

    /// Operands that `next` reads, with one of `ops` between them, joined from the left by `make`.
    fn joined(&mut self, ops: &[Op], next: impl Fn(&mut Self) -> Result<Expr, Diag>, make: impl Fn(Op, Span, Box<Expr>, Box<Expr>) -> ExprKind) -> Result<Expr, Diag> {
        let mark = self.chain_begin();
        let mut e = next(self)?;
        let mut h = self.operand_height();
        while let Some(&op) = ops.iter().find(|op| self.at_op(**op)) {
            self.chain_link(&mark, h)?;
            let s = self.bump().span;
            let r = next(self)?;
            h = self.after_link(h);
            let span = e.span.to(r.span);
            e = Expr { kind: make(op, s, Box::new(e), Box::new(r)), span };
        }
        self.chain_end(mark, h);
        Ok(e)
    }

    fn coalesce(&mut self) -> Result<Expr, Diag> {
        self.joined(&[Op::QQ], Self::or, |_, _, l, r| ExprKind::Coalesce(l, r))
    }

    fn or(&mut self) -> Result<Expr, Diag> {
        self.joined(&[Op::OrOr], Self::and, |_, _, l, r| ExprKind::Or(l, r))
    }

    fn and(&mut self) -> Result<Expr, Diag> {
        self.joined(&[Op::AndAnd], Self::equality, |_, _, l, r| ExprKind::And(l, r))
    }

    fn binary(&mut self, op: BinOp, op_span: Span, l: Expr, r: Expr) -> Expr {
        let span = l.span.to(r.span);
        Expr { kind: ExprKind::Binary(op, op_span, Box::new(l), Box::new(r)), span }
    }

    fn equality(&mut self) -> Result<Expr, Diag> {
        let mark = self.chain_begin();
        let mut e = self.compare()?;
        let mut h = self.operand_height();
        let mut linked = false;
        loop {
            let op = match self.peek() {
                Tok::Op(Op::EqEq) => BinOp::Eq,
                Tok::Op(Op::Ne) => BinOp::Ne,
                _ => break,
            };
            if linked {
                return Err(Diag::new("comparisons cannot be chained; write a == b && b == c", self.span()));
            }
            linked = true;
            self.chain_link(&mark, h)?;
            let s = self.bump().span;
            let r = self.compare()?;
            h = self.after_link(h);
            e = self.binary(op, s, e, r);
        }
        self.chain_end(mark, h);
        Ok(e)
    }

    /// The comparison operator at the cursor, if any (`not in` takes two tokens).
    fn compare_op(&self) -> Option<(BinOp, usize)> {
        Some(match self.peek() {
            Tok::Op(Op::Lt) => (BinOp::Lt, 1),
            Tok::Op(Op::Gt) => (BinOp::Gt, 1),
            Tok::Op(Op::Le) => (BinOp::Le, 1),
            Tok::Op(Op::Ge) => (BinOp::Ge, 1),
            Tok::Kw(Kw::In) => (BinOp::In, 1),
            Tok::Kw(Kw::Not) if matches!(self.peek_at(1), Tok::Kw(Kw::In)) => (BinOp::NotIn, 2),
            _ => return None,
        })
    }

    fn compare(&mut self) -> Result<Expr, Diag> {
        let l = self.additive()?;
        if self.at_kw(Kw::Not) && !matches!(self.peek_at(1), Tok::Kw(Kw::In)) {
            return Err(Diag::new("not is only used in 'not in'; negate with !x", self.span()));
        }
        let Some((op, n)) = self.compare_op() else { return Ok(l) };
        let s = self.span();
        for _ in 0..n {
            self.bump();
        }
        let r = self.additive()?;
        if self.compare_op().is_some() {
            return Err(Diag::new("comparisons cannot be chained; write a < b && b < c", self.span()));
        }
        Ok(self.binary(op, s, l, r))
    }

    fn additive(&mut self) -> Result<Expr, Diag> {
        self.joined(&[Op::Plus, Op::Minus], Self::term, |op, s, l, r| ExprKind::Binary(if op == Op::Plus { BinOp::Add } else { BinOp::Sub }, s, l, r))
    }

    fn term(&mut self) -> Result<Expr, Diag> {
        self.joined(&[Op::Star, Op::Slash, Op::Percent], Self::unary, |op, s, l, r| {
            let op = match op {
                Op::Star => BinOp::Mul,
                Op::Slash => BinOp::Div,
                _ => BinOp::Rem,
            };
            ExprKind::Binary(op, s, l, r)
        })
    }

    fn unary(&mut self) -> Result<Expr, Diag> {
        let op = match self.peek() {
            Tok::Op(Op::Minus) => UnOp::Neg,
            Tok::Op(Op::Bang) => UnOp::Not,
            Tok::Kw(Kw::Not) if matches!(self.peek_at(1), Tok::Kw(Kw::In)) => {
                let d = Diag::new("expected an expression, found keyword `not`", self.span());
                let line_start = self.pos > 0 && matches!(self.toks[self.pos - 1].tok, Tok::Newline);
                return Err(if line_start { d.hint("end the previous line with the operator") } else { d });
            }
            Tok::Kw(Kw::Not) => return Err(Diag::new("not is only used in 'not in'; negate with !x", self.span())),
            _ => return self.power(),
        };
        let s = self.bump().span;
        // -9223372036854775808 is i64::MIN, valid only as the whole operand of `-` (3.4).
        if op == UnOp::Neg && matches!(self.peek(), Tok::Int(n) if *n == 1u64 << 63) {
            let t = self.bump();
            let continued = matches!(self.peek(), Tok::Op(Op::StarStar | Op::LParen | Op::LBracket | Op::Dot | Op::QDot));
            if continued {
                return Err(Diag::new("integer literal does not fit in 64 bits", t.span));
            }
            return Ok(Expr { kind: ExprKind::Int(i64::MIN), span: s.to(t.span) });
        }
        self.deeper()?;
        let operand = self.unary()?;
        self.depth -= 1;
        let span = s.to(operand.span);
        let kind = match (op, &operand.kind) {
            // A number's minus is part of the number.
            (UnOp::Neg, ExprKind::Int(n)) if *n != i64::MIN => ExprKind::Int(-n),
            (UnOp::Neg, ExprKind::Float(x)) => ExprKind::Float(-x),
            _ => ExprKind::Unary(op, s, Box::new(operand)),
        };
        Ok(Expr { kind, span })
    }

    fn power(&mut self) -> Result<Expr, Diag> {
        let base = self.postfix()?;
        if !self.at_op(Op::StarStar) {
            return Ok(base);
        }
        let s = self.bump().span;
        self.deeper()?;
        let exp = self.unary()?;
        self.depth -= 1;
        Ok(self.binary(BinOp::Pow, s, base, exp))
    }

    fn postfix(&mut self) -> Result<Expr, Diag> {
        let mark = self.chain_begin();
        let mut e = self.primary()?;
        let mut h = self.operand_height();
        let mut optional = false;
        loop {
            if matches!(self.peek(), Tok::Op(Op::LParen | Op::LBracket | Op::Dot | Op::QDot)) {
                self.chain_link(&mark, h)?;
            }
            match self.peek() {
                Tok::Op(Op::LParen) => {
                    let paren = self.bump().span;
                    let args = self.args()?;
                    let span = e.span.to(self.prev_span());
                    e = Expr { kind: ExprKind::Call { callee: Box::new(e), args, paren }, span };
                }
                Tok::Op(Op::LBracket) => {
                    let bracket = self.bump().span;
                    e = self.subscript(e, bracket)?;
                }
                Tok::Op(op @ (Op::Dot | Op::QDot)) => {
                    let is_opt = *op == Op::QDot;
                    self.bump();
                    let name = self.expect_name("a member name after `.`")?;
                    optional |= is_opt;
                    let span = e.span.to(name.span);
                    e = Expr { kind: ExprKind::Member { obj: Box::new(e), name, optional: is_opt }, span };
                }
                _ => break,
            }
            h = self.after_link(h);
        }
        if optional {
            let span = e.span;
            e = Expr { kind: ExprKind::OptChain(Box::new(e)), span };
        }
        self.chain_end(mark, h);
        Ok(e)
    }

    /// After `[`: an index `expr` or a slice `[lo]:[hi]`, through `]`.
    fn subscript(&mut self, obj: Expr, bracket: Span) -> Result<Expr, Diag> {
        let lo = if self.at_op(Op::Colon) { None } else { Some(Box::new(self.expr()?)) };
        if self.at_op(Op::Colon) {
            self.bump();
            let hi = if self.at_op(Op::RBracket) { None } else { Some(Box::new(self.expr()?)) };
            self.expect_op(Op::RBracket)?;
            let span = obj.span.to(self.prev_span());
            return Ok(Expr { kind: ExprKind::Slice { obj: Box::new(obj), lo, hi, bracket }, span });
        }
        self.expect_op(Op::RBracket)?;
        let span = obj.span.to(self.prev_span());
        let index = lo.expect("an index expression");
        Ok(Expr { kind: ExprKind::Index { obj: Box::new(obj), index, bracket }, span })
    }

    /// Arguments after `(`, through the closing `)`: positional and spread args, then named
    /// args (4.1).
    fn args(&mut self) -> Result<Vec<Arg>, Diag> {
        let mut args: Vec<Arg> = Vec::new();
        let mut named_seen: Option<Span> = None;
        loop {
            if self.at_op(Op::RParen) {
                self.bump();
                return Ok(args);
            }
            // A keyword before `:` is a name too (`df.agg(func: "sum")`): nothing else starts so.
            let is_named = matches!(self.peek(), Tok::Ident(_) | Tok::Kw(_)) && matches!(self.peek_at(1), Tok::Op(Op::Colon));
            if is_named {
                let t = self.bump();
                let name = match &t.tok {
                    Tok::Kw(k) => Name::new(k.as_str().into(), t.span),
                    _ => name_of(&t).expect("an identifier"),
                };
                self.bump(); // :
                let value = self.expr()?;
                if let Some(Arg::Named(prev, _)) = args.iter().find(|a| matches!(a, Arg::Named(n, _) if n.text == name.text)) {
                    return Err(Diag::new(format!("argument '{}' is given twice", name.text), name.span).note("first given here", prev.span));
                }
                named_seen.get_or_insert(name.span);
                args.push(Arg::Named(name, value));
            } else {
                let spread = self.at_op(Op::Ellipsis);
                if spread {
                    self.bump();
                }
                let value = self.expr()?;
                if let Some(first) = named_seen {
                    return Err(Diag::new("a positional argument can't follow a named one", value.span).note("the first named argument", first));
                }
                args.push(if spread { Arg::Spread(value) } else { Arg::Pos(value) });
            }
            self.comma_or(self.at_op(Op::RParen), ')')?;
        }
    }

    fn primary(&mut self) -> Result<Expr, Diag> {
        let line_start = self.pos > 0 && matches!(self.toks[self.pos - 1].tok, Tok::Newline);
        let t = self.bump();
        let kind = match t.tok {
            Tok::Int(n) => match i64::try_from(n) {
                Ok(v) => ExprKind::Int(v),
                Err(_) => return Err(Diag::new("integer literal does not fit in 64 bits", t.span)),
            },
            Tok::Float(x) => ExprKind::Float(x),
            Tok::Str(s) => ExprKind::Str(s),
            Tok::Bytes(b) => ExprKind::Bytes(b),
            Tok::FStr(parts) => ExprKind::FStr(self.fstring(parts)?),
            Tok::Ident(n) if &*n == "lambda" && self.lambda_follows() => {
                return Err(Diag::new("V2 has no lambda keyword", t.span).hint("anonymous functions are written (x) => …"));
            }
            Tok::Ident(n) if self.at_op(Op::FatArrow) => return self.arrow((vec![(Name::new(n, t.span), None)], None), t.span),
            Tok::Ident(n) => ExprKind::Name(n, Loc::Unresolved),
            Tok::Kw(Kw::True) => ExprKind::Bool(true),
            Tok::Kw(Kw::False) => ExprKind::Bool(false),
            Tok::Kw(Kw::Null) => ExprKind::Null,
            // Only a `func` statement names a function; anonymous ones are `x => …` (4.1).
            Tok::Kw(Kw::Func) => {
                self.expect_op(Op::LParen)?;
                return Err(Diag::new("an anonymous function is written (x) => ... now", t.span).hint("with statements: (x) => { ... }"));
            }
            Tok::Op(Op::LParen) if self.arrow_params() => {
                let params = self.params()?;
                return self.arrow(params, t.span);
            }
            Tok::Op(Op::LParen) => {
                let inner = self.expr()?;
                self.expect_op(Op::RParen)?;
                // The inner expression keeps its own span, so error carets land on the name or
                // operator inside the parentheses (2.2), not on the `(`.
                return Ok(inner);
            }
            Tok::Op(Op::LBracket) => {
                let mut items = Vec::new();
                loop {
                    if self.at_op(Op::RBracket) {
                        self.bump();
                        break;
                    }
                    items.push(self.expr()?);
                    self.comma_or(self.at_op(Op::RBracket), ']')?;
                }
                ExprKind::List(items)
            }
            Tok::LBrace(BraceKind::Dict) => match self.value_missing() {
                Some(sign) => return Err(Diag::new(format!("expected a value after `{sign}`, found `{{`"), t.span)),
                None => ExprKind::Dict(self.dict_entries()?),
            },
            // A block is a whole `expr`; as an operand it needs parentheses (4.1, DOCS 4.5).
            Tok::BlockHead { tag, .. } => {
                return Err(Diag::new("a block value must be in parentheses here", t.span)
                    .hint(format!("wrap the block: (@{tag} {{ … }})")))
            }
            other => {
                let d = Diag::new(format!("expected an expression, found {other}"), t.span);
                // A line that starts with a binary-only operator does not continue the previous
                // one (3.3); `++i` starts one of its own.
                let twice = matches!(other, Tok::Op(Op::Plus)) && self.at_op(Op::Plus) && self.span().lo == t.span.hi;
                return Err(if line_start && !twice && Self::binary_only(&other, self.peek()) {
                    d.hint("end the previous line with the operator")
                } else {
                    d
                });
            }
        };
        Ok(Expr { kind, span: t.span.to(self.prev_span()) })
    }

    /// `{ key: value, … }` after a dict `{`.
    fn dict_entries(&mut self) -> Result<Vec<(DictKey, Expr)>, Diag> {
        let mut entries = Vec::new();
        // The `{` just read: at the start of a statement, JavaScript's habit of a bare block.
        let statement = self.pos < 2 || matches!(self.toks[self.pos - 2].tok, Tok::Newline | Tok::Semi | Tok::RBrace | Tok::LBrace(BraceKind::Body));
        loop {
            if matches!(self.peek(), Tok::RBrace) {
                self.bump();
                return Ok(entries);
            }
            let t = self.bump();
            let key = match t.tok {
                Tok::Ident(n) => DictKey::Str(n, t.span),
                Tok::Str(n) => DictKey::Str(super::lexer::intern(&n), t.span),
                Tok::Op(Op::LBracket) => {
                    let k = self.expr()?;
                    self.expect_op(Op::RBracket)?;
                    DictKey::Computed(k)
                }
                Tok::Kw(k) if self.at_op(Op::Colon) => DictKey::Str(super::lexer::intern(k.as_str()), t.span),
                Tok::Kw(_) if statement && entries.is_empty() => {
                    return Err(Diag::new("V2 has no bare { } blocks: a { that starts a statement is a dict", t.span)
                        .hint("write the statements without the braces, or in a function"))
                }
                Tok::Kw(_) => return Err(Diag::new(format!("expected a dict key, found {}", t.tok), t.span)),
                // Python's `{1: "x"}`: V2's keys are strings.
                Tok::Int(n) => {
                    return Err(Diag::new("dict keys are names, strings or [expr]", t.span).hint(format!("dict keys are strings: write \"{n}\": or [str({n})]:")))
                }
                // JavaScript's `{...a, ...b}`, Python's `{**a, **b}`: a merge.
                Tok::Op(Op::Ellipsis | Op::StarStar) => return Err(Diag::new("dict keys are names, strings or [expr]", t.span).hint(MERGE_HINT)),
                _ => return Err(Diag::new("dict keys are names, strings or [expr]", t.span)),
            };
            if statement && entries.is_empty() && !self.at_op(Op::Colon) {
                return Err(Diag::new("V2 has no bare { } blocks: a { that starts a statement is a dict", self.span())
                    .hint("write the statements without the braces, or in a function"));
            }
            self.expect_op(Op::Colon).map_err(|d| {
                // JavaScript's `({name}) => …` isn't a dict.
                let open = around(&self.toks, self.pos).0.and_then(|j| around(&self.toks, j).0);
                if open.is_some_and(|j| matches!(self.toks[j].tok, Tok::Op(Op::LParen)) && matches!(after_parens(&self.toks, j), Some(Tok::Op(Op::FatArrow)))) {
                    return d;
                }
                let (word, value) = match &self.toks[self.pos - 1].tok {
                    Tok::Ident(n) => (n.to_string(), n.to_string()),
                    Tok::Str(_) => (written(self.sm, self.prev_span()).to_string(), "1".to_string()),
                    _ => return d,
                };
                match self.peek() {
                    // JavaScript's `{name, age}`; Python's set, `{"a", "b"}`.
                    Tok::Op(Op::Comma) | Tok::RBrace => d.hint(format!("write each key with its value, as in {{{word}: {value}}}; V2 has no sets: use a list, as in [{word}]")),
                    Tok::Op(Op::Eq | Op::FatArrow) => d.hint(format!("a key and its value are written with :, as in {{{word}: …}}")),
                    _ => d,
                }
            })?;
            entries.push((key, self.expr()?));
            self.comma_or(matches!(self.peek(), Tok::RBrace), '}')?;
        }
    }

    /// Each `${…}` holds exactly one expression (3.5).
    fn fstring(&mut self, parts: Vec<FPartTok>) -> Result<Vec<FPart>, Diag> {
        let mut out = Vec::with_capacity(parts.len());
        for part in parts {
            match part {
                FPartTok::Lit(s) => out.push(FPart::Lit(s)),
                FPartTok::Expr { mut toks, fixed, span } => {
                    // The closing `}` of `${…}` ends the token list (a lone `}` can't appear
                    // inside it: the lexer balanced the braces).
                    let close = self.sm.span(span.file, span.hi - 1, span.hi);
                    toks.push(Token { tok: Tok::RBrace, span: close });
                    let mut sub =
                        Parser { sm: self.sm, toks, pos: 0, depth: self.depth, links: self.links, peak: self.links };
                    let expr = sub.expr()?;
                    self.peak = self.peak.max(sub.peak);
                    if matches!(sub.peek(), Tok::Op(Op::Colon)) {
                        // The hint fits the format as written: from the `:` to the closing `}`.
                        let colon = sub.span();
                        let text = &self.sm.file(span.file).text;
                        let spec = text.get(colon.hi as usize..close.lo as usize).unwrap_or_default();
                        let written = text.get(expr.span.lo as usize..expr.span.hi as usize).unwrap_or_default();
                        return Err(Diag::new(ONLY_FIXED, colon).hint(format_hint(spec, written)));
                    }
                    if !matches!(sub.peek(), Tok::RBrace) || sub.pos + 1 != sub.toks.len() {
                        // `${3,5:.2f}`: a decimal comma.
                        let hint = decimal_comma(&sub.toks, sub.pos, self.sm);
                        return Err(Diag { hint, ..Diag::new(format!("expected `}}` to close the ${{…}}, found {}", sub.peek()), sub.span()) });
                    }
                    out.push(FPart::Expr { expr, fixed });
                }
            }
        }
        Ok(out)
    }
}

/// Convenience for tests holding source text.
#[cfg(test)]
pub fn parse_str(src: &str) -> Result<Vec<Stmt>, String> {
    let mut sm = SourceMap::new();
    let id = sm.add(std::path::PathBuf::from("t.v2"), "t.v2".into(), src);
    let toks = super::lexer::lex(&sm, id).map_err(|d| d.message)?;
    let mut program = parse_program(&sm, toks).map_err(|d| d.message)?;
    super::resolve::resolve(&mut program);
    Ok(program)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(src: &str) -> String {
        parse_str(src).unwrap_err()
    }

    fn expr_of(src: &str) -> Expr {
        let mut prog = parse_str(src).unwrap();
        match prog.remove(0).kind {
            StmtKind::Expr(e) => e,
            other => panic!("not an expression statement: {other:?}"),
        }
    }

    /// A compact rendering of an expression's structure, for precedence tests.
    fn show(e: &Expr) -> String {
        match &e.kind {
            ExprKind::Int(n) => n.to_string(),
            ExprKind::Name(n, _) => n.to_string(),
            ExprKind::Str(s) => format!("{s:?}"),
            ExprKind::Null => "null".into(),
            ExprKind::Bool(b) => b.to_string(),
            ExprKind::Unary(op, _, x) => format!("({} {})", if *op == UnOp::Neg { "-" } else { "!" }, show(x)),
            ExprKind::Binary(op, _, a, b) => format!("({op:?} {} {})", show(a), show(b)),
            ExprKind::And(a, b) => format!("(&& {} {})", show(a), show(b)),
            ExprKind::Or(a, b) => format!("(|| {} {})", show(a), show(b)),
            ExprKind::Coalesce(a, b) => format!("(?? {} {})", show(a), show(b)),
            ExprKind::Ternary(c, a, b) => format!("(? {} {} {})", show(c), show(a), show(b)),
            ExprKind::Call { callee, args, .. } => format!("{}({})", show(callee), args.len()),
            ExprKind::Member { obj, name, optional } => format!("{}{}{}", show(obj), if *optional { "?." } else { "." }, name.text),
            ExprKind::OptChain(x) => format!("opt[{}]", show(x)),
            ExprKind::Index { obj, index, .. } => format!("{}[{}]", show(obj), show(index)),
            ExprKind::Slice { obj, lo, hi, .. } => format!(
                "{}[{}:{}]",
                show(obj),
                lo.as_ref().map(|x| show(x)).unwrap_or_default(),
                hi.as_ref().map(|x| show(x)).unwrap_or_default()
            ),
            ExprKind::List(xs) => format!("[{}]", xs.iter().map(show).collect::<Vec<_>>().join(", ")),
            ExprKind::Dict(es) => format!("{{{}}}", es.len()),
            ExprKind::Func(f) => {
                let mut ps: Vec<String> = f.params.iter().map(|(p, d)| d.as_ref().map_or_else(|| p.text.to_string(), |d| format!("{}={}", p.text, show(d)))).collect();
                ps.extend(f.rest.iter().map(|r| format!("...{}", r.text)));
                let body = match &f.body {
                    FuncBody::Expr(e) => show(e),
                    FuncBody::Block(b) => format!("{{stmts {}}}", b.stmts.len()),
                };
                format!("(=> [{}] {body})", ps.join(" "))
            }
            other => format!("{other:?}"),
        }
    }

    #[test]
    fn precedence_table() {
        assert_eq!(show(&expr_of("a ? b : c ?? d || e && f == g < h + i * -j ** k")), "(? a b (?? c (|| d (&& e (Eq f (Lt g (Add h (Mul i (- (Pow j k))))))))))");
        assert_eq!(show(&expr_of("-2 ** 2")), "(- (Pow 2 2))");
        assert_eq!(show(&expr_of("2 ** -1")), "(Pow 2 -1)");
        assert_eq!(show(&expr_of("a - -1")), "(Sub a -1)");
        assert_eq!(show(&expr_of("-(-9223372036854775808)")), "(- -9223372036854775808)");
        assert!(matches!(expr_of("-1.5").kind, ExprKind::Float(x) if x == -1.5));
        assert_eq!(show(&expr_of("2 ** 3 ** 2")), "(Pow 2 (Pow 3 2))");
        assert_eq!(show(&expr_of("a - b - c")), "(Sub (Sub a b) c)");
        assert_eq!(show(&expr_of("x not in xs")), "(NotIn x xs)");
        assert_eq!(show(&expr_of("!a && b")), "(&& (! a) b)");
        assert_eq!(show(&expr_of("-9223372036854775808")), "-9223372036854775808");
    }

    #[test]
    fn postfix_and_optional_chains() {
        assert_eq!(show(&expr_of("a.b.c(1)[2]")), "a.b.c(1)[2]");
        assert_eq!(show(&expr_of("a?.b.c(f())")), "opt[a?.b.c(1)]");
        assert_eq!(show(&expr_of("(a?.b).c")), "opt[a?.b].c");
        assert_eq!(show(&expr_of("s[1:3]")), "s[1:3]");
        assert_eq!(show(&expr_of("s[:2]")), "s[:2]");
        assert_eq!(show(&expr_of("s[1:]")), "s[1:]");
        assert_eq!(show(&expr_of("h.from")), "h.from");
    }

    #[test]
    fn literals_lambdas_and_calls() {
        assert_eq!(show(&expr_of("[1, 2, 3,]")), "[1, 2, 3]");
        assert_eq!(show(&expr_of("{name: \"Ada\", \"x y\": 1, [k]: 2}")), "{3}");
        assert_eq!(show(&expr_of("x => x * 2")), "(=> [x] (Mul x 2))");
        assert!(parse_str("let f = s => {\n  return s + \"!\"\n}").is_ok());
        let e = expr_of("f(1, ...xs, sep: \"-\", end: \"\")");
        let ExprKind::Call { args, .. } = e.kind else { panic!() };
        assert!(matches!(args[1], Arg::Spread(_)) && matches!(args[3], Arg::Named(..)));
    }

    #[test]
    fn statements() {
        let src = r#"let a = 1
const B = 2
let c
a += 1
d.x = 3
e[0] = 4
if a > 1 {
    print("big")
} elif a == 1 {
    print("one")
}
else {
    print("small")
}
while false { break }
for i in 0..10 { continue }
for k, v in {x: 1} { print(k, v) }
func f(x, y = 2, ...rest) {
    return x
}
try {
    throw "e"
}
catch e {
} finally {
}
import "./util.v2" as util
import { mean, "odd-name" as odd } from py.statistics
import py.numpy as np
import { mean as m2 } from @py.stats
extern "m" as m { double cos(double x); }
"#;
        let prog = parse_str(src).unwrap();
        assert_eq!(prog.len(), 17);
        assert!(matches!(prog[6].kind, StmtKind::If { ref arms, else_: Some(_) } if arms.len() == 2));
        assert!(matches!(prog[8].kind, StmtKind::For { iter: ForIter::Range(..), .. }));
        let StmtKind::Func(f) = &prog[10].kind else { panic!() };
        assert_eq!((f.params.len(), f.rest.as_ref().map(|r| &*r.text)), (2, Some("rest")));
        let StmtKind::Extern(x) = &prog[16].kind else { panic!() };
        assert_eq!((x.decls.len(), x.alias.as_ref().map(|a| &*a.text)), (1, Some("m")));
    }

    #[test]
    fn syntax_errors_with_4_5_messages() {
        assert_eq!(err("a < b < c"), "comparisons cannot be chained; write a < b && b < c");
        assert_eq!(err("not x"), "not is only used in 'not in'; negate with !x");
        assert_eq!(err("f() = 1"), "cannot assign to this expression");
        assert_eq!(err("a?.b = 1"), "cannot assign through ?.");
        assert_eq!(err("let d = {1: 2}"), "dict keys are names, strings or [expr]");
        assert_eq!(err("let d = {true 2}"), "expected a dict key, found keyword `true`");
        assert_eq!(err("try { }"), "try needs a catch or a finally");
        assert_eq!(err("let r = 0..3"), "a..b is only allowed in a for head; use range(a, b)");
        assert_eq!(err("for i, x in 0..3 { }"), "a range loop takes one variable");
        assert_eq!(err("func f(a, a) { }"), "duplicate parameter 'a'");
        assert_eq!(err("func f(a = 1, b) { }"), "a parameter without a default can't follow one with a default");
        assert_eq!(err("func f(...r, b) { }"), "...rest must be the last parameter");
        assert_eq!(err("f(a: 1, 2)"), "a positional argument can't follow a named one");
        assert_eq!(err("f(a: 1, a: 2)"), "argument 'a' is given twice");
        assert_eq!(err("if x\n{\n}"), "expected {");
        assert_eq!(err("@export { f }"), "@export is only valid inside an embedded block");
        assert_eq!(err("import { \"from\" } from py.x"), "quoted name 'from' needs an alias: \"from\" as NAME");
        assert_eq!(err("import { from } from py.x"), "the V2 keyword 'from' needs an alias: from as NAME");
        assert_eq!(err("import stats as s"), "only a package selector (py.name, js.name) can be imported as a whole module");
        assert_eq!(err("extern \"c\" { union u f(void); }"), "unions are not supported in extern: pass a pointer to one, or wrap the function in a @c block");
        // A header's names go under `as` (16.11): neither the parser nor `v2 check` sees them.
        assert_eq!(err("extern \"c\" {\n    #include <time.h>\n}"), "an extern with #include needs a name for the header's functions");
        assert!(parse_str("extern \"c\" as c {\n    #include <time.h>\n}").is_ok());
        // Without one the line may be a comment in another language's way.
        let d = diag("extern \"c\" {\n    # if it is negative\n    int abs(int x);\n}");
        let hint = "write extern \"lib\" as name { … } and call them as name.function(…); if the line is a comment, start it with //";
        assert_eq!((d.message.as_str(), d.hint.as_deref()), ("an extern with #if needs a name for its functions", Some(hint)));
        let d = diag("extern \"c\" {\n    # the size\n    int abs(int x);\n}");
        assert_eq!((d.message.as_str(), d.hint.as_deref()), ("C has no directive `#the`", Some("comments start with //, in an extern body too")));
        assert_eq!(err("@c fast {\n  @export { \"int f(...)\" }\n}"), "compiled blocks export functions by name");
        assert_eq!(err("import { f } from \"odd name\""), "a block label can't be a string");
        assert_eq!(err("import { f } from @py.\"odd name\""), "a block label can't be a string");
        assert_eq!(diag("import { f } from \"odd name\"").hint.as_deref(), Some(LABEL_HINT));
        assert_eq!(err("let x = -9223372036854775808 ** 1"), "integer literal does not fit in 64 bits");
        assert_eq!(err("} else if x {"), "unmatched `}`");
        assert_eq!(err("if a {\n} else if b {\n}"), "V2 writes `else if` as `elif`");
        assert_eq!(err("print(1)\n+ 2"), "expected an expression, found `+`");
    }

    #[test]
    fn blocks() {
        let prog = parse_str("@py stats {\n    def f(): pass\n    @export { f }\n}\nprint(@py(n, k: 3) { n * k })").unwrap();
        let StmtKind::Block(b) = &prog[0].kind else { panic!("statement block") };
        assert_eq!(&*b.tag.text, "py");
        assert_eq!(b.label.as_ref().unwrap().text.as_ref(), "stats");
        assert!(b.directives.exports.is_some());
        let StmtKind::Expr(Expr { kind: ExprKind::Call { args, .. }, .. }) = &prog[1].kind else { panic!() };
        let Arg::Pos(Expr { kind: ExprKind::Block(v), .. }) = &args[0] else { panic!("block value") };
        assert_eq!(v.args.len(), 2);
        assert!(matches!(&v.args[0].1.kind, ExprKind::Name(n, _) if &**n == "n"));
    }

    #[test]
    fn block_static_checks() {
        assert_eq!(
            err("print(@py {\n  def f(): pass\n  @export { f }\n})"),
            "a block with @export is a definition block and cannot be used as a value"
        );
        assert_eq!(err("@c(x) { int y; }"), "compiled blocks take no args — @export a function and call it with arguments");
        assert_eq!(err("@zig(x) { _ = 1; }"), "compiled blocks take no args — @export a function and call it with arguments");
        // Also where V2 wouldn't take the args of any block: that hint would lead here.
        for src in ["@c(len(xs)) { int y; }", "@c(3) { int y; }", "@rust(5) { let _ = 1; }", "@go(a = 1) { }", "@cpp fast(n: 1) { int y; }"] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.hint.as_deref()), ("compiled blocks take no args — @export a function and call it with arguments", None), "{src}");
            assert_eq!(&src[d.span.lo as usize..d.span.hi as usize], "(", "{src}");
        }
        assert!(parse_str("@c() { int y; }").is_ok());
        assert_eq!(err("@py(a, a: 1) { a }"), "block arg 'a' is given twice");
        assert_eq!(err("@py(m) {\n  @import { mean as m } from py.statistics\n}"), "'m' is already declared in this block");
        assert_eq!(err("@py(np) {\n  @import py.numpy as np\n}"), "the whole-module form, import PACKAGE as NAME, is only valid in V2 code");
        assert_eq!(err("@py { 1 }\n.x"), "a block value must be in parentheses here: (@py { … }).m()");
    }

    /// The whole diagnostic, for tests that check the hint or the position.
    fn diag(src: &str) -> Diag {
        let mut sm = SourceMap::new();
        let id = sm.add(std::path::PathBuf::from("t.v2"), "t.v2".into(), src);
        super::super::lexer::lex(&sm, id).and_then(|toks| parse_program(&sm, toks)).unwrap_err()
    }

    #[test]
    fn a_decimal_comma_gets_the_number_with_a_point() {
        // 2.4 (round 20): `19,99` with no spaces where one expression ends, in the user's number.
        let hint = |src: &str| diag(src).hint;
        let point = |n: &str| Some(format!("decimal numbers use a point: write {}, not {n}", n.replace(',', ".")));
        assert_eq!(hint("let preis = 19,99"), point("19,99"));
        assert_eq!(hint("let x = 1\nx = 2,5"), point("2,5"));
        assert_eq!(hint("let x = 1\nif x > 2,5 { print(1) }"), point("2,5"));
        assert_eq!(hint("print(\"${3,5:.2f}\")"), point("3,5"));
        assert_eq!(hint("print(\"${1_000,5}\")"), point("1_000,5"));
        assert_eq!(hint("func f() {\n    return 2,5\n}"), point("2,5"));
        // Round 20: three digits after the `,` may be thousands, so both readings; more groups of
        // three are (`1,000` and `1,000,000` stop at the lexer's leading zeros first).
        let thousands = |n: &str, rest: &str| Some(format!("numbers are written without thousands commas: {} or {}{rest}", n.replace(',', ""), n.replace(',', "_")));
        assert_eq!(hint("let x = 1,500"), thousands("1,500", " (a decimal one has a point: 1.5)"));
        assert_eq!(hint("let x = 12,345"), thousands("12,345", " (a decimal one has a point: 12.345)"));
        assert_eq!(hint("print(\"${1,500}\")"), thousands("1,500", " (a decimal one has a point: 1.5)"));
        assert_eq!(hint("let n = 1,500,250"), thousands("1,500,250", ""));
        assert_eq!(hint("let x = 1234,567"), point("1234,567"));
        assert_eq!(hint("let x = 0,500"), point("0,500"));
        assert_eq!(hint("let x = 1,5,2"), Some("V2 declares one name per let: let a = 1, then let b = 2 (or one list, let ab = [1, 2])".into()));
        // A float literal ends a run, thousands only; another run with one gets no number hint.
        assert_eq!(hint("let total = 1,234,567.89"), thousands("1,234,567.89", ""));
        assert_eq!(hint("let x = 1,234.5"), thousands("1,234.5", ""));
        for no_number in ["let x = 19,99.5", "let x = 1,234.5,678", "let x = 1.5,234"] {
            assert_eq!(hint(no_number), Some("V2 declares one name per let: let a = 1, then let b = 2 (or one list, let ab = [1, 2])".into()), "{no_number}");
        }
        // With a space it is a list of values, and a tuple keeps its own hint.
        assert_eq!(hint("let x = 1\nif x > 2, 5 { print(1) }"), None);
        assert_eq!(hint("let p = (2,5)").as_deref(), Some("V2 has no tuples: write a list, as in [1, 2]"));
        assert!(parse_str("print(round(2,5))").is_ok());
    }

    #[test]
    fn python_and_javascript_habits_get_hints() {
        // 2.4: what V2 writes instead, from the tokens where the parser stopped.
        let hint = |src: &str| diag(src).hint.unwrap_or_else(|| panic!("no hint for {src:?}"));
        assert_eq!(hint("def add(a, b):\n    return a"), "V2 writes functions as func add(a, b) { ... }");
        assert_eq!(hint("function add(a, b) {\n}"), "V2 writes functions as func add(a, b) { ... }");
        assert_eq!(hint("fn add(a) {\n}"), "V2 writes functions as func add(a, b) { ... }");
        assert_eq!(hint("var x = 1"), "V2 declares variables with let: let x = 1");
        assert_eq!(hint("print(a and b)"), "V2 writes and, or and not as &&, || and !");
        assert_eq!(hint("if a or b {\n}"), "V2 writes and, or and not as &&, || and !");
        assert_eq!(hint("if x is null {\n}"), "V2 compares with == and !=, as in x == null");
        assert_eq!(hint("let f = g(x) => x * 2"), "the parameters come before =>: x => x * 2, or (a, b) => a + b");
        assert_eq!(hint("i++"), "V2 has no ++: write x += 1");
        assert_eq!(hint("i--\n"), "V2 has no --: write x -= 1");
        assert_eq!(hint("print(1 === 1)"), "V2 compares with == (there is no ===)");
        assert_eq!(hint("print(1 !== 2)"), "V2 compares with != (there is no !==)");
        assert_eq!(hint("for i in 1..=3 {\n}"), "a..b leaves out b: for 1, 2 and 3 write 1..4");
        assert_eq!(hint("dumps(d, indent=2)"), "V2 writes a named argument as name: value, as in f(x, indent: 2)");
        // Round 21 (L2): a typed catch, Python's unpacking loops and *args.
        let any = "V2 catches every error: catch e { … }";
        assert_eq!(diag("try {\n} catch (e: Error) {\n}").message, "expected `)`, found `:`");
        assert_eq!(hint("try {\n} catch (e: Error) {\n}"), any);
        assert_eq!(hint("try {\n} catch (Exception e) {\n}"), any);
        let names = "a for loop takes one name, or two (index or key, then item): for e in walk(d) { let root = e[0] … }, or loop in a @py block";
        assert_eq!(diag("for root, dirs, files in walk(\".\") {\n}").message, "expected `in`, found `,`");
        for src in ["for root, dirs, files in walk(\".\") {\n}", "for i, (a, b) in [[1, 2]] {\n}", "for i, [a, b] in xs {\n}", "for [a, b] in xs {\n}", "for (a, b) in xs {\n}"] {
            assert_eq!(hint(src), names, "{src}");
        }
        assert_eq!(hint("for (let i = 0; i < 3; i++) {\n}"), "for x in xs { … }");
        assert_eq!(diag("func f(*args) {\n}").message, "expected a parameter name, found `*`");
        assert_eq!(hint("func f(*args) {\n}"), "V2 collects extra arguments with ...args");
        assert_eq!(hint("let f = (a, *rest) => a"), "V2 collects extra arguments with ...rest");
        // Python's keyword-only `*` alone isn't a rest parameter (review of round 21).
        assert_eq!(diag("func f(a, *, b) {\n}").hint, None);
        assert_eq!(hint("if x > 1:\n    print(x)"), "V2 puts a block in { }, not after a colon: if x > 1 { ... }");
        assert_eq!(hint("let f = function(x) {\n    return x\n}"), "V2 writes an anonymous function as (x) => { ... }");
        // The import forms; Python's `{n}` is text since strings fill in `${…}` (11.3).
        assert!(parse_str("print(\"hello {n} {{n}} and \\${n} and ${1}\")").is_ok(), "braces and an escaped ${{ are text");
        assert_eq!(hint("let f = lambda x: x * 2"), "V2 writes an anonymous function as x => x * 2");
        assert_eq!(hint("raise ValueError(\"bad\")"), "V2 throws an error with throw error(\"ValueError\", \"bad\")");
        assert_eq!(hint("throw new Error(\"bad\")"), "V2 has no new: throw error(\"Error\", \"bad\"), or throw \"bad\" for a plain Error");
        assert_eq!(hint("let d = new Date()"), "V2 has no new: call it, as in Date(…)");
        let step = "V2 slices have no step: xs[a:b] takes the items from a up to b (a @py block has xs[::2])";
        assert_eq!(hint("print(\"abcdef\"[::2])"), step);
        assert_eq!(hint("let xs = [1]\nprint(xs[1:5:2])"), step);
        assert_eq!(hint("let a = [1]\nlet b = [0, ...a]"), "... spreads a list into a call's arguments only: join lists with +, as in [0] + a");
        assert_eq!(hint("let f = () => ({1: \"x\"})"), "dict keys are strings: write \"1\": or [str(1)]:");
        assert_eq!(hint("let a = null\na ??= 5"), "V2 has no ??=: write a = a ?? …");
        assert_eq!(hint("let x = 1\nif x > 2 {\n} elsif x > 0 {\n}"), "V2 writes elif: } elif x > 0 { ... }");
        assert_eq!(hint("x := 1"), "V2 declares a name with let x = …, and assigns to it with x = …");
        assert_eq!(hint("import * from py.math"), "V2 has no import *: list the names, import { sqrt, pi } from py.math, or import the module, import py.math as math");
        assert_eq!(hint("let y = await foo()"), "V2 has no await: when a call returns a Promise or a coroutine, V2 waits for its result, so write foo(…)");
        // A body on the header's line, without braces; `and` keeps its own hint.
        assert_eq!(hint("let x = 1
if (x == 1) print(x)"), "the body goes in braces, even for one statement: if … { ... }");
        assert_eq!(hint("for x in [1] print(x)"), "the body goes in braces, even for one statement: for … { ... }");
        assert_eq!(hint("func f() {
    while true break
}"), "the body goes in braces, even for one statement: while … { ... }");
        assert_eq!(hint("let x = 1
if x and x {
}"), "V2 writes and, or and not as &&, || and !");
        assert_eq!(hint("let if = 1"), "if is one of V2's own words: pick another name, as in if_");
        assert_eq!(hint("Let x = 1"), "V2's own words are written in small letters: let");
        assert_eq!(hint("let x = 1\nIf x > 0 {\n}"), "V2's own words are written in small letters: if");
        assert_eq!(hint("if true {\n} Else {\n}"), "V2's own words are written in small letters: else");
        assert_eq!(hint("let p = (1, 2)"), "V2 has no tuples: write a list, as in [1, 2]");
        // A comma in an index, also after a call that is closed (`idxmax()`).
        let index = "an index takes one key: write x[a][b], or, for a pandas or numpy handle, do it in a block, as in @py(df) { df.loc[r, \"col\"] }";
        assert_eq!(hint("let df = 1\nprint(df.loc[df.idxmax(), \"x\"])"), index);
        assert_eq!(hint("let a = [1]\nprint(a[0, 1])"), index);
        assert_eq!(hint("let xs = [1]\nlet ys = [x * 2 for x in xs]"), "V2 has no comprehensions: write xs.map(x => x * 2), or xs.filter(x => x > 0)");
        assert_eq!(hint("let a, b = 1, 2"), "V2 declares one name per let: let a = 1, then let b = 2 (or one list, let ab = [1, 2])");
        assert_eq!(hint("func f() {\n    return 1, 2\n}"), "V2 returns one value: return a list, as in return [a, b]");
        assert_eq!(hint("{\n    print(\"x\")\n}"), "write the statements without the braces, or in a function");
        assert_eq!(hint("let x = 1\nif x = 2 {\n    print(x)\n}"), "V2 compares with ==, as in if x == 2 { ... }");
        assert_eq!(hint("let x = 1\nwhile x = 1 {\n}"), "V2 compares with ==, as in if x == 2 { ... }");
        assert_eq!(hint("{\n    let a = 1\n}"), "write the statements without the braces, or in a function");
        let class = "V2 has no classes: keep the data in a dict and write functions for the rest, or write the class in a @py or @js block";
        assert_eq!(hint("class Point {\n}"), class);
        assert_eq!(hint("class Point:\n    pass"), class);
        let switch = "V2 has no switch or match: write if x == 1 { ... } elif x == 2 { ... } else { ... }";
        for src in ["switch x {\n}", "let x = 1\nswitch (x) {\n}", "match x:\n    case 1: pass"] {
            assert_eq!(hint(src), switch, "{src}");
        }
        let args = "block args are `name` or `name: expr`, as in @py(n: len(xs))";
        assert_eq!(hint("let data = [1]\n@py(data.copy()) { 1 }"), args);
        assert_eq!(hint("@py(1 + 2) { 1 }"), args);
        assert_eq!(hint("let s = \"big\" if x > 2 else \"small\""), "V2 writes a conditional value as cond ? a : b, as in x > 2 ? \"big\" : \"small\"");
        assert_eq!(hint("try {\n} except (e) {\n}"), "V2 writes except as catch: try { ... } catch e { ... }");
        assert_eq!(hint("try {\n}\nexcept (e) {\n}"), "V2 writes except as catch: try { ... } catch e { ... }");
        assert_eq!(hint("func by_len(s) => len(s)"), "a named function has a { } body: func by_len(s) { return … }, or write let by_len = (s) => …");
        assert_eq!(hint("func f(a, b = 2, ...c) => a"), "a named function has a { } body: func f(a, b = 2, ...c) { return … }, or write let f = (a, b = 2, ...c) => …");
        assert_eq!(hint("print \"hi\""), "print is a function in V2: print(\"hello\")");
        // A quote inside the text; without one that ends the quotation, it is a missing sign or comma.
        for (src, word) in [("print(\"He said \"hi\" to me\")", "hi"), ("let j = \"{\"a\": 1}\"", "a"), ("print(\"the \"bur\", he said\")", "bur")] {
            assert_eq!(hint(src), format!("the \" before {word} ends a string: write \\\" for a quote inside the text, or add the one that is missing"), "{src}");
        }
        for src in ["print(\"Hello \"name)", "print(\"Hello \"name, \"!\")", "print(\"a b\"split(\" \"))", "print(\"a\" b)"] {
            assert_eq!(diag(src).hint, None, "{src}");
        }
        // Python's import forms (11.8: `import numpy as np` reads as the label numpy, then `as`).
        let numpy = "a Python module is imported with import py.numpy as np; another .v2 file with import \"./util.v2\" as util";
        assert_eq!(diag("import numpy as np").message, "only a package selector (py.name, js.name) can be imported as a whole module");
        assert_eq!(hint("import numpy as np"), numpy);
        assert_eq!(hint("import numpy"), numpy.replace(" as np;", " as numpy;"));
        assert_eq!(hint("import os.path"), "a Python module is imported with import py.os.path as path; another .v2 file with import \"./util.v2\" as util");
        // JavaScript's import forms.
        assert_eq!(hint("import dayjs from \"dayjs\""), "V2 imports a JavaScript default export with import default as dayjs from js.dayjs");
        assert_eq!(hint("import x from \"./x.js\""), "V2 imports a JavaScript default export with import default as x from js.\"./x.js\"");
        assert_eq!(hint("import mean from \"py.statistics\""), "a package is written py.statistics, without quotes");
        assert_eq!(hint("import chunk as c from \"lodash\""), "V2 imports names with import chunk as c from js.lodash");
        assert_eq!(hint("import { chunk } from \"lodash\""), "V2 imports names with import chunk from js.lodash");
        assert_eq!(hint("import { chunk, zip as z } from \"lodash\""), "V2 imports names with import { chunk, zip as z } from js.lodash");
        assert_eq!(hint("import { \"default\" as d, \"$x\" as x } from \"lodash\""), "V2 imports names with import { default as d, \"$x\" as x } from js.lodash");
        assert_eq!(hint("import * as fs from \"node:fs\""), "V2 imports a whole package with import js.\"node:fs\" as fs");
        assert_eq!(hint("import * as m from py.math"), "V2 imports a whole package with import py.math as m");
        // Another .v2 file, in each form: it is imported whole.
        assert_eq!(hint("import { bump } from \"./lib/side.v2\""), "another .v2 file is imported whole: import \"./lib/side.v2\" as side, then side.bump(…)");
        assert_eq!(hint("import bump as b from \"./lib/side.v2\""), "another .v2 file is imported whole: import \"./lib/side.v2\" as side, then side.bump(…)");
        assert_eq!(hint("import util from \"./util.v2\""), "another .v2 file is imported whole: import \"./util.v2\" as util");
        assert_eq!(hint("import * as u from \"./util.v2\""), "another .v2 file is imported whole: import \"./util.v2\" as u");
        assert_eq!(hint("import { f } from js.\"./util.v2\""), "another .v2 file is imported whole: import \"./util.v2\" as util");
        // A backslash is part of the name, and the hint's path a V2 string.
        assert_eq!(hint(r#"import { f } from "./a\\b.v2""#), r#"another .v2 file is imported whole: import "./a\\b.v2" as a_b, then a_b.f(…)"#);
        assert_eq!(hint("from statistics import mean"), "V2 imports names with import mean from py.statistics");
        assert_eq!(hint("from py.statistics import mean"), "V2 imports names with import mean from py.statistics");
        assert_eq!(hint("from js.lodash import chunk, zip"), "V2 imports names with import { chunk, zip } from js.lodash");
        assert_eq!(hint("from python import f"), "V2 imports names with import f from py.python");
        assert_eq!(hint("from os.path import join, exists as e"), "V2 imports names with import { join, exists as e } from py.os.path");
        assert_eq!(hint("import format from js.date-fns"), "a package name with - goes in quotes: js.\"date-fns\"");
        assert_eq!(hint("import { f } from \"py.statistics\""), "a package is written py.statistics, without quotes");
        assert_eq!(hint("import { f } from \"js.date-fns\""), "a package is written js.\"date-fns\": the quotes go around the name only");
        assert_eq!(hint("import { format } from js.date-fns"), "a package name with - goes in quotes: js.\"date-fns\"");
        assert_eq!(hint("import { x } from js.left-pad-x\n"), "a package name with - goes in quotes: js.\"left-pad-x\"");
        for (src, name) in [("js.utf-8-validate", "utf-8-validate"), ("js.is-in-browser", "is-in-browser"), ("js.deep-for-each", "deep-for-each"), ("js.lodash-4", "lodash-4")] {
            assert_eq!(hint(&format!("import {{ f }} from {src}")), format!("a package name with - goes in quotes: js.\"{name}\""), "{src}");
        }
        assert_eq!(hint("import js.date-fns as dfns"), "a package name with - goes in quotes: import js.\"date-fns\" as dfns");
        assert_eq!(hint("import js.date-fns"), "a package name with - goes in quotes: import js.\"date-fns\" as date_fns");
        assert_eq!(hint("func greet(name, greeting: \"hello\") {\n}"), "V2 has no type annotations; a default is written with =, as in func f(x, key = 1)");
        assert_eq!(diag("import py.os.path").hint.as_deref(), Some("import py.os.path as path"));
        // An error with nothing of the kind keeps no hint.
        assert_eq!(diag("let = 1").hint, None);
    }

    #[test]
    fn a_misspelled_keyword_is_named() {
        // 2.4: the caret is on the word itself, at a statement's start or after a body's `}`.
        for (src, at, word, keyword) in [
            ("let n = 0\nwhlie n < 3 {\n    n += 1\n}", (2, 1), "whlie", "while"),
            ("whlie (n < 3) {\n}", (1, 1), "whlie", "while"),
            ("fi x > 2:\n    print(x)", (1, 1), "fi", "if"),
            ("fucn add(a, b) {\n    return a + b\n}", (1, 1), "fucn", "func"),
            ("func add(a, b) {\n    retrun a + b\n}", (2, 5), "retrun", "return"),
            ("let f = x => { retrun \"${x}\" }", (1, 16), "retrun", "return"),
            ("lte x = 1", (1, 1), "lte", "let"),
            ("lte x", (1, 1), "lte", "let"),
            ("cosnt X = 1", (1, 1), "cosnt", "const"),
            ("fro k, v in {a: 1} {\n}", (1, 1), "fro", "for"),
            ("fro (i in 0..3) {\n}", (1, 1), "fro", "for"),
            ("tyr {\n} catch e {\n}", (1, 1), "tyr", "try"),
            ("thorw error(\"ValueError\", \"bad\")", (1, 1), "thorw", "throw"),
            ("improt { mean } from py.statistics", (1, 1), "improt", "import"),
            ("improt \"./util.v2\" as util", (1, 1), "improt", "import"),
            ("extren \"m\" { double cos(double x); }", (1, 1), "extren", "extern"),
            ("try {\n} catch e {\n    rethrow e\n}", (3, 5), "rethrow", "throw"),
            ("if x {\n} esle {\n}", (2, 3), "esle", "else"),
            ("if x {\n}\nesle {\n}", (3, 1), "esle", "else"),
            ("if x {\n} elfi y {\n}", (2, 3), "elfi", "elif"),
            ("try {\n} catc e {\n}", (2, 3), "catc", "catch"),
            ("try {\n}\ncatc e {\n}", (3, 1), "catc", "catch"),
            ("try {\n} catch e {\n} finaly {\n}", (3, 3), "finaly", "finally"),
            // The same mistake twice is no name of the program's.
            ("whlie a {\n}\nwhlie b {\n}", (1, 1), "whlie", "while"),
        ] {
            let d = diag(src);
            assert_eq!((d.message, d.hint), (format!("expected a keyword, found name `{word}`"), Some(format!("did you mean '{keyword}'?"))), "{src}");
            assert_eq!((d.span.line, d.span.col), at, "{src}");
        }
        assert_eq!(diag("Func f(x) {\n}").hint.as_deref(), Some("V2's own words are written in small letters: func"));
        assert_eq!(diag("whlie (done) {\n}").hint.as_deref(), Some("did you mean 'while'? (a function is written with func: func whlie(…) { ... })"));
        // Where the word may be a variable, or the line isn't one that the keyword starts.
        for (src, hint) in [
            ("whale x", None),
            ("let whale = 3\nwhale x {\n}", None),
            ("func f(whale) {\n    whale x {\n    }\n}", None),
            ("import { whale } from py.sea\nwhale x {\n}", None),
            ("lets see what happens", None),
            ("Returns the sum", None),
            ("returns the sum", None),
            ("foreach x in xs {\n}", None),
            ("require \"json\"", None),
            ("set(x) y", None),
            ("print x", Some("print is a function in V2: print(\"hello\")")),
            ("wile(a, b) {\n}", Some("a function is written with func: func wile(…) { ... }")),
            ("tryy() {\n}", Some("a function is written with func: func tryy(…) { ... }")),
        ] {
            let d = diag(src);
            assert!(d.message.starts_with("expected end of line, found "), "{src}: {}", d.message);
            assert_eq!(d.hint.as_deref(), hint, "{src}");
        }
        // Not where a try's catch goes, and not for a mistake further in.
        assert_eq!(err("try {\n}\nwhlie true {\n}"), "try needs a catch or a finally");
        assert_eq!(err("tyrr(() => {\n    let = 5\n})"), "expected a name after `let`, found `=`");
    }

    #[test]
    fn a_name_is_not_taken_for_a_misspelled_keyword() {
        // 2.4: one letter is a name, and so is a word the file uses as one: in a statement, called on
        // a line of its own, in a text's `${…}`.
        let hint = |src: &str| diag(src).hint;
        let func = |name: &str| Some(format!("a function is written with func: func {name}(…) {{ ... }}"));
        for src in ["f(name) {\n    print(\"hello ${name}\")\n}\nf(\"Ada\")", "f(x) { return x * 2 }", "f(n) {\n    if n > 0 {\n        f(n - 1)\n    }\n}"] {
            assert_eq!(hint(src), func("f"), "{src}");
        }
        assert_eq!(hint("id(x) {\n}\nid(3)"), func("id"));
        assert_eq!(hint("id(x) {\n}; id(3); print(1)"), func("id"));
        assert_eq!(hint("white(x) {\n}\nprint(\"is ${white(3)} black\")"), func("white"));
        assert_eq!(hint("df(x) {\n}\nlet y = df(3)"), func("df"));
        // With one name in its brackets it may be both; a word in a text is no use of a name.
        for (src, name, keyword) in [("is(x) {\n}", "is", "if"), ("white (x) {\n}\nprint(\"white ${1} white\")", "white", "while"), ("white(x) {\n}\nwhite(3).run()", "white", "while")] {
            assert_eq!(hint(src), Some(format!("did you mean '{keyword}'? ({})", func(name).unwrap())), "{src}");
        }
        assert_eq!(hint("If (x) {\n}").as_deref(), Some("V2's own words are written in small letters: if"));
        assert_eq!(hint("is (x > 1) {\n}").as_deref(), Some("did you mean 'if'?"));
        // A text alone is no condition, but a comparison with one is.
        for src in ["it(\"adds\") {\n}", "it \"adds\" {\n}", "it \"adds ${n}\" {\n}"] {
            assert_eq!(hint(src), None, "{src}");
        }
        assert_eq!(hint("fi \"a\" == x {\n}").as_deref(), Some("did you mean 'if'?"));
        assert_eq!(hint("fi (\"a\" in xs) {\n}").as_deref(), Some("did you mean 'if'?"));
        // `ret s`, a function without its brackets: a let has a value or a type after the name.
        for src in ["func g() {\n    let s = 1\n    ret s\n}", "let xs = [1]\nlen xs", "get x", "lst x", "cost X"] {
            assert_eq!(hint(src), None, "{src}");
        }
        for (src, keyword) in [("set x = 1", "let"), ("lett x: number = 1", "let"), ("cost X = 1", "const"), ("tel x", "let")] {
            assert_eq!(hint(src), Some(format!("did you mean '{keyword}'?")), "{src}");
        }
        // Other languages' words, and a list of a word's own over several lines, which import has too.
        assert_eq!(err("try {\n}\nmatch x {\n    1 => 2\n}"), "try needs a catch or a finally");
        for src in ["report {\n    a,\n    b,\n}\nprint(1)", "imports {\n    a: 1,\n    b: 2,\n}", "imports { a: 1 }"] {
            assert_eq!(hint(src), None, "{src}");
        }
        assert_eq!(hint("improt {\n    a,\n    b,\n} from py.math\nlet = 5").as_deref(), Some("did you mean 'import'?"));
        assert_eq!(hint("fi x {\n} else if y {\n}").as_deref(), Some("did you mean 'if'?"));
        let export = "modules export every top-level name not starting with _";
        for src in ["export {\n    mean,\n    total,\n}", "export { mean }", "export func f() {\n}", "export default f", "if x {\n}\nexport const X = 1"] {
            assert_eq!(hint(src).as_deref(), Some(export), "{src}");
        }
        assert!(parse_str("let export = 1\nexport = 2\nprint(export)").is_ok());
    }

    #[test]
    fn signs_in_a_condition_get_hints_of_their_own() {
        // 2.4: an `=` in the head of an if, elif or while isn't always an `==` written short.
        let equal = "V2 compares with ==, as in if x == 2 { ... }";
        for (src, hint) in [
            ("if x !== 1 {\n}", "V2 compares with != (there is no !==)"),
            ("while (x !== 1) {\n}", "V2 compares with != (there is no !==)"),
            ("if x {\n} elif x !== 1 {\n}", "V2 compares with != (there is no !==)"),
            ("if x == 1 && y !== 2 {\n}", "V2 compares with != (there is no !==)"),
            ("if x === 1 {\n}", "V2 compares with == (there is no ===)"),
            ("if x =< 2 {\n}", "V2 compares with <= (there is no =<)"),
            ("if x =! 2 {\n}", "V2 compares with != (there is no =!)"),
            ("if x < = 2 {\n}", "<= is one sign, without a space: x <= 2"),
            ("while x > = 2 {\n}", ">= is one sign, without a space: x >= 2"),
            ("if x ??= 2 {\n}", "V2 has no ??=: write x = x ?? …"),
            ("if f(1, b=2) > 0 {\n}", "V2 writes a named argument as name: value, as in f(x, b: 2)"),
            ("while f(b=2) {\n}", "V2 writes a named argument as name: value, as in f(x, b: 2)"),
            ("while ((line = input()) != null) {\n}", "V2 has no assignment inside an expression: write it on a line of its own"),
            ("if (x = 1) {\n}", equal),
            ("if x = !y {\n}", equal),
            ("if x {\n} elif x = 1 {\n}", equal),
            ("if xs.any(x => x = 1) {\n}", equal),
            ("if len(x) => 1 {\n}", "V2 compares with >=, as in if x >= 3 { ... }"),
        ] {
            assert_eq!(diag(src).hint.as_deref(), Some(hint), "{src}");
        }
        // `=>` makes a function, which is always true.
        for (src, col, what) in [("if x => 1 {\n}", 6, "if"), ("if a {\n} elif x => 1 {\n}", 10, "elif"), ("while (n => 1) {\n}", 10, "while")] {
            let d = diag(src);
            let hint = format!("V2 compares with >=, as in {what} x >= 3 {{ ... }}");
            assert_eq!((&*d.message, d.span.col, d.hint), ("this condition is a function, which is always true", col, Some(hint)), "{src}");
        }
        assert!(parse_str("if xs.any(x => x > 1) {\n}").is_ok());
    }

    #[test]
    fn an_arrow_before_a_body_is_left_out() {
        // 2.4: `=>` is a `>=` only with a value after it and the end of the head behind that.
        let (out, compares) = ("leave out the =>: a body starts with {", "V2 compares with >=, as in if x >= 3 { ... }");
        let either = "a body starts with {, not with =>";
        for (src, message, hint) in [
            ("if n == 1 => {\n}", "expected {, found `=>`", out),
            ("if (n == 1) => {\n}", "expected {, found `=>`", out),
            ("while len(queue) > 0 => {\n}", "expected {, found `=>`", out),
            ("if x {\n} elif x == 2 => {\n}", "expected {, found `=>`", out),
            ("if x {\n} else => {\n}", "expected {, found `=>`", out),
            ("if x {\n}\nelse => {\n}", "expected {, found `=>`", out),
            ("try {\n} catch e => {\n}", "expected {, found `=>`", out),
            ("for x in f(1) => {\n}", "expected {, found `=>`", out),
            ("if x == 1 =>\n{\n}", "expected {, found `=>`", either),
            ("if x == 1 => print({a: 1})", "expected {, found `=>`", either),
            ("if x == 1 => f() else { g() }", "expected {, found `=>`", either),
            ("if x == 1 => xs.map(x => { return x })", "expected {, found `=>`", either),
            ("if len(x) => limit\nlet d = {a: 1}", "expected {, found `=>`", either),
            ("if x => {\n}", "this condition is a function, which is always true", out),
            ("if (x) => {\n}", "this condition is a function, which is always true", out),
            ("while x => print(x)", "this condition is a function, which is always true", either),
            ("if len(x) => limit && y in xs {\n}", "expected {, found `=>`", compares),
            ("if x {\n}\nelif len(x) => 1 {\n}", "expected {, found `=>`", compares),
            ("if len(x) => 1\n{\n}", "expected {, found `=>`", compares),
            ("if len(x) => 1:\n    f()", "expected {, found `=>`", compares),
            ("if len(x) => 1:", "expected {, found `=>`", compares),
            ("if x => limit {\n}", "this condition is a function, which is always true", compares),
            ("if x => limit\n{\n}", "this condition is a function, which is always true", compares),
        ] {
            let d = diag(src);
            assert_eq!((&*d.message, d.hint.as_deref()), (message, Some(hint)), "{src}");
        }
        assert_eq!(diag("let f = g(x) => { }").hint.as_deref(), Some("the parameters come before =>: x => x * 2, or (a, b) => a + b"));
    }

    #[test]
    fn a_comma_gets_the_hint_of_its_own_bracket() {
        // 2.4: JavaScript's `{name, age}`, a set, and a comma with no value before it.
        let name = Some("write each key with its value, as in {name: name}; V2 has no sets: use a list, as in [name]");
        let no_comprehensions = Some("V2 has no comprehensions: write xs.map(x => x * 2), or xs.filter(x => x > 0)");
        for (src, hint) in [
            ("let user = {name, age}", name),
            ("print({name, age})", name),
            ("func f(name) {\n    return {name, age: 1}\n}", name),
            ("let user = {age: 36, name}", name),
            ("let f = (name) => ({name})", name),
            ("let s = {\"a\", \"b\"}", Some("write each key with its value, as in {\"a\": 1}; V2 has no sets: use a list, as in [\"a\"]")),
            ("let user = {name = \"Ada\"}", Some("a key and its value are written with :, as in {name: …}")),
            ("let h = {\"a\" => 1}", Some("a key and its value are written with :, as in {\"a\": …}")),
            // JavaScript's unpacking isn't a dict.
            ("print(xs.map(({a}) => a))", None),
            ("let f = ({a, b}) => a + b", None),
            ("let xs = [1,, 2]", None),
            ("print(1,, 2)", None),
            ("print(1, end: , sep: 2)", None),
            ("let xs = [, 1]", None),
            ("print(xs[, 1])", None),
            ("let d = {a: 1,, b: 2}", None),
            ("func f() {\n    return [1,, 2]\n}", None),
            ("func f(a,, b) {\n}", None),
            ("let p = (1, 2)", Some("V2 has no tuples: write a list, as in [1, 2]")),
            ("let a = [1, 2], b = 3", Some("V2 declares one name per let: let a = 1, then let b = 2 (or one list, let ab = [1, 2])")),
            ("func f() { return 1, 2 }", Some("V2 returns one value: return a list, as in return [a, b]")),
            ("print(sum(x * 2 for x in xs))", no_comprehensions),
            ("let d = {k: 1 for k in xs}", no_comprehensions),
        ] {
            assert_eq!(diag(src).hint.as_deref(), hint, "{src}");
        }
    }

    #[test]
    fn a_head_that_misses_its_last_value_is_where_the_error_is() {
        // 4.1: the `{` after an operator reads as a dict's, and the next line would be blamed.
        for (src, sign, at) in [
            ("let age = 5\nif age >= {\n    print(\"a\")\n}", ">=", (2, 11)),
            ("if a > 3 && {\n    a = 3\n}", "&&", (1, 13)),
            ("if a > { print(\"a\") }", ">", (1, 8)),
            ("if a > {\n    @py { 1 }\n}", ">", (1, 8)),
            ("if ! {\n    return 1\n}", "!", (1, 6)),
            ("if a {\n} elif a == {\n    let b = 3\n}", "==", (2, 13)),
            ("if a > {\n    b()\n} else {\n}", ">", (1, 8)),
            ("while a < {\n}", "<", (1, 11)),
            ("for x in {\n    print(x)\n}", "in", (1, 10)),
            ("for i in 0.. {\n    print(i)\n}", "..", (1, 14)),
        ] {
            let d = diag(src);
            assert_eq!(d.message, format!("expected a value after `{sign}`, found `{{`"), "{src}");
            assert_eq!((d.span.line, d.span.col), at, "{src}");
        }
        // A dict there is a value, and a mistake in one keeps its place.
        for src in [
            "if p == {a: 1} {\n}",
            "if p == {} {\n}",
            "if p == {\n    a: 1\n} {\n}",
            "if p == {\n} && x {\n}",
            "if 0 == {\n}.len() {\n}",
            "for k in {} { }",
            "if x in {if: 1} { }",
            "let d = {\n}",
        ] {
            assert!(parse_str(src).is_ok(), "{src}");
        }
        assert_eq!(err("if p == {a = 1} {\n}"), "expected `:`, found `=`");
        assert_eq!(err("if p == {a = 1} && x {\n}"), "expected `:`, found `=`");
        assert_eq!(err("let b = a + {\n    print(\"x\")\n}"), "expected `:`, found `(`");
    }

    #[test]
    fn a_type_gets_its_hint_wherever_it_is_written() {
        // 2.4: a parameter's had one; a let's, a const's, a bare name's and a result's too.
        let arrow = Some("V2 has no type annotations: the parameters are names, as in (a, b) => a + b");
        let default = Some("V2 has no type annotations; a default is written with =, as in func f(x, key = 1)");
        for (src, message, hint) in [
            ("const x: number = 5", "expected `=`, found `:`", Some("V2 has no type annotations: write const x = …")),
            ("let x: number = 5", "expected end of line, found `:`", Some("V2 has no type annotations: write let x = …")),
            ("let xs: Array<int> = []", "expected end of line, found `:`", Some("V2 has no type annotations: write let xs = …")),
            ("x: int = 5", "expected end of line, found `:`", Some("V2 has no type annotations: write let x = …")),
            ("int x = 5", "expected end of line, found name `x`", Some("V2 has no type annotations: write let x = …")),
            ("int main() {\n}", "expected end of line, found name `main`", Some("V2 writes functions as func main(a, b) { ... }")),
            ("func f(x) -> int {\n}", "expected {, found `-`", Some("V2 has no type annotations: write func f(x) { … }")),
            ("func f(a, b = 1, ...c): number {\n}", "expected {, found `:`", Some("V2 has no type annotations: write func f(a, b = 1, ...c) { … }")),
            ("func f(\n    a\n) -> int {\n}", "expected {, found `-`", Some("V2 has no type annotations: write func f(…) { … }")),
            ("func f(a, b) int {\n}", "expected {, found name `int`", Some("nothing goes between the ) and the {: write func f(a, b) { … }")),
            ("func f(a int) {\n}", "expected `,` or `)`, found name `int`", default),
            ("func f(int a) {\n}", "expected `,` or `)`, found name `a`", default),
            ("let f = (a: number, b: number) => a + b", "expected `)`, found `:`", arrow),
            ("let f = (a, b): number => a + b", "expected `)`, found `,`", arrow),
            ("let f = (a): number => a", "expected end of line, found `:`", arrow),
            ("let int x = 5", "expected end of line, found name `x`", Some("V2 has no type annotations: write let x = … (or, for a name of two words, let int_x = …)")),
            ("const x int = 5", "expected `=`, found name `int`", Some("V2 has no type annotations: write const x = … (or, for a name of two words, const x_int = …)")),
            // No type: a name with a space, a missing `=`, a missing comma, a label.
            ("let mein name = 5", "expected end of line, found name `name`", Some("a name is one word, without spaces: mein_name")),
            ("let double x => x * 2", "expected end of line, found name `x`", Some("a name is one word, without spaces: double_x")),
            ("func f(a b) {\n}", "expected `,` or `)`, found name `b`", None),
            ("func f()a {\n}", "expected {, found name `a`", Some("nothing goes between the ) and the {: write func f() { … }")),
            ("name: \"Ada\"", "expected end of line, found `:`", None),
            ("let p = (x: 1, y: 2)", "expected `)`, found `:`", None),
            ("const x", "a const needs a value: const NAME = value", None),
        ] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.hint.as_deref()), (message, hint), "{src}");
        }
    }

    #[test]
    fn what_stands_before_a_functions_body_is_a_type_only_where_it_must_be() {
        // 2.4: after a colon or an arrow, a type has the end of the head behind it; a word may be a type or not.
        let colon = "V2 puts a block in { }, not after a colon: if x > 1 { ... }";
        let (types, between) = ("V2 has no type annotations: write func f(a) { … }", "nothing goes between the ) and the {: write func f(a) { … }");
        for (rest, hint) in [
            (": return a + 1", colon),
            (": print(a)", colon),
            (": a + 1", colon),
            (": print({a: 1})", colon),
            (": xs.map(x => { return x })", colon),
            (": xs.map(x => x * 2)", colon),
            (": return {\n    a: 1\n}", colon),
            (": if a { return 1 }", colon),
            (":\n    return a", colon),
            (":", colon),
            (": return a | 1", colon),
            (": int {\n}", types),
            (": int\n{\n}", types),
            (": int | str {\n}", types),
            (": null {\n}", types),
            (": string[] { return a }", types),
            (": Promise<string> {\n}", types),
            (" -> int {\n}", types),
            (" -> int:\n    return a", types),
            (" -> list[int] {\n}", types),
            (" -> int | None:\n    return a", types),
            (" -> a * 2", between),
            (" -> xs.map(x => { return x })", between),
            (": {\n}", between),
            (" -> {\n}", between),
            (" throws {\n}", between),
            (" async { return a }", between),
            (" throws IOException {\n}", between),
            (" throws IOException\n{\n}", between),
            (" List<int> {\n}", between),
        ] {
            assert_eq!(diag(&format!("func f(a){rest}")).hint.as_deref(), Some(hint), "{rest}");
        }
        assert_eq!(diag("func f(a) print(a)").hint.as_deref(), Some("the body goes in braces, even for one statement: func … { ... }"));
        for code in [types, between].map(|h| h.split_once(": write ").unwrap().1.replace('…', "return 1")) {
            assert!(parse_str(&code).is_ok(), "{code}");
        }
    }

    #[test]
    fn a_hint_has_the_code_as_it_is_written() {
        // 2.4: a default of two spaces keeps them, and a key in '…' its quotes: "…" would fill in ${…}.
        let named = |args: &str| Some(format!("a named function has a {{ }} body: func f({args}) {{ return … }}, or write let f = ({args}) => …"));
        for (src, args) in [
            ("func f(a, sep = \"  \") => a + sep", "a, sep = \"  \""),
            ("func f(a /* the text */) => a", "a /* the text */"),
            ("func f() => 1", ""),
            ("func f(\n    a, // the text\n    b = 2 // how often\n) => a * b", "…"),
            ("func f(a = x => {\n    let y = 1\n    return y\n}) => a", "…"),
        ] {
            assert_eq!(diag(src).hint, named(args), "{src}");
        }
        for (src, hint) in [
            ("let d = {'${name}' => 'Ada'}", "a key and its value are written with :, as in {'${name}': …}"),
            ("let d = {'${name}' = 'Ada'}", "a key and its value are written with :, as in {'${name}': …}"),
            ("let d = {'${name}', 'b'}", "write each key with its value, as in {'${name}': 1}; V2 has no sets: use a list, as in ['${name}']"),
            ("let d = {r\"C:\\new\" = 1}", "a key and its value are written with :, as in {r\"C:\\new\": …}"),
            ("raise ValueError('use ${name}')", "V2 throws an error with throw error(\"ValueError\", 'use ${name}')"),
            ("throw new Error('use ${name}')", "V2 has no new: throw error(\"Error\", 'use ${name}'), or throw 'use ${name}' for a plain Error"),
            ("let e = new Error('use ${name}')", "V2 has no new: make an error with error(\"Error\", 'use ${name}')"),
        ] {
            assert_eq!(diag(src).hint.as_deref(), Some(hint), "{src}");
        }
    }

    #[test]
    fn a_word_that_v2_lacks_gets_what_v2_has() {
        // 2.4: Rust's mut, `++i`, the loops of Go, C and Lua, and an `else` after a loop.
        let loops = "V2's loops have no else: set a variable in the loop, and test it after";
        let counts = "V2 counts with for i in 0..10 { … }, and goes over a list with for x in xs { … }";
        let elif = "V2 writes elif: } elif x > 0 { ... }";
        for (src, hint) in [
            ("let mut count = 0", "V2 has no mut: a let can change, so write let count = …"),
            ("let i = 0\n++i", "V2 has no ++: write x += 1"),
            ("print(++i)", "V2 has no ++: write x += 1"),
            ("i++", "V2 has no ++: write x += 1"),
            ("for x in xs {\n} else {\n}", loops),
            ("while x {\n}\nelse {\n}", loops),
            ("for x in xs {\n    if x {\n    }\n} else {\n}", loops),
            ("if x {\n} else {\n} else {\n}", "an if has one else, at its end: for more cases, put elif x { ... } before it"),
            ("func f() {\n} else {\n}", "else goes right after an if's }: if x { ... } else { ... }"),
            ("if x {\n}\nprint(1)\nelse {\n}", "else goes right after an if's }: if x { ... } else { ... }"),
            ("for i, x := range xs {\n}", counts),
            ("for i = 1, 3 do", counts),
            ("for (int i = 0; i < 3; i++) {\n}", counts),
            ("for in xs {\n}", "for x in xs { … }"),
            ("for in in xs {\n}", "in is one of V2's own words: pick another name, as in in_"),
            ("x := 1", "V2 declares a name with let x = …, and assigns to it with x = …"),
            ("if x {\n}\nelsif x > 1 {\n}", elif),
            ("if x {\n}\nelseif (x > 1) {\n}", elif),
        ] {
            assert_eq!(diag(src).hint.as_deref(), Some(hint), "{src}");
        }
        assert_eq!(diag("print(a + + b)").hint, None);
    }

    #[test]
    fn raise_and_throw_new_keep_the_error() {
        // 2.4: only a name with a capital that the file doesn't declare is an error's type.
        for (src, hint) in [
            ("try {\n} catch e {\n    raise e\n}", "V2 throws an error with throw e"),
            ("raise err.cause", "V2 throws an error with throw err.cause"),
            ("raise \"bad\"", "V2 throws an error with throw \"bad\""),
            ("raise error(\"ValueError\", \"bad port\")", "V2 throws an error with throw error(\"ValueError\", \"bad port\")"),
            ("raise error(\"ValueError\",\n    \"bad port\")", "V2 throws an error with throw …"),
            ("let Bad = error(\"Bad\", \"x\")\nraise Bad", "V2 throws an error with throw Bad"),
            ("raise ValueError", "V2 throws an error with throw error(\"ValueError\", \"text\")"),
            ("raise ValueError()", "V2 throws an error with throw error(\"ValueError\", \"text\")"),
            ("raise ValueError(reason)", "V2 throws an error with throw error(\"ValueError\", …)"),
            ("raise ValueError(\"no \" + name)", "V2 throws an error with throw error(\"ValueError\", …)"),
            ("raise ValueError(\"no ${name}\")", "V2 throws an error with throw error(\"ValueError\", \"no ${name}\")"),
            ("raise errors.NotFound(\"gone\")", "V2 throws an error with throw error(\"NotFound\", \"gone\")"),
            ("raise ArgumentError.new(\"bad\")", "V2 throws an error with throw error(\"ArgumentError\", \"bad\")"),
            ("throw new error(\"ValueError\", \"x\")", "V2 has no new: throw error(\"ValueError\", \"x\")"),
            ("throw new TypeError(\"x\")", "V2 has no new: throw error(\"TypeError\", \"x\"), or throw \"x\" for a plain Error"),
            ("throw new Error(\"x\", { cause: e })", "V2 has no new: throw error(\"Error\", \"x\"), or throw \"x\" for a plain Error"),
            ("throw new Error(reason)", "V2 has no new: throw error(\"Error\", …), or throw … for a plain Error"),
            ("let e = new Error(\"x\")", "V2 has no new: make an error with error(\"Error\", \"x\")"),
        ] {
            assert_eq!(diag(src).hint.as_deref(), Some(hint), "{src}");
        }
    }

    #[test]
    fn raise_keeps_all_of_its_statement() {
        // 2.4: the value to its end, and Ruby's condition.
        let throws = "V2 throws an error with throw ";
        for (src, value) in [
            ("raise \"no \" + name", "\"no \" + name"),
            ("let errs = [\"a\"]\nraise errs[0]", "errs[0]"),
            ("raise x.y(1)[0]", "x.y(1)[0]"),
            ("raise e ?? f", "e ?? f"),
            ("raise n > 1 ? \"a\" : \"b\" // why", "n > 1 ? \"a\" : \"b\""),
            ("raise e from err", "e"),
            ("func f() { raise str(x) + \" is bad\" }", "str(x) + \" is bad\""),
            // More than it can keep.
            ("raise \"bad \" +\n    \"port\"", "…"),
            ("raise \"bad\" unless x", "…"),
            ("raise \"bad\", 3", "…"),
            // The file's own names.
            ("try {\n} catch E {\n    raise E\n}", "E"),
            ("try {\n} catch (E) {\n    raise E.cause\n}", "E.cause"),
            ("func fail(Err) { raise Err }", "Err"),
            ("func fail(a, Err = null) { raise Err }", "Err"),
            ("func fail(...Errs) { raise Errs }", "Errs"),
            ("let fail = Err => { raise Err }", "Err"),
            ("let fail = (a, Err) => { raise Err }", "Err"),
            ("for Err in errs { raise Err }", "Err"),
            ("for i, Err in errs { raise Err }", "Err"),
            // Named elsewhere, but not declared; imported, where V2 can't throw what the class makes.
            ("print(NotFound, [NotFound], f({a: NotFound}))\nraise NotFound(\"x\")", "error(\"NotFound\", \"x\")"),
            ("import { NotFound } from py.errs\nraise NotFound(\"x\")", "error(\"NotFound\", \"x\")"),
        ] {
            assert_eq!(diag(src).hint, Some(format!("{throws}{value}")), "{src}");
        }
        for (src, hint) in [
            ("raise \"bad\" if x < 0", "V2 writes the condition first: if x < 0 { throw \"bad\" }"),
            ("func f(x) { raise ValueError(\"bad\") if x < 0 }", "V2 writes the condition first: if x < 0 { throw error(\"ValueError\", \"bad\") }"),
            ("raise A(\"a\") if x else B(\"b\")", "V2 writes the condition first: if … { throw error(\"A\", \"a\") }"),
            ("raise new ValueError(\"bad\")", "V2 has no new: throw error(\"ValueError\", \"bad\"), or throw \"bad\" for a plain Error"),
            ("raise new thing(\"bad\")", "V2 has no new: throw thing(\"bad\")"),
            ("throw new thing(\"bad\").with(1)", "V2 has no new: throw thing(\"bad\").with(1)"),
        ] {
            assert_eq!(diag(src).hint.as_deref(), Some(hint), "{src}");
        }
    }

    #[test]
    fn a_catch_with_a_type_gets_code_that_lets_the_others_go_on() {
        // 2.4, DOCS 3.9: testing e.type alone would swallow a typo's KeyError.
        let hint = |src: &str| diag(&format!("try {{\n}} catch {src} {{\n}}")).hint.unwrap();
        let every = "V2 catches every error: catch e { … }";
        for src in ["Error", "(Error)", "Error e", "(Error e)", "Error as e", "Exception as e", "(Throwable t)", "(e: Error)", "(e: unknown)", "e: any", "BaseException as e"] {
            assert_eq!(hint(src), every, "{src}");
        }
        for (src, kind) in [("ValueError", "ValueError"), ("(ValueError e)", "ValueError"), ("(e: ValueError)", "ValueError"), ("IOError as e", "IOError")] {
            let code = format!("catch e {{ if e.type == \"{kind}\" {{ … }} else {{ throw e }} }}");
            assert_eq!(hint(src), format!("V2 catches every error: {code}"), "{src}");
            assert!(parse_str(&format!("try {{ }} {}", code.replace('…', "print(1)"))).is_ok(), "{code}");
        }
        // Types that aren't V2's (an error of Python's is a ForeignError), several, a condition, and Python's colon,
        // with the body's first word on the next line.
        let several = "V2 catches every error: catch e { … }, then test e.type, or e.foreign_type for an error of another language";
        for src in ["FileNotFoundError as e", "(IOException e)", "e: MyError", "(ValueError, KeyError)", "ValueError, KeyError", "(A, B)", "(e: ValueError | KeyError)", "e: ValueError, KeyError", "(IOError | ValueError e)", "(IOException | SQLException e)", "A | B", "e if e.lang == null", "e when e.type == \"A\"", "err as e"] {
            assert_eq!(hint(src), several, "{src}");
        }
        assert_eq!(diag("try {\n} catch e:\n    print(1)\n").hint.as_deref(), Some(several));
        assert!(parse_str("try { } catch Exception { }").is_ok(), "not one of V2's own types");
    }

    #[test]
    fn a_try_has_one_catch_and_no_else() {
        // 4.1: a built-in error type isn't the error's name, which would catch every error.
        let docs = include_str!("../../DOCS.md");
        let part = |from: &str, to: &str| docs.split_once(from).unwrap().1.split_once(to).unwrap().0;
        let types: Vec<&str> = (part("Built-in error types:", "plus the language").to_string() + part("### Language errors", "\n###"))
            .leak()
            .split('`')
            .filter(|w| w.ends_with("Error") && w.chars().all(char::is_alphabetic))
            .collect();
        assert!(types.len() > 15 && types.contains(&"ValueError") && types.contains(&"ForeignError"), "{types:?}");
        for t in types {
            for src in [format!("try {{\n}} catch {t} {{\n}}"), format!("try {{\n}} catch ({t} e) {{\n}}")] {
                let d = diag(&src);
                assert_eq!(d.message, format!("expected a name for the error, found the error type `{t}`"), "{src}");
                let rest = if t == "Error" { "…".to_string() } else { format!("if e.type == \"{t}\" {{ … }} else {{ throw e }}") };
                assert_eq!(d.hint, Some(format!("V2 catches every error: catch e {{ {rest} }}")), "{src}");
                assert_eq!(&src[d.span.lo as usize..d.span.hi as usize], t, "{src}");
            }
        }
        for src in ["try { } catch err { }", "try { } catch MyError { }", "let ValueError = 1", "try { } catch { }"] {
            assert!(parse_str(src).is_ok(), "{src}");
        }
        let one = "a try has one catch, for every error: catch e { … }, then test e.type";
        let several = "V2 catches every error: catch e { … }, then test e.type, or e.foreign_type for an error of another language";
        let no_else = "V2's try has no else: put that code at the end of the try's body";
        for (src, message, hint) in [
            ("try {\n} catch a {\n} catch b {\n}", "expected end of line, found keyword `catch`", Some(one)),
            ("try {\n}\ncatch a {\n}\ncatch b {\n}", "expected an expression, found keyword `catch`", Some(one)),
            ("try {\n} catch (a, b) {\n}", "expected `)`, found `,`", Some(several)),
            ("try {\n} catch e if e.lang == null {\n}", "expected `{`, found keyword `if`", Some(several)),
            ("try {\n} finally {\n} catch e {\n}", "expected end of line, found keyword `catch`", Some("the catch goes before the finally: try { ... } catch e { ... } finally { ... }")),
            ("try {\n} catch e {\n    throw\n}", "expected an expression, found end of line", Some("throw needs an error: throw e passes a caught one on, throw error(\"ValueError\", \"text\") makes a new one")),
            ("if x {\n} catch e {\n}", "expected end of line, found keyword `catch`", None),
            ("try {\n} catch e {\n} else {\n}", "expected end of line, found keyword `else`", Some(no_else)),
            ("try {\n} catch e {\n}\nelse {\n}", "expected an expression, found keyword `else`", Some(no_else)),
            ("try {\n} finally {\n} else {\n}", "expected end of line, found keyword `else`", Some(no_else)),
        ] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.hint.as_deref()), (message, hint), "{src}");
        }
    }

    #[test]
    fn named_argument_spreads_and_dict_merges_get_v2s_ways() {
        // 2.4 habits, 4.5, round 17: Python's f(**opts), JavaScript's {...a} and Python's {**a}.
        let hint = |src: &str| diag(src).hint.unwrap_or_else(|| panic!("no hint for {src:?}"));
        assert_eq!(hint("print(dumps(d, **opts))"), KWARGS_HINT);
        assert_eq!(hint("f(**opts)"), KWARGS_HINT);
        // Only a call's `(`: after a name, `)`, `]` or a string.
        for src in ["obj.run(1, **opts)", "fs[0](**opts)", "make()(**opts)", "\"x\"(**opts)", "f(g(1), **opts)"] {
            assert_eq!(hint(src), KWARGS_HINT, "{src}");
        }
        // A parameter list's `(` gets the parameter's way; a grouping's, none.
        for src in ["func f(a, **kw) {\n}", "func f(**kw) {\n}", "let g = (**kw) => 1", "let g = (a, **kw) => { return a }", "func f(a = g(1), **kw) {\n}"] {
            assert_eq!(hint(src), KWARGS_PARAM_HINT, "{src}");
        }
        for src in ["let y = (**x)", "if (**x) {\n}", "print((**x))", "let y = 2 * (**x)"] {
            assert_eq!(diag(src).hint, None, "{src}");
        }
        for src in ["let c = {...a, ...b}", "let c = {**a, **b}", "let c = {x: 1, ...a}"] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.hint.as_deref()), ("dict keys are names, strings or [expr]", Some(MERGE_HINT)), "{src}");
        }
        // A `**` that isn't an argument gets none.
        assert_eq!(diag("let r = [**o]").hint, None);
        // A format left after the expression (3.5): the hint fits the format, and passes the
        // expression in.
        let d = diag("print(\"${d.rate:%}\")");
        assert_eq!((d.message.as_str(), d.hint.as_deref()), (ONLY_FIXED, Some("format it in a block, as in @py(x: d.rate) { f\"{x:%}\" }")));
        assert_eq!(hint("print(\"${n:,}\")"), "format it in a block, as in @py(n) { f\"{n:,}\" }");
        assert_eq!(hint("print(\"${name:>8}\")"), super::super::lexer::PAD_HINT);
    }

    #[test]
    fn review_0_5_regressions() {
        // A block in operand position is a SyntaxError at the `@`, never a panic.
        for src in [
            "let x = 1 + @py { 2 }",
            "let x = -@py { 2 }",
            "let x = !@py { 2 }",
            "let y = x == @py { 2 }",
            "print(2 ** @py { 1 })",
            "let x = a ?? @py { 1 }",
            "let s = \"${1 + @py { 1 }}\"",
            "func f(a = 1 + @py { 1 }) { }",
            "for x in @py ```\n[1]\n```\n{\n}",
        ] {
            let d = diag(src);
            assert_eq!(d.message, "a block value must be in parentheses here", "{src}");
            assert_eq!(&src[d.span.lo as usize..d.span.lo as usize + 3], "@py", "{src}");
        }
        assert!(parse_str("let x = (@py { 2 }) + 1\nlet y = c ? 1 : @py { 2 }").is_ok());

        // A line that starts with any binary-only operator gets the 3.3 hint; mid-line, none.
        for src in ["print(1)\n?? 2", "print(1)\n!= 2", "let a = 2\n** 3", "let a = 2\n    >= 3", "let a = 2\n? 3 : 4", "let a = [1]\nin a", "x\n+ 2"] {
            assert_eq!(diag(src).hint.as_deref(), Some("end the previous line with the operator"), "{src}");
        }
        for src in ["let y = *", "let x = 1 + * 2", "f(a, == b)", "let x = (* 2)"] {
            assert_eq!(diag(src).hint, None, "{src}");
        }

        // A ternary may start a for range: `(c ? 0 : 1)..10`.
        let prog = parse_str("for i in c ? 0 : 1..10 { }").unwrap();
        let StmtKind::For { iter: ForIter::Range(a, _), .. } = &prog[0].kind else { panic!("range loop") };
        assert_eq!(show(a), "(? c 0 1)");
        assert_eq!(err("let r = c ? 0 : 1..3"), "a..b is only allowed in a for head; use range(a, b)");

        // A body `{` must be on its header's line, inside brackets too.
        for src in ["print((x) =>\n{\n    return x\n})", "let xs = [() =>\n{ }]", "let d = {f: x =>\n{ }}"] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.hint.as_deref()), ("expected {", Some("put { at the end of the => line")), "{src}");
        }
        assert!(parse_str("print((x) => {\n    return x\n})").is_ok());
        assert!(parse_str("if \"a\" == \"\"\"\n    a\n    \"\"\" { }").is_ok(), "a multi-line token ends on the brace's line");

        // A compiled function exported twice (15.2); compiled blocks export names only (4.4, 4.5).
        assert_eq!(err("@c fast {\n    int f(int a) { return a; }\n    @export { f, f }\n}"), "'f' is exported twice");
        assert!(parse_str("@c fast {\n    @export { f, g }\n}").is_ok());
        for p in ["\"\"", "\"int g(int a)\"", "\"std::string greet(const std::string& name)\""] {
            assert_eq!(err(&format!("@cpp fast {{\n    @export {{ {p} }}\n}}")), "compiled blocks export functions by name", "{p}");
        }

        // Duplicate extern functions point at the name, with a note at the first.
        let d = diag("extern \"m\" {\n    double cos(double x);\n    double cos(double y);\n}");
        assert_eq!((d.span.line, d.span.col, d.notes[0].1.line, d.notes[0].1.col), (3, 12, 2, 12));
    }

    #[test]
    fn rereview_0_5_regressions() {
        // A body `{` after a name ending in a multi-byte char.
        for src in ["let café = true\nif café {\n    print(1)\n}", "if é {\n}", "while 日本 { }", "for x in é { }", "if a { } elif 𝔸 { }"] {
            assert!(parse_str(src).is_ok(), "{src}");
        }
        assert_eq!(err("print((é) =>\n{ })"), "expected {");
        // `not in` starting a line is a leading operator; elsewhere `not` gets its own message.
        let d = diag("let a = 1\nnot in xs");
        assert_eq!((d.message.as_str(), d.hint.as_deref()), ("expected an expression, found keyword `not`", Some("end the previous line with the operator")));
        assert_eq!(diag("let x = not in xs").hint, None);
        assert_eq!(err("let x = not y"), "not is only used in 'not in'; negate with !x");
        // A header continued by a leading operator on the next line.
        for (src, found) in [("if a\n    && b {\n}", "`&&`"), ("while a\n    || b {\n}", "`||`"), ("for x in xs\n    + ys {\n}", "`+`"), ("if a { } elif b\n    not in c {\n}", "keyword `not`")] {
            let d = diag(src);
            assert_eq!(d.message, format!("expected {{, found {found} on the next line"), "{src}");
            assert_eq!(d.hint.as_deref(), Some("end the previous line with the operator"), "{src}");
            assert_eq!(d.span.line, 2, "{src}");
        }
        // An unfinished `${…}` is reported at its `}`.
        let src = "let a = 1\nprint(\"total: ${a +}\")";
        let d = diag(src);
        assert_eq!((d.message.as_str(), d.span.line, d.span.col), ("expected an expression, found `}`", 2, 20));
        assert_eq!(err("print(\"x ${a ? 1} y\")"), "expected `:`, found `}`");
        assert!(parse_str("print(\"${ {a: 1} }\", \"${() => { }}\")").is_ok());
        // Quoted export names stay in py, js and ts blocks (4.4).
        assert!(parse_str("@js words {\n    @export { \"default\" }\n}").is_ok());
        // The whole-module form stays at V2 level (4.1).
        assert!(parse_str("import py.numpy as np\nimport js.\"date-fns\" as dfns").is_ok());
    }

    #[test]
    fn one_import() {
        // ROADMAP 11.8: V2 code imports blocks' and packages' names with `import`, into the tree
        // `@import` made: its items, its selector as written, and a span over the statement.
        let shape = |src: &str| -> (String, String, String) {
            let prog = parse_str(src).unwrap_or_else(|e| panic!("{src}: {e}"));
            let StmtKind::EngineImport(i) = &prog[0].kind else { panic!("{src}: not an import from a block or package") };
            let items = match &i.items {
                ImportItems::Names(list) => {
                    list.iter().map(|it| format!("{}{}", it.name, it.alias.as_ref().map(|a| format!(" as {}", a.text)).unwrap_or_default())).collect::<Vec<_>>().join(", ")
                }
                ImportItems::Module(alias) => format!("module as {}", alias.text),
            };
            let selector = match &i.selector {
                Selector::Union { tag } => format!("@{}", tag.text),
                Selector::Exact { tag, label } => format!("@{}.{}", tag.text, label.text),
                Selector::Label { label } => format!("label {}", label.text),
                Selector::Module { lang, path } => format!("{}.{}", lang.text, path.iter().map(|p| &*p.text).collect::<Vec<_>>().join("|")),
                Selector::V2 { .. } => "v2".into(),
            };
            (items, selector, src[i.span.lo as usize..i.span.hi as usize].to_string())
        };
        let s = |a: &str, b: &str, c: &str| (a.to_string(), b.to_string(), c.to_string());
        for (src, want) in [
            ("import { mean, \"odd-name\" as odd } from py.statistics", s("mean, odd-name as odd", "py.statistics", "import { mean, \"odd-name\" as odd } from py.statistics")),
            ("import { f } from stats // a label", s("f", "label stats", "import { f } from stats")),
            ("import { f as g } from @py", s("f as g", "@py", "import { f as g } from @py")),
            ("import { f, } from @py.stats", s("f", "@py.stats", "import { f, } from @py.stats")),
            ("import {\n    a,\n    b as c\n} from js.\"date-fns\"", s("a, b as c", "js.date-fns", "import {\n    a,\n    b as c\n} from js.\"date-fns\"")),
            ("import { join } from py.os.path", s("join", "py.os|path", "import { join } from py.os.path")),
            ("import py.numpy as np", s("module as np", "py.numpy", "import py.numpy as np")),
            ("import js.\"@scope/pkg\" as pkg; print(1)", s("module as pkg", "js.@scope/pkg", "import js.\"@scope/pkg\" as pkg")),
            // One name needs no braces (4.1), and a V2 keyword no quotes: it has a name after `as`.
            ("import mean from py.statistics", s("mean", "py.statistics", "import mean from py.statistics")),
            ("import mean as avg from @py.stats // a label", s("mean as avg", "@py.stats", "import mean as avg from @py.stats")),
            ("import f from stats; import g from stats", s("f", "label stats", "import f from stats")),
            ("import default as dayjs from js.dayjs", s("default as dayjs", "js.dayjs", "import default as dayjs from js.dayjs")),
            ("import \"$x\" as dx from js.\"x-y\"", s("$x as dx", "js.x-y", "import \"$x\" as dx from js.\"x-y\"")),
            ("import from as start from stats", s("from as start", "label stats", "import from as start from stats")),
            ("import { in as within, from as start, \"not\" as no } from @js", s("in as within, from as start, not as no", "@js", "import { in as within, from as start, \"not\" as no } from @js")),
            // `extern` too, which starts a statement of its own.
            ("import extern as e from stats", s("extern as e", "label stats", "import extern as e from stats")),
            ("import { a, extern as e } from stats", s("a, extern as e", "label stats", "import { a, extern as e } from stats")),
        ] {
            assert_eq!(shape(src), want, "{src}");
        }
        let after = "expected `from` after the import name, found `,`";
        let whole = "only a package selector (py.name, js.name) can be imported as a whole module";
        for (src, message, hint) in [
            ("import a, b from m", after, Some("several names go in braces: import { a, b } from …")),
            ("import a, b as c from m // both", after, Some("several names go in braces: import { a, b } from …")),
            ("import React, * as All from js.react", after, Some("several names go in braces: import { a, b } from …")),
            ("import React, { useState } from \"react\"", after, Some("several names go in braces, a default export too: import { default as a, b } from js.m")),
            ("import a() from m", "expected `from` after the import name, found `(`", None),
            ("import a as from m", "expected a name after `as`, found keyword `from`", Some("from is one of V2's own words: pick another name, as in from_")),
            ("import in from m", "the V2 keyword 'in' needs an alias: in as NAME", None),
            ("import from from m", "the V2 keyword 'from' needs an alias: from as NAME", None),
            ("import \"$x\" from m", "quoted name '$x' needs an alias: \"$x\" as NAME", None),
            ("import 5 from m", "expected a name to import, found number `5`", None),
            ("import a from", "expected a selector (@py, a block label, or py.module), found end of file", None),
            ("import a from m as b", "expected end of line, found keyword `as`", Some("a new name comes right after the old one: import a as b from …")),
            ("import { \"$a\" as c } from m as b", "expected end of line, found keyword `as`", None),
            // A `from` on the next line belongs to another statement.
            ("import a as b\nimport c from m", whole, Some("a Python module is imported with import py.a as b; another .v2 file with import \"./util.v2\" as util")),
            ("import a, b", whole, Some("a Python module is imported with import py.a as a; another .v2 file with import \"./util.v2\" as util")),
            // A misspelled or missing `from`.
            ("import a form m", "expected `from` after the import name, found name `form`", None),
            ("import a as b form m", "expected `from` after the import name, found name `form`", None),
            ("import a in m", "expected `from` after the import name, found keyword `in`", None),
            ("import a py.m", "expected `from` after the import name, found name `py`", None),
            // A name with a dot is a package, whatever comes later.
            ("import py.math as from", "expected a name after `as`, found keyword `from`", Some("from is one of V2's own words: pick another name, as in from_")),
            ("import js.lodash from \"lodash\"", "expected `as NAME` after the package selector", Some("import js.lodash as lodash")),
            ("import os.path from py", "expected `as NAME` after the package selector", Some("a Python module is imported with import py.os.path as path; another .v2 file with import \"./util.v2\" as util")),
            ("import a as $b from m", "unexpected character '$'", Some("after as goes a plain name, without $: as b")),
            // Another .v2 file: its own name is the module's, any other is one from it.
            ("import util from \"./util.v2\"", "a block label can't be a string", Some("another .v2 file is imported whole: import \"./util.v2\" as util")),
            ("import go from \"./util.v2\"", "a block label can't be a string", Some("another .v2 file is imported whole: import \"./util.v2\" as util, then util.go(…)")),
        ] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.hint.as_deref()), (message, hint), "{src}");
        }
        // In a list no line break ends the statement: the body's `}` does.
        assert!(parse_str("let fs = [\n    () => { import \"./a.v2\" as a },\n    () => { import f from stats },\n    () => { import { g } from stats },\n]").is_ok());
        // A path is still a V2 module, and a block's own `@import` stays.
        assert!(matches!(&parse_str("import \"./util.v2\" as util").unwrap()[0].kind, StmtKind::Import { alias, .. } if &*alias.text == "util"));
        let prog = parse_str("@py stats {\n    @import { log } from v2\n    @export { f }\n}\nimport { f } from stats").unwrap();
        let StmtKind::Block(b) = &prog[0].kind else { panic!("a block") };
        assert_eq!(b.directives.imports.len(), 1);
        // `@import` in V2 code names the new spelling, with the statement rewritten when it is on
        // one line.
        let old = "in V2 code, @import is written import now";
        for (src, hint) in [
            ("@import { mean } from py.statistics", Some("import { mean } from py.statistics")),
            ("let x = 1\n  @import { a, b as c } from @py.stats // the stats\n", Some("import { a, b as c } from @py.stats")),
            ("@import py.numpy as np; print(np)", Some("import py.numpy as np")),
            ("@import js.\"date-fns\" as dfns", Some("import js.\"date-fns\" as dfns")),
            ("@import {\n    a\n} from stats", None),
            ("@import", None),
        ] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.hint.as_deref()), (old, hint), "{src}");
            assert_eq!(&src[d.span.lo as usize..d.span.hi as usize], "@import", "{src}");
        }
        // The lexer reads a selector after `import` as after `@import`.
        assert_eq!(err("import @py.stats as s"), "only a package selector (py.name, js.name) can be imported as a whole module");
        assert_eq!(err("import { a } from 5"), "expected a selector (@py, a block label, or py.module), found number `5`");
        assert_eq!(err("import"), "expected a path string after import, found end of file");
    }

    #[test]
    fn short_functions() {
        // ROADMAP 11.1: the forms, each the tree anonymous `func(…)` made before.
        assert_eq!(show(&expr_of("x => x * 2")), "(=> [x] (Mul x 2))");
        assert_eq!(show(&expr_of("(x) => x * 2")), "(=> [x] (Mul x 2))");
        assert_eq!(show(&expr_of("(a, b = 2, ...rest) => a")), "(=> [a b=2 ...rest] a)");
        assert_eq!(show(&expr_of("(...xs) => xs")), "(=> [...xs] xs)");
        assert_eq!(show(&expr_of("() => 1")), "(=> [] 1)");
        assert_eq!(show(&expr_of("(x) => {\n    return x\n}")), "(=> [x] {stmts 1})");
        assert_eq!(show(&expr_of("x => { let y = x; return y }")), "(=> [x] {stmts 2})");
        assert_eq!(show(&expr_of("() => {}")), "(=> [] {stmts 0})");
        let e = expr_of("  (a) => a");
        assert_eq!((e.span.col, e.span.hi), (3, 10), "the span starts at the `(`");
        // The body goes as far as an expression goes; a comma or a closing bracket ends it.
        assert_eq!(show(&expr_of("x => a ? x : b ?? c")), "(=> [x] (? a x (?? b c)))");
        let ExprKind::Call { args, .. } = expr_of("f(x => x * 2, y)").kind else { panic!("a call") };
        let shown: Vec<String> = args.iter().map(|a| match a {
            Arg::Pos(e) => show(e),
            _ => "other".into(),
        }).collect();
        assert_eq!(shown, ["(=> [x] (Mul x 2))", "y"]);
        assert_eq!(show(&expr_of("[x => x, () => 1]")), "[(=> [x] x), (=> [] 1)]");
        assert_eq!(show(&expr_of("x => y => x + y")), "(=> [x] (=> [y] (Add x y)))");
        assert_eq!(show(&expr_of("(x => x)(1)")), "(=> [x] x)(1)");
        assert_eq!(show(&expr_of("(f = x => x, y = (1)) => f(y)")), "(=> [f=(=> [x] x) y=1] f(1))");
        assert!(parse_str("let f = x =>\n    x * 2").is_ok(), "`=>` continues its line");
        // `(…)` holds parameters only when `=>` follows its `)`; otherwise it groups.
        assert_eq!(show(&expr_of("(a) * 2")), "(Mul a 2)");
        assert_eq!(show(&expr_of("(a + b) * 2")), "(Mul (Add a b) 2)");
        assert_eq!(show(&expr_of("(a)(b)")), "a(1)");
        assert_eq!(err("let p = (a, b)"), "expected `)`, found `,`");
        assert_eq!(err("let f = (a, 1) => a"), "expected a parameter name, found number `1`");
        assert_eq!(err("let f = (a, a) => a"), "duplicate parameter 'a'");
        // `=> {` always starts a body; one that starts with a dict entry is an error.
        let dict = "a dict after => needs parentheses: => ({a: 1})";
        for src in ["let f = x => {a: 1}", "let f = x => {\"k\": 1}", "let f = () => {\n    a: 1,\n}", "let f = x => {if: 1}", "print(x => {a: x})"] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.hint.as_deref()), ("a `{` after `=>` starts a function body, not a dict", Some(dict)), "{src}");
        }
        assert_eq!(show(&expr_of("x => ({a: x})")), "(=> [x] {1})");
        assert_eq!(show(&expr_of("x => { a }")), "(=> [x] {stmts 1})");
        // An anonymous `func(…)` is an error that names the new form; a named `func` stays.
        for src in ["let f = func(x) => x * 2", "print(func() {\n})", "func(x) => x", "let f = func (x) => x"] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.hint.as_deref()), ("an anonymous function is written (x) => ... now", Some("with statements: (x) => { ... }")), "{src}");
        }
        assert_eq!(err("let f = func g() {}"), "expected `(`, found name `g`");
        assert!(parse_str("func f(x) {\n    return x\n}").is_ok());
        let d = diag("func f(x, y) => x * 2");
        assert_eq!(d.hint.as_deref(), Some("a named function has a { } body: func f(x, y) { return … }, or write let f = (x, y) => …"));
    }

    #[test]
    fn optional_parentheses() {
        // ROADMAP 11.2: a statement's head may be wrapped in parentheses, the same tree either way.
        let head = |src: &str| match parse_str(src).unwrap_or_else(|e| panic!("{src}: {e}")).remove(0).kind {
            StmtKind::For { first, second, iter, body } => {
                let iter = match iter {
                    ForIter::Range(a, b) => format!("{}..{}", show(&a), show(&b)),
                    ForIter::Value(v) => show(&v),
                };
                format!("{} {:?} {iter} {}", first.text, second.map(|s| s.text), body.stmts.len())
            }
            StmtKind::Try { catch, .. } => format!("{:?}", catch.map(|(n, b)| (n.map(|n| n.text), b.stmts.len()))),
            StmtKind::If { arms, .. } => show(&arms[0].0),
            StmtKind::While { cond, .. } => show(&cond),
            other => panic!("{src}: {other:?}"),
        };
        for (bare, wrapped) in [
            ("for x in xs { f(x) }", "for (x in xs) { f(x) }"),
            ("for i, x in xs { }", "for (i, x in xs) { }"),
            ("for k, v in {a: 1} { }", "for (k, v in {a: 1}) { }"),
            ("for i in 0..n { }", "for (i in 0..n) { }"),
            ("for i in a + 1..f(n) { }", "for (\n    i in a + 1..f(n)\n) { }"),
            ("try { } catch e { g(e) }", "try { } catch (e) { g(e) }"),
            ("try {\n}\ncatch e {\n}", "try {\n}\ncatch (e) {\n}"),
            ("if x > 0 { }", "if (x > 0) { }"),
            ("while x > 0 { }", "while (x > 0) { }"),
        ] {
            assert_eq!(head(bare), head(wrapped), "{wrapped}");
        }
        assert_eq!(head("for (i, x in xs) { }"), "i Some(\"x\") xs 0");
        assert_eq!(head("try { } catch e { g(e) }"), "Some((Some(\"e\"), 1))");
        assert_eq!(head("try { } catch { }"), "Some((None, 0))");
        assert!(parse_str("try { } catch e { } finally { }").is_ok());
        // The parentheses close after the iterable, not after the names.
        let names = "a for loop takes one name, or two (index or key, then item): for e in walk(d) { let root = e[0] … }, or loop in a @py block";
        let d = diag("for (a, b) in xs {\n}");
        assert_eq!((d.message.as_str(), d.hint.as_deref()), ("expected `in`, found `)`", Some(names)));
        assert_eq!(err("for (x) in xs { }"), "expected `in`, found `)`");
        assert_eq!(err("for (x in xs { }"), "`(` is never closed");
        let d = diag("for (let i = 0; i < 3; i++) {\n}");
        assert_eq!((d.message.as_str(), d.hint.as_deref()), ("expected a loop variable after `for`, found keyword `let`", Some("for x in xs { … }")));
        // A typed catch, with or without the parentheses.
        let any = "V2 catches every error: catch e { … }";
        for (src, message) in [
            ("try {\n} catch e: Error {\n}", "expected `{`, found `:`"),
            ("try {\n} catch Exception e {\n}", "expected `{`, found name `e`"),
            ("try {\n} catch Exception as e {\n}", "expected `{`, found keyword `as`"),
            ("try {\n} catch (e: Error) {\n}", "expected `)`, found `:`"),
            ("try {\n} catch (Exception as e) {\n}", "expected `)`, found keyword `as`"),
        ] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.hint.as_deref()), (message, Some(any)), "{src}");
        }
        assert_eq!(err("try { } catch (e { }"), "`(` is never closed");
    }

    #[test]
    fn a_lang_statement_holds_its_keys_and_values() {
        // 4.1, 17.2: `lang NAME { key: value, … }`, entries as a dict's: on one line or several,
        // a trailing comma, values any expression.
        let keys = |src: &str| match parse_str(src).unwrap().remove(0).kind {
            StmtKind::Lang { name, entries } => (name.text.to_string(), entries.iter().map(|(k, e)| format!("{}={}", k.text, show(e))).collect::<Vec<_>>()),
            other => panic!("not a lang statement: {other:?}"),
        };
        assert_eq!(keys("lang r { run: \"Rscript {file}\", ext: \"R\" }"), ("r".into(), vec!["run=\"Rscript {file}\"".into(), "ext=\"R\"".into()]));
        assert_eq!(keys("lang rb {\n    adapter: [\"ruby\", dir + \"/a.rb\"],\n    call_timeout: 5,\n}"), ("rb".into(), vec!["adapter=[\"ruby\", (Add dir \"/a.rb\")]".into(), "call_timeout=5".into()]));
        let nested = parse_str("if x {\n  lang sh { run: cmd }\n}").unwrap();
        let StmtKind::If { arms, .. } = &nested[0].kind else { panic!("an if") };
        assert!(matches!(arms[0].1.stmts[0].kind, StmtKind::Lang { .. }), "inside a body");
    }

    #[test]
    fn lang_is_a_name_anywhere_else() {
        // Only `lang NAME {` at a statement's start is the statement: `lang` stays a variable,
        // a parameter and a field (tests/engines/js/syntax_in_module.v2, `e.lang`).
        let src = "let lang = \"py\"\nlang = lang + \"3\"\nprint(lang)\nfunc f(lang) { return lang }\nlet d = {lang: 1}\nprint(d.lang, e.lang)\nlang(1)\nlang\n";
        let prog = parse_str(src).unwrap();
        assert!(prog.iter().all(|s| !matches!(s.kind, StmtKind::Lang { .. })), "{prog:?}");
        assert_eq!(show(&expr_of("lang.x")), "lang.x");
        assert_eq!(show(&expr_of("lang ?? x")), "(?? lang x)");
    }

    #[test]
    fn a_lang_statement_s_keys_are_checked() {
        // 17.2: run or adapter (one of them; build with run or alone), ext, startup_timeout,
        // call_timeout; each once.
        for (src, message, hint) in [
            ("lang r { comand: \"x\" }", "unknown key 'comand' in lang r", Some("lang takes run, build, adapter, ext, startup_timeout, call_timeout")),
            ("lang r { rnu: \"x {file}\" }", "unknown key 'rnu' in lang r", Some("did you mean 'run'?")),
            // define_engine's keys (before 11.6).
            ("lang r { kind: \"run\", command: [\"Rscript\", \"{file}\"] }", "unknown key 'kind' in lang r", Some("the command is the value of run: (a command with {file}) or adapter: (the command that starts an adapter), as in lang r { run: \"r {file}\" }")),
            ("lang r { command: \"Rscript {file}\" }", "unknown key 'command' in lang r", Some("the command is the value of run: (a command with {file}) or adapter: (the command that starts an adapter), as in lang r { run: \"r {file}\" }")),
            ("lang r { run: \"a {file}\", adapter: \"b\" }", "lang r takes run: or adapter:, not both", None),
            ("lang r { run: \"a {file}\", build: \"c {file} {out}\", adapter: \"b\" }", "lang r takes run: or adapter:, not both", None),
            ("lang r { build: \"c {file} {out}\", adapter: \"b\" }", "lang r takes build: with run: or alone, not with adapter: (an adapter runs the code itself)", None),
            ("lang r { ext: \"R\" }", "lang r needs run: (a command with {file}), build: (a command with {file} and {out}) or adapter: (the command that starts an adapter)", Some("lang r { run: \"r {file}\" }")),
            ("lang r {}", "lang r needs run: (a command with {file}), build: (a command with {file} and {out}) or adapter: (the command that starts an adapter)", Some("lang r { run: \"r {file}\" }")),
            ("lang r { run: \"a {file}\", run: \"b {file}\" }", "'run' is given twice in lang r", None),
            ("lang r { [k]: \"a {file}\" }", "a lang entry's key is one of run, build, adapter, ext, startup_timeout, call_timeout", None),
            ("lang r run: \"a\"", "expected { after lang r, found name `run`", Some("lang r { run: \"r {file}\" }")),
        ] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.hint.as_deref()), (message, hint), "{src}");
        }
        // A key's mistake points at the key.
        let d = diag("lang r {\n  run: \"a {file}\",\n  ext: \"R\",\n  adapter: \"b\"\n}");
        assert_eq!((d.span.line, d.span.col), (4, 3));
        let d = diag("lang r {\n  build: \"a {file} {out}\",\n  adapter: \"b\"\n}");
        assert_eq!((d.span.line, d.span.col), (3, 3));
        // build alone, and with run, parse.
        for src in ["lang r { build: \"c {file} -o {out}\" }", "lang r { run: \"r {file}\", build: \"c {file} -o {out}\" }"] {
            assert!(matches!(parse_str(src).unwrap()[0].kind, StmtKind::Lang { .. }), "{src}");
        }
        assert_eq!(err("lang r { run: \"x {file}\" ext: \"R\" }"), "expected `,` or `}`, found name `ext`");
    }

    #[test]
    fn chains_are_limited_to_10_000_links() {
        // Run on a big stack: dropping a 10,000-deep tree recurses.
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn(|| {
                let chain = |op: &str, n: usize| format!("let x = a{}", op.repeat(n));
                for op in [" + a", " && a", " ?? a", " * a", ".b", "()", "[0]"] {
                    assert!(parse_str(&chain(op, 10_000)).is_ok(), "{op}");
                    assert_eq!(err(&chain(op, 10_001)), "expression too long", "{op}");
                }
                // Links add up along one path, through parentheses and interpolations.
                assert_eq!(err(&format!("let x = a{}(a{})", " + a".repeat(5_000), " + a".repeat(5_001))), "expression too long");
                assert!(parse_str(&format!("let x = a{}\nlet y = a{}", " + a".repeat(10_000), " + a".repeat(10_000))).is_ok());
                // The height of a finished operand counts too: a group or a tighter chain sits
                // under the chain it starts.
                let mut nested = "a".to_string();
                for _ in 0..2 {
                    nested = format!("({nested}{})", " + a".repeat(4_999));
                }
                assert!(parse_str(&format!("let x = {nested}")).is_ok(), "two groups of 4,999 stay under 10,000");
                nested = format!("({nested}{})", " + a".repeat(4_999));
                assert_eq!(err(&format!("let x = {nested}")), "expression too long");
                assert_eq!(err(&format!("let x = (a{}).b{}", ".b".repeat(6_000), ".b".repeat(5_000))), "expression too long");
                assert_eq!(err(&format!("let x = a{} * a{}", ".b".repeat(6_000), " * a".repeat(5_000))), "expression too long");
                assert_eq!(err(&format!("let x = \"${{a{}}}\"{}", " + a".repeat(6_000), " + a".repeat(5_000))), "expression too long");
                assert_eq!(err(&format!("let f = () => {{ return a{} }}{}", " + a".repeat(6_000), ".b".repeat(5_000))), "expression too long");
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
