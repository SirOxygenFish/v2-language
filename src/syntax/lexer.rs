//! The lexer (INTERNALS ch. 3): normalized text in, one `Vec<Token>` out.
//!
//! Covers 3.1-3.9: tokens, keywords, operators, comments, where statements end, numbers, every
//! string form, the `@` sigil, embedded block heads and raw bodies, and `extern` bodies.

use std::rc::Rc;

use super::ast::{Arg, Expr, ExprKind};
use super::scan::{self, Dialect, Profile};
use super::span::{FileId, SourceMap, Span};
use super::token::{BraceKind, Delim, FPartTok, Kw, Op, RawBody, Tok, Token};
use super::Diag;

thread_local! {
    static NAMES: std::cell::RefCell<std::collections::HashSet<Rc<str>>> = std::cell::RefCell::default();
}

/// A name's text, one string for all its uses, so a dict's key and the `.name` that reads it are the
/// same one (`DictMap::find_near`).
pub fn intern(name: &str) -> Rc<str> {
    NAMES.with_borrow_mut(|names| {
        if let Some(n) = names.get(name) {
            return n.clone();
        }
        let n: Rc<str> = name.into();
        names.insert(n.clone());
        n
    })
}

/// What a `:` in an interpolation can start (3.5).
pub const ONLY_FIXED: &str = "the only format in ${…} is :.Nf, with N up to 99";
/// What to write for `${x:>5}` and other formats V2 doesn't have.
pub const PAD_HINT: &str = "pad with \" \" * n, as in let s = str(x), then \" \" * (5 - len(s)) + s for 5 wide";
/// Python's `f(**opts)`, and `...` given a dict in a call (4.3, 5.7).
pub const KWARGS_HINT: &str = "V2 has no ** for named arguments: write them by name, or call it in a block, as in @py(f, opts) { f(**opts) }";
/// Python's `{**a, **b}` and `a | b`, JavaScript's `{...a, ...b}`, and `a + b` of two dicts (4.5, 5.3).
pub const MERGE_HINT: &str = "copy and set keys: let c = a.copy(), then for k, v in b { c[k] = v }";
/// A `#` (or `＃`) where V2 code goes (3.2).
const COMMENT_HINT: &str = "comments start with //";

/// The hint for a format V2 doesn't have (`spec` is what follows the `:`, `expr` the expression
/// before it as written): a width or an alignment, with `.Nf` or nothing more, can be padded
/// (with `.Nf`, the text padded is `"${x:.Nf}"`);
/// `.Nf` with spaces around it is written without them; anything else (`.3e`, `,`, `%`, `+`) is
/// formatted in a block with the format as written, the expression passed in (3.5).
pub fn format_hint(spec: &str, expr: &str) -> String {
    let b = spec.as_bytes();
    let align = |c: Option<&u8>| matches!(c, Some(b'<' | b'>' | b'^' | b'='));
    // [[fill]align][0][width][.precision][f|d|s]; the fill is any one character.
    let fill = spec.chars().next().map_or(0, char::len_utf8);
    let mut i = if align(b.get(fill)) {
        fill + 1
    } else if align(b.first()) {
        1
    } else {
        0
    };
    let aligned = i > 0;
    let width_at = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let width = i > width_at;
    let mut places = "";
    if b.get(i) == Some(&b'.') && b.get(i + 1).is_some_and(u8::is_ascii_digit) {
        i += 1;
        let at = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        places = &spec[at..i];
    }
    let fixed_type = b.get(i) == Some(&b'f');
    if matches!(b.get(i), Some(b'f' | b'd' | b's')) {
        i += 1;
    }
    let expr = expr.trim();
    if (aligned || width) && i == b.len() {
        // `8.3f`: what is padded is the number with its places, as `:.Nf` writes it.
        if fixed_type && (1..=2).contains(&places.len()) {
            let x = if !expr.is_empty() && expr.chars().count() <= 40 && !expr.contains('\n') { expr } else { "x" };
            return PAD_HINT.replacen("str(x)", &format!("\"${{{x}:.{places}f}}\""), 1);
        }
        return PAD_HINT.into();
    }
    let trimmed = spec.trim();
    let fixed = trimmed.strip_prefix('.').and_then(|r| r.strip_suffix('f')).is_some_and(|d| (1..=2).contains(&d.len()) && d.bytes().all(|c| c.is_ascii_digit()));
    if fixed && trimmed != spec {
        return format!("write the format without spaces: ${{{expr}:{trimmed}}}");
    }
    // A name goes in as itself; another short expression as the block arg x.
    let (arg, x) = if is_plain_name(expr) {
        (expr.to_string(), expr)
    } else if !expr.is_empty() && expr.chars().count() <= 40 && !expr.contains('\n') {
        (format!("x: {expr}"), "x")
    } else {
        ("x".to_string(), "x")
    };
    format!("format it in a block, as in @py({arg}) {{ f\"{{{x}:{spec}}}\" }}")
}

/// For a name that isn't a V2 name (`$x`, JavaScript's) at the start of `rest`, in an `import`
/// (V2's) or a block's `@import`: the quoted form with a name after `as` (DOCS
/// 6.2): the one written, else the name without its `$`, else `other`. V2 code (`v2`) binds a quoted name only with a V2 name after
/// `as`; a block's own import needs the alias in Python, which binds an imported name only as a
/// Python name (12.2), so there the name without its `$` must be a Python name too. After `as`
/// goes the importer's own name, a plain one.
pub fn quote_import_hint(rest: &str, after_as: bool, v2: bool) -> String {
    let word = |s: &str| -> String { s.chars().take_while(|c| *c == '$' || is_ident_continue(*c)).collect() };
    let name = word(rest);
    // In a block the alias must suit every adapter (the block's language isn't known here): not a
    // Python keyword or dunder, nor a word js.js refuses (`$this`, `$delete`: INTERNALS 12.2).
    const JS_REFUSED: &[&str] = &[
        "break", "case", "catch", "class", "const", "continue", "debugger", "default", "delete", "do", "else", "enum", "export", "extends", "false", "finally", "for",
        "function", "if", "import", "in", "instanceof", "new", "null", "return", "super", "switch", "this", "throw", "true", "try", "typeof", "var", "void", "while",
        "with", "yield", "let", "static", "implements", "interface", "package", "private", "protected", "public", "await", "undefined", "NaN", "Infinity", "globalThis",
        "__proto__",
    ];
    let suits_blocks = |b: &str| !(crate::engines::imports::PY_KEYWORDS.contains(&b) || JS_REFUSED.contains(&b) || (b.starts_with("__") && b.ends_with("__")));
    let bare = Some(name.replace('$', "")).filter(|b| is_plain_name(b) && (v2 || suits_blocks(b)));
    if after_as {
        return format!("after as goes a plain name, without $: as {}", bare.as_deref().unwrap_or("other"));
    }
    let after = rest[name.len()..].trim_start_matches([' ', '\t']);
    let written = after.strip_prefix("as").filter(|r| r.starts_with([' ', '\t'])).map(|r| word(r.trim_start_matches([' ', '\t'])));
    let alias = written.filter(|a| is_plain_name(a)).or(bare).unwrap_or_else(|| "other".into());
    format!("write a name that isn't a V2 name in quotes, with a {} name after as: {name:?} as {alias}", if v2 { "V2" } else { "plain" })
}

/// Past this many nested `${…}`, lexing stops with `nested too deeply` (4.1).
const MAX_INTERP_DEPTH: u32 = 256;

/// What an open bracket on the stack is (3.3).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Open {
    Paren,
    Bracket,
    Dict,
    Body,
    Interp,
    /// The `( … )` args of a block head; closing it opens the block body (3.7).
    BlockArgs,
}

impl Open {
    fn opener(self) -> &'static str {
        match self {
            Open::Paren | Open::BlockArgs => "(",
            Open::Bracket => "[",
            Open::Dict | Open::Body => "{",
            Open::Interp => "${",
        }
    }
}

/// For a `//` that takes code with it: a bracket's end, a body's `{` (3.2, 3.3).
pub const DIVISION_HINT: &str = "`//` starts a comment; integer division is div(a, b)";

fn never_closed(open: Open, span: Span) -> Diag {
    Diag::new(format!("`{}` is never closed", open.opener()), span)
}

/// Whether `text`, after the number of a `// 2`, is the rest of its line of code and no remark:
/// numbers, signs and closing brackets, a comparison or a `%` only before a number (`// 100%`,
/// `// 5 -> 6`), a body's `{` at the end. After a `}` it is a string's text or another statement.
/// After a number (`literal`), what holds more than sums is a remark: `let ok = 5 > 2 // 5 > 2`.
fn goes_on_as_code(text: &str, literal: bool) -> bool {
    let sum = |c: char| c.is_ascii_digit() || " _.)],;+-*".contains(c);
    if literal {
        return text.chars().all(sum);
    }
    let mut rest = text.split('}').next().unwrap_or("").trim_end();
    rest = rest.strip_suffix('{').unwrap_or(rest);
    while let Some(c) = rest.chars().next() {
        let sign = ["==", "!=", "<=", ">=", "<", ">", "%", "&&", "||"].into_iter().find(|s| rest.starts_with(s));
        rest = rest[sign.map_or(c.len_utf8(), str::len)..].trim_start();
        let fits = match sign {
            Some(_) => rest.strip_prefix('-').unwrap_or(rest).starts_with(|c: char| c.is_ascii_digit()),
            None => sum(c) && !(c == '-' && rest.starts_with('>')),
        };
        if !fits {
            return false;
        }
    }
    true
}

/// Whether `text`, with what stands in its `"…"` or without, has a `close` that no `open` before it
/// goes with.
fn closes_more(text: &str, open: char, close: char) -> bool {
    let without: String = text.split('"').step_by(2).collect();
    [text, &without].iter().any(|t| {
        let mut depth = 0;
        t.chars().any(|c| {
            depth += i32::from(c == open) - i32::from(c == close);
            depth < 0
        })
    })
}

/// The first quote on the line of a `${…}`, whose code starts `text`, that comes right after a value (or
/// a sentence's `.` or `!`): no string of the code starts there, so it is the text's around the `${…}`
/// (`"${name"`, JSON's `"${name\"`). `None` too past a `'`, or a `${…}` in a string of the code.
fn text_end(text: &str) -> Option<usize> {
    let line = text.split('\n').next()?;
    let escaped = |quote: usize| line[..quote].ends_with('\\');
    let mut quotes = line.match_indices('"').map(|(i, _)| i);
    let mut code = 0;
    loop {
        let quote = quotes.next()?;
        let before = line[code..quote].trim_end_matches([' ', '\t', '\\']);
        let word = &before[before.trim_end_matches(is_ident_continue).len()..];
        if before.contains('\'') {
            return None;
        }
        if before.ends_with(|c| is_ident_continue(c) || ")]}.!".contains(c)) && !matches!(word, "in" | "not" | "r" | "b" | "f") {
            return Some(quote);
        }
        // It starts a string of the code.
        code = quotes.find(|&end| escaped(end) == escaped(quote))? + 1;
        if line[quote..code].contains("${") {
            return None;
        }
    }
}

pub fn lex(sm: &SourceMap, file: FileId) -> Result<Vec<Token>, Diag> {
    let text = sm.file(file).text.clone();
    let mut lx = Lexer {
        file,
        src: &text,
        pos: 0,
        line: 1,
        col: 1,
        toks: Vec::new(),
        stack: Vec::new(),
        interp_newlines: true,
        interp_depth: 0,
        bar: None,
        heads: Vec::new(),
    };
    let (error, bar) = (lx.run().err(), lx.bar.take());
    // At a bracket that closes nothing: the mistake may be a missing one before it (`if x > 2`
    // without its `{`), which the parser finds (3.3). At a `|`, a type (`let x: str | null`).
    let starts = |text: &str| error.as_ref().is_some_and(|d| d.message.starts_with(text));
    // (A `}` that meets the `(` or `[` around such code: for that missing `{` only, as it names the open bracket itself.)
    let meets = bar.is_none() && starts("found `}`");
    let before = (bar.is_some() || meets || starts("unmatched")).then(|| {
        lx.toks.push(Token { tok: Tok::Eof, span: lx.span_here(1) });
        super::parser::error_before_end(sm, std::mem::take(&mut lx.toks), error.as_ref())
    });
    let before = before.flatten().filter(|d| !meets || d.message.starts_with("expected {"));
    [before, error, bar].into_iter().flatten().min_by_key(|d| d.span.lo).map_or(Ok(lx.toks), Err)
}

struct Lexer<'a> {
    file: FileId,
    src: &'a str,
    pos: usize,
    line: u32,
    col: u32,
    toks: Vec<Token>,
    stack: Vec<(Open, Span)>,
    /// May a line break appear inside the current `${…}`? Only in a `"""` string.
    interp_newlines: bool,
    /// Nesting of `${…}`, limited like the parser's depth (4.1) to protect the host stack.
    interp_depth: u32,
    /// The error at the first `|` after a value. Lexing goes on without it, for the parser.
    bar: Option<Diag>,
    /// Block heads whose `( … )` args are being lexed.
    heads: Vec<Head>,
}

/// A block head waiting for its body (3.7).
#[derive(Clone)]
struct Head {
    tag: Rc<str>,
    label: Option<Rc<str>>,
    /// The `@`.
    at: Mark,
}

impl Head {
    /// `@py block 'stats'` / `@py block`, as messages name it.
    fn name(&self) -> String {
        match &self.label {
            Some(l) => format!("@{} block '{l}'", self.tag()),
            None => format!("@{} block", self.tag()),
        }
    }

    /// The tag in canonical form, as messages print it (2.5).
    fn tag(&self) -> &str {
        scan::canonical_tag(&self.tag)
    }
}

#[derive(Clone, Copy)]
struct Mark {
    pos: usize,
    line: u32,
    col: u32,
}

/// A piece of a string literal before escapes are decoded (3.5).
enum RawPart {
    Lit(String),
    Interp { toks: Vec<Token>, fixed: Option<u8>, span: Span },
}

#[derive(Clone, Copy, PartialEq)]
enum StrKind {
    Plain,
    Raw,
    Bytes,
}

/// `text` as a float, as `f64::from_str` reads it, also when its exponent is 655,360 or more and
/// its digits offset it (`"1" + a million zeros + "e-1000000"` is 1.0): Rust's parser stops
/// reading an exponent there, where C's strtod, which built programs use, reads it whole
/// (INTERNALS 5.10). Such a number goes to it with the digits' place folded into the exponent.
pub fn parse_float(text: &str) -> Result<f64, std::num::ParseFloatError> {
    match folded(text) {
        Some(short) => short.parse(),
        None => text.parse(),
    }
}

/// A decimal number whose exponent Rust's parser can't read whole, as `0.DIGITSeN` with a small
/// N: its significant digits up to 800, then a 1 for any nonzero ones cut (Rust's parser keeps
/// 768 and rounds by whether more were nonzero). `None` for anything else, which it reads right.
fn folded(text: &str) -> Option<String> {
    let (sign, rest) = match text.as_bytes().first() {
        Some(b'+' | b'-') => text.split_at(1),
        _ => ("", text),
    };
    let (mantissa, exponent) = rest.split_once(['e', 'E'])?;
    let (negative, written) = match exponent.as_bytes().first() {
        Some(b'-') => (true, &exponent[1..]),
        Some(b'+') => (false, &exponent[1..]),
        _ => (false, exponent),
    };
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = || int.bytes().chain(frac.bytes());
    if written.is_empty() || !written.bytes().all(|b| b.is_ascii_digit()) || int.len() + frac.len() == 0 || !digits().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // Held at 2^40, far past any float's.
    let e = written.bytes().fold(0i64, |e, b| (e * 10 + i64::from(b - b'0')).min(1 << 40));
    if e < 655_360 {
        return None;
    }
    let zeros = digits().take_while(|&b| b == b'0').count();
    let count = int.len() + frac.len() - zeros;
    // The value is 0.DIGITS times 10 to `point`.
    let point = int.len() as i64 - zeros as i64 + if negative { -e } else { e };
    if count == 0 || point < -400 {
        return Some(format!("{sign}0"));
    }
    if point > 400 {
        return Some(format!("{sign}inf"));
    }
    let mut kept: String = digits().skip(zeros).take(800).map(char::from).collect();
    if digits().skip(zeros + 800).any(|b| b != b'0') {
        kept.push('1');
    }
    Some(format!("{sign}0.{kept}e{point}"))
}

/// A name V2 can write bare: an identifier that is not a keyword (13.4).
pub fn is_plain_name(s: &str) -> bool {
    let mut cs = s.chars();
    cs.next().is_some_and(is_ident_start) && cs.all(is_ident_continue) && Kw::from_text(s).is_none()
}

/// `name` as an import or an `@export` writes it: in quotes only where V2 has no such word (`"$x"`).
pub(crate) fn name_text(name: &str) -> String {
    if is_plain_name(name) || Kw::from_text(name).is_some() {
        name.to_string()
    } else {
        format!("{name:?}")
    }
}

/// What an import or an `@export` has for `names`: one stands alone, several go in braces.
pub(crate) fn names_text(names: &[String]) -> String {
    match names {
        [one] => one.clone(),
        _ => format!("{{ {} }}", names.join(", ")),
    }
}

fn is_ident_start(c: char) -> bool {
    c == '_' || c.is_alphabetic()
}

fn is_ident_continue(c: char) -> bool {
    c == '_' || c.is_alphabetic() || c.is_ascii_digit()
}

/// Tokens after which a line break never ends the statement (3.3 rule 2).
fn continues_line(t: &Tok) -> bool {
    match t {
        Tok::Op(op) => !matches!(op, Op::RParen | Op::RBracket | Op::LParen | Op::LBracket),
        Tok::Kw(k) => matches!(k, Kw::In | Kw::Not | Kw::As | Kw::From),
        _ => false,
    }
}

/// `print("He said "hi"")`, `["a, "bb", "c"]`: for the word `toks[i]` right after a string's end (3.2).
pub fn quote_hint(text: &str, toks: &[Token], i: usize) -> Option<String> {
    let (string, word) = (toks.get(i.checked_sub(1)?)?, toks.get(i)?);
    let part = |s: Span| text.get(s.lo as usize..s.hi as usize);
    let quote = part(string.span)?.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let joined = string.span.hi == word.span.lo && matches!(word.tok, Tok::Ident(_) | Tok::Kw(_) | Tok::Int(_));
    joined.then_some(format!("the {quote} before {} ends a string: write \\{quote} for a quote inside the text, or add the one that is missing", part(word.span)?))
}

/// Tokens that can end a value; no other value starts right after one.
fn ends_value(t: &Tok) -> bool {
    matches!(
        t,
        Tok::Op(Op::RParen | Op::RBracket)
            | Tok::RBrace
            | Tok::Ident(_)
            | Tok::Int(_)
            | Tok::Float(_)
            | Tok::Str(_)
            | Tok::FStr(_)
            | Tok::Bytes(_)
            | Tok::Kw(Kw::True | Kw::False | Kw::Null)
    )
}

impl<'a> Lexer<'a> {
    // -- position helpers ---------------------------------------------------------------------

    fn peek(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn peek_at(&self, n: usize) -> Option<char> {
        self.src[self.pos..].chars().nth(n)
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        if c == '\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(c)
    }

    fn bump_n(&mut self, n: usize) {
        for _ in 0..n {
            self.bump();
        }
    }

    fn mark(&self) -> Mark {
        Mark { pos: self.pos, line: self.line, col: self.col }
    }

    fn span_from(&self, m: Mark) -> Span {
        Span { file: self.file, lo: m.pos as u32, hi: self.pos as u32, line: m.line, col: m.col }
    }

    /// A span covering the next `n` chars from the current position.
    fn span_here(&self, n: usize) -> Span {
        let len: usize = self.rest().chars().take(n).map(char::len_utf8).sum();
        Span { file: self.file, lo: self.pos as u32, hi: (self.pos + len) as u32, line: self.line, col: self.col }
    }

    fn push(&mut self, tok: Tok, m: Mark) {
        let span = self.span_from(m);
        self.toks.push(Token { tok, span });
    }

    // -- main loop ----------------------------------------------------------------------------

    /// Lex until end of file, or (inside an interpolation) until the `}` that closes it.
    /// Returns the `:.Nf` format spec that ended an interpolation, if any.
    fn run(&mut self) -> Result<Option<u8>, Diag> {
        loop {
            self.skip_blanks();
            if self.stack.len() == 1 && self.stack[0].0 == Open::Interp {
                if let Some(n) = self.format_spec() {
                    return Ok(Some(n));
                }
            }
            let Some(c) = self.peek() else {
                return self.end_of_file();
            };
            let m = self.mark();
            match c {
                '\n' => {
                    self.bump();
                    self.line_break(m)?;
                }
                '/' if self.peek_at(1) == Some('/') => {
                    if let Some(d) = self.floor_division(m) {
                        return Err(d);
                    }
                    while !matches!(self.peek(), None | Some('\n')) {
                        self.bump();
                    }
                }
                '/' if self.peek_at(1) == Some('*') => {
                    self.bump_n(2);
                    let mut saw_newline = false;
                    loop {
                        if self.rest().starts_with("*/") {
                            self.bump_n(2);
                            break;
                        }
                        match self.bump() {
                            Some('\n') => saw_newline = true,
                            Some(_) => {}
                            None => {
                                return Err(Diag::new("unterminated /* comment", Span { hi: m.pos as u32 + 2, ..self.span_from(m) }))
                            }
                        }
                    }
                    if saw_newline {
                        self.line_break(m)?;
                    }
                }
                '"' | '\'' => self.string(StrKind::Plain, m)?,
                c if is_ident_start(c) => self.word(m)?,
                '0'..='9' => self.number(m)?,
                '{' => self.open_brace(m),
                '}' | ')' | ']' => {
                    if self.close(m, c)? {
                        return Ok(None);
                    }
                }
                '(' | '[' => {
                    self.bump();
                    let (open, op) = if c == '(' { (Open::Paren, Op::LParen) } else { (Open::Bracket, Op::LBracket) };
                    self.push(Tok::Op(op), m);
                    let span = self.span_from(m);
                    self.stack.push((open, span));
                }
                ';' => {
                    self.bump();
                    self.push(Tok::Semi, m);
                }
                // A `#!` first line, as scripts start, is skipped like a comment (3.2), so
                // `#!/usr/bin/env v2` runs a script marked executable.
                '#' if self.pos == 0 && self.src.starts_with("#!") => {
                    while !matches!(self.peek(), None | Some('\n')) {
                        self.bump();
                    }
                }
                // `${x:#x}`: Python's alternate form, in a format.
                '#' if self.in_format(self.pos) => return Err(self.format_error(self.span_here(1), self.pos)),
                '#' => return Err(Diag::new("unexpected character '#'", self.span_here(1)).hint(COMMENT_HINT)),
                '@' => self.at_sign(m)?,
                _ => self.operator(m)?,
            }
        }
    }

    fn end_of_file(&mut self) -> Result<Option<u8>, Diag> {
        if let Some(&(open, span)) = self.stack.last() {
            let d = never_closed(open, span);
            return Err(if let Some(hint) = self.comment_hint(open, span) {
                d.hint(hint)
            } else if let Some((n, word)) = self.missing_close(span).filter(|_| open.opener() == "{") {
                d.hint(format!("a }} is probably missing before the {word} on line {n}: write }} {word}"))
            } else {
                d
            });
        }
        // Right after the last code, not on the empty line past it: `let total = 1 +` shows its
        // line with the caret where more was expected (2.4).
        let span = match self.toks.iter().rev().find(|t| !matches!(t.tok, Tok::Newline)) {
            Some(last) => {
                let s = last.span;
                let text = &self.src[s.lo as usize..s.hi as usize];
                let (line, col) = match text.rfind('\n') {
                    Some(nl) => (s.line + text.matches('\n').count() as u32, text[nl + 1..].chars().count() as u32 + 1),
                    None => (s.line, s.col + text.chars().count() as u32),
                };
                Span { file: self.file, lo: s.hi, hi: s.hi, line, col }
            }
            None => self.span_from(self.mark()),
        };
        self.toks.push(Token { tok: Tok::Eof, span });
        Ok(None)
    }

    /// For the open bracket at `span`: the hint where the comment on its line holds what closes it,
    /// as in `print(7 // half)` (3.2).
    fn comment_hint(&self, open: Open, span: Span) -> Option<&'static str> {
        let last = self.toks.iter().rfind(|t| t.span.line == span.line && !matches!(t.tok, Tok::Newline))?.span;
        let comment = self.src[last.hi as usize..].lines().next()?.trim_start().strip_prefix("//")?;
        let (o, c) = match open.opener() {
            "(" => ('(', ')'),
            "[" => ('[', ']'),
            _ => ('{', '}'),
        };
        closes_more(comment, o, c).then_some(DIVISION_HINT)
    }

    /// For a `{` never closed: a later line that starts with `else`, `elif`, `catch` or `finally`,
    /// no further in than the `{`'s own line, and without the `}` that would close the block
    /// before it (`print("x")` then `else {`): its number and word.
    fn missing_close(&self, open: Span) -> Option<(u32, &'static str)> {
        let indent = |l: &str| l.chars().take_while(|c| *c == ' ' || *c == '\t').count();
        let start = self.src[..open.lo as usize].rfind('\n').map_or(0, |i| i + 1);
        let own = indent(&self.src[start..]);
        let after = self.src[open.lo as usize..].split('\n').enumerate().skip(1);
        for (k, line) in after {
            let t = line.trim_start();
            let word = ["else", "elif", "catch", "finally"].into_iter().find(|w| t.strip_prefix(w).is_some_and(|r| r.starts_with([' ', '{', '(']) || r.is_empty()));
            if let Some(w) = word.filter(|_| indent(line) <= own) {
                return Some((open.line + k as u32, w));
            }
        }
        None
    }

    /// Right after a `:` at the top level of an interpolation, with only what a format holds
    /// between them (a fill character first, when an alignment follows it: `${x:*^10}`).
    fn in_format(&self, pos: usize) -> bool {
        if !matches!(self.stack.last(), Some((Open::Interp, _))) {
            return false;
        }
        let Some(open) = self.src[..pos].rfind("${") else { return false };
        let text = &self.src[open..pos];
        !text.contains('?')
            && text.rfind(':').is_some_and(|c| {
                let spec = &text[c + 1..];
                let mut after = self.src[open + c + 1..].chars();
                let fill = match (after.next(), after.next()) {
                    (Some(f), Some('<' | '>' | '^' | '=')) if spec.len() >= f.len_utf8() => f.len_utf8(),
                    _ => 0,
                };
                spec[fill..].bytes().all(|b| b.is_ascii_digit() || b" ,.+-_<>^=#".contains(&b))
            })
    }

    /// The format error at `pos` in a `${…}` (3.5), its hint by what follows the `:`.
    fn format_error(&self, span: Span, pos: usize) -> Diag {
        Diag::new(ONLY_FIXED, span).hint(self.format_hint_at(pos))
    }

    /// `format_hint` for the format whose `:` is the last one before `pos` in this `${…}`: up to
    /// the `}` (or the line's end), with the expression before it.
    fn format_hint_at(&self, pos: usize) -> String {
        let open = self.src[..pos].rfind("${").map_or(0, |o| o + 2);
        let colon = self.src[open..pos].rfind(':').map_or(pos, |c| open + c);
        let rest = &self.src[colon + 1..];
        let spec = &rest[..rest.find(['}', '\n', '"', '\'']).unwrap_or(rest.len())];
        // Found by the last `${`, the text may be only part of the expression (a nested string
        // that fills in `${…}`, or a '${' in a string inside it): then the hint names `x` instead.
        let expr = &self.src[open..colon];
        let depth = |o: char, c: char| expr.matches(o).count() == expr.matches(c).count();
        let whole = !expr.contains(['"', '\'']) && depth('(', ')') && depth('[', ']') && depth('{', '}');
        format_hint(spec, if whole { expr } else { "x" })
    }

    /// `:.Nf}` right at the top level of an interpolation (3.5).
    fn format_spec(&mut self) -> Option<u8> {
        let r = self.rest().as_bytes();
        if r.len() < 4 || r[0] != b':' || r[1] != b'.' {
            return None;
        }
        let digits = r[2..].iter().take_while(|b| b.is_ascii_digit()).count();
        if !(1..=2).contains(&digits) || r.get(2 + digits) != Some(&b'f') || r.get(3 + digits) != Some(&b'}') {
            return None;
        }
        let n: u8 = std::str::from_utf8(&r[2..2 + digits]).ok()?.parse().ok()?;
        self.bump_n(4 + digits);
        self.stack.pop();
        Some(n)
    }

    // -- line breaks (3.3) --------------------------------------------------------------------

    fn line_break(&mut self, m: Mark) -> Result<(), Diag> {
        if !self.interp_newlines {
            return Err(Diag::new(
                "a line break inside ${…} is only allowed in a \"\"\" string",
                Span { hi: m.pos as u32 + 1, ..self.span_from(m) },
            ));
        }
        let Some(last) = self.toks.last() else { return Ok(()) };
        if matches!(last.tok, Tok::Newline) {
            return Ok(());
        }
        if matches!(self.stack.last(), Some((Open::Paren | Open::Bracket | Open::Dict | Open::Interp | Open::BlockArgs, _))) {
            return Ok(());
        }
        if continues_line(&last.tok) {
            return Ok(());
        }
        if self.next_line_starts_with_dot() {
            return Ok(());
        }
        let span = Span { file: self.file, lo: m.pos as u32, hi: m.pos as u32 + 1, line: m.line, col: m.col };
        self.toks.push(Token { tok: Tok::Newline, span });
        Ok(())
    }

    /// Rule 3: the next line that isn't blank or comment-only starts with `.` (not `..`) or `?.`.
    fn next_line_starts_with_dot(&self) -> bool {
        let mut s = self.rest();
        loop {
            s = s.trim_start_matches([' ', '\t', '\n']);
            if let Some(after) = s.strip_prefix("//") {
                s = after.find('\n').map(|i| &after[i..]).unwrap_or("");
                continue;
            }
            if let Some(after) = s.strip_prefix("/*") {
                match after.find("*/") {
                    Some(i) => {
                        s = &after[i + 2..];
                        continue;
                    }
                    None => return false,
                }
            }
            break;
        }
        s.starts_with("?.") || (s.starts_with('.') && !s.starts_with(".."))
    }

    // -- brackets -----------------------------------------------------------------------------

    fn open_brace(&mut self, m: Mark) {
        // `lang NAME {`: its entries are written as a dict's (4.1, 17.2).
        let n = self.toks.len();
        let lang = n >= 2 && matches!(&self.toks[n - 2].tok, Tok::Ident(w) if &**w == "lang") && matches!(self.toks[n - 1].tok, Tok::Ident(_));
        let body = !lang && self.toks.last().is_some_and(|t| ends_value(&t.tok) || matches!(t.tok, Tok::Op(Op::FatArrow) | Tok::Kw(Kw::Else | Kw::Try | Kw::Catch | Kw::Finally)));
        self.bump();
        let (kind, open) = if body { (BraceKind::Body, Open::Body) } else { (BraceKind::Dict, Open::Dict) };
        self.push(Tok::LBrace(kind), m);
        let span = self.span_from(m);
        self.stack.push((open, span));
    }

    /// Close `)`, `]` or `}`. Returns whether the `}` ended the current interpolation.
    fn close(&mut self, m: Mark, c: char) -> Result<bool, Diag> {
        let here = self.span_here(1);
        let Some(&(open, open_span)) = self.stack.last() else {
            return Err(Diag::new(format!("unmatched `{c}`"), here));
        };
        let matches = match c {
            ')' => matches!(open, Open::Paren | Open::BlockArgs),
            ']' => open == Open::Bracket,
            _ => matches!(open, Open::Body | Open::Dict | Open::Interp),
        };
        if !matches {
            let d = Diag::new(
                format!(
                    "found `{c}` but `{}` opened at {}:{} is still open",
                    open.opener(),
                    open_span.line,
                    open_span.col
                ),
                here,
            )
            .note(format!("`{}` opened here", open.opener()), open_span);
            return Err(Diag { hint: self.comment_hint(open, open_span).map(str::to_string), ..d });
        }
        self.bump();
        self.stack.pop();
        match (c, open) {
            ('}', Open::Interp) => return Ok(true),
            ('}', _) => self.push(Tok::RBrace, m),
            (')', Open::BlockArgs) => {
                self.push(Tok::Op(Op::RParen), m);
                let head = self.heads.pop().expect("a block head for these args");
                self.block_open(&head)?;
            }
            (')', _) => self.push(Tok::Op(Op::RParen), m),
            _ => self.push(Tok::Op(Op::RBracket), m),
        }
        Ok(false)
    }

    // -- operators ----------------------------------------------------------------------------

    fn operator(&mut self, m: Mark) -> Result<(), Diag> {
        let r = self.rest();
        let after_value = self.toks.last().is_some_and(|t| ends_value(&t.tok));
        for bad in ["<<", ">>", "&", "|", "^", "~"] {
            if r.starts_with(bad) && !r.starts_with("&&") && !r.starts_with("||") {
                // `${x:^10}`: an alignment (or a fill character) in a format.
                if self.in_format(self.pos) {
                    return Err(self.format_error(self.span_here(1), self.pos));
                }
                let d = Diag::new("V2 has no bitwise operators", self.span_here(bad.chars().count()));
                // Python's `a | b` of two dicts, or a type.
                if after_value && bad == "|" && !r.starts_with("|=") {
                    // Java's `catch (A | B e)`.
                    let before = |back: usize| self.toks.iter().nth_back(back).map(|t| &t.tok);
                    let caught = matches!((before(2), before(1)), (_, Some(Tok::Kw(Kw::Catch))) | (Some(Tok::Kw(Kw::Catch)), Some(Tok::Op(Op::LParen))));
                    let hint = if caught { super::parser::catch_hint(None) } else { format!("to merge two dicts, {MERGE_HINT}") };
                    self.bar.get_or_insert(d.hint(hint));
                    self.bump();
                    return Ok(());
                }
                return Err(match bad {
                    "^" => d.hint("V2 writes a power as 2 ** 3"),
                    // Python's `a |= b` of two dicts.
                    "|" if r.starts_with("|=") => d.hint("to add one dict's keys to another, set them: for k, v in b { a[k] = v }"),
                    // Rust's and Ruby's `|x| x * 2`.
                    "|" if self.function_bars() => d.hint("V2 writes an anonymous function as x => x * 2"),
                    _ => d,
                });
            }
        }
        for n in [3, 2, 1] {
            if let Some(op) = r.get(..n).and_then(Op::from_text) {
                self.bump_n(n);
                self.push(Tok::Op(op), m);
                return Ok(());
            }
        }
        let c = self.peek().unwrap_or(' ');
        let (shown, mut hint) = shown_char(c);
        // A Markdown example copied with its fence lines (```v2 and ```).
        let start = self.src[..self.pos].rfind('\n').map_or(0, |i| i + 1);
        let line = self.src[start..].lines().next().unwrap_or_default().trim();
        if c == '`' && line.starts_with("```") && line[3..].chars().all(|c| c.is_ascii_alphanumeric()) {
            hint = Some("```v2 and ``` mark an example in a Markdown file: copy only the lines between them".into());
        }
        // `１２`: the whole full-width run, as ASCII, up to a `＃`, `｀` or `～` (below); 20
        // characters of a long one.
        let run: Vec<char> = full_width_run(self.rest()).chars().take_while(|c| !matches!(c, '#' | '`' | '~')).collect();
        if run.len() > 1 {
            let more = if run.len() > 20 { "…" } else { "" };
            hint = Some(format!("type {}{more} with the input method off", run.iter().take(20).collect::<String>()));
        }
        // `＃`, `｀`, `～`: the hint of the character they stand for, which V2 doesn't read either.
        match c {
            '\u{FF03}' => hint = Some(COMMENT_HINT.into()),
            '\u{FF40}' => hint = shown_char('`').1,
            '\u{FF5E}' => hint = Some("V2 has no bitwise operators".into()),
            _ => {}
        }
        // `${x:#x}`, `${x:£>8}`: a format's own character.
        if self.in_format(self.pos) {
            return Err(self.format_error(self.span_here(1), self.pos));
        }
        let d = Diag::new(format!("unexpected character {shown}"), self.span_here(1));
        // `import { $x as dx } from …`: JavaScript's `$x` goes in quotes there.
        if c == '$' && self.in_import_list() {
            let after_as = matches!(self.toks.last().map(|t| &t.tok), Some(Tok::Kw(Kw::As)));
            return Err(d.hint(quote_import_hint(self.rest(), after_as, true)));
        }
        Err(Diag { hint, ..d })
    }

    /// At a `|`: names up to another `|` on its line, and a value after that one.
    fn function_bars(&self) -> bool {
        let line = self.rest()[1..].split('\n').next().unwrap_or("");
        let names = |s: &str| s.chars().all(|c| is_ident_continue(c) || ", &*".contains(c));
        line.split_once('|').is_some_and(|(params, body)| names(params) && body.trim_start().starts_with(|c| is_ident_continue(c) || "\"'([{!".contains(c)))
    }

    /// Where a V2-level `import` has a name: right after it, after its `NAME as`, or inside the `{ }` of `import { … }` (or of
    /// an `@import`, refused by the parser).
    fn in_import_list(&self) -> bool {
        let import = |i: Option<usize>| i.is_some_and(|i| matches!(self.toks[i].tok, Tok::Kw(Kw::Import) | Tok::DirImport));
        let renamed = matches!(self.toks.last().map(|t| &t.tok), Some(Tok::Kw(Kw::As)));
        if import(self.toks.len().checked_sub(if renamed { 3 } else { 1 })) {
            return true;
        }
        let Some(&(Open::Dict, open)) = self.stack.last() else { return false };
        let brace = self.toks.iter().rposition(|t| t.span.lo == open.lo && matches!(t.tok, Tok::LBrace(_)));
        import(brace.and_then(|j| j.checked_sub(1)))
    }

    // -- words: identifiers, keywords, string prefixes ----------------------------------------

    fn word(&mut self, m: Mark) -> Result<(), Diag> {
        let start = self.pos;
        self.eat_word();
        let w = &self.src[start..self.pos];
        // (Not in `["a, "bb", "c"]`: a string can't start right where another ends.)
        let after_string = self.toks.last().is_some_and(|t| t.span.hi as usize == start && matches!(t.tok, Tok::Str(_) | Tok::FStr(_) | Tok::Bytes(_)));
        if matches!(self.peek(), Some('"' | '\'')) && !after_string {
            let kind = match w {
                "r" => Some(StrKind::Raw),
                "b" => Some(StrKind::Bytes),
                // Before 11.3 an `f` made a string fill in `${…}`.
                "f" => {
                    let d = Diag::new("strings fill in ${...} by themselves now: drop the f", self.span_from(m));
                    return Err(if self.peek() == Some('\'') { d.hint("a '…' string keeps ${…} as text: write \"…\"") } else { d });
                }
                _ if w.len() <= 3 && w.chars().all(|c| "rRfFbBuU".contains(c)) => {
                    return Err(Diag::new(
                        format!("unknown string prefix `{w}`"),
                        self.span_from(m),
                    )
                    .hint("a string takes at most one prefix: r or b (lower-case)"));
                }
                _ => None,
            };
            if let Some(kind) = kind {
                return self.string(kind, m);
            }
        }
        let after_dot = matches!(self.toks.last().map(|t| &t.tok), Some(Tok::Op(Op::Dot | Op::QDot)));
        let tok = match Kw::from_text(w) {
            // `{extern: 1}`, `f(extern: 1)`: a name, as the parser takes every other keyword there.
            Some(Kw::Extern) if self.rest().trim_start().starts_with(':') => Tok::Ident(intern(w)),
            Some(k) if !after_dot => Tok::Kw(k),
            _ => Tok::Ident(intern(w)),
        };
        // (Not in `import extern as e from m`.)
        let is_extern = matches!(tok, Tok::Kw(Kw::Extern)) && !self.in_import_list();
        self.push(tok, m);
        if is_extern {
            self.extern_head(m)?;
        }
        Ok(())
    }

    // -- numbers (3.4) ------------------------------------------------------------------------

    fn number(&mut self, m: Mark) -> Result<(), Diag> {
        let start = self.pos;
        if self.rest().starts_with("0x") {
            self.bump_n(2);
            let digits_start = self.pos;
            while self.peek().is_some_and(|c| c.is_ascii_hexdigit() || c == '_') {
                self.bump();
            }
            let digits = &self.src[digits_start..self.pos];
            if digits.is_empty() || self.peek().is_some_and(is_ident_continue) {
                self.eat_word();
                return Err(Diag::new("`0x` must be followed by hex digits", self.span_from(m)));
            }
            check_underscores(digits).map_err(|msg| Diag::new(msg, self.span_from(m)))?;
            let value = u64::from_str_radix(&digits.replace('_', ""), 16);
            return self.push_int(value.ok(), m);
        }
        while self.peek().is_some_and(|c| c.is_ascii_digit() || c == '_') {
            self.bump();
        }
        let int_part = self.src[start..self.pos].to_string();
        let mut is_float = false;
        if self.peek() == Some('.') && self.peek_at(1).is_some_and(|c| c.is_ascii_digit()) {
            is_float = true;
            self.bump();
            while self.peek().is_some_and(|c| c.is_ascii_digit() || c == '_') {
                self.bump();
            }
            // `1.000.000`: points between thousands, as German and others write them.
            if self.peek() == Some('.') && self.peek_at(1).is_some_and(|c| c.is_ascii_digit()) {
                while self.peek().is_some_and(|c| c.is_ascii_digit() || c == '.') {
                    self.bump();
                }
                let span = self.span_from(m);
                return Err(Diag::new("a number has one decimal point at most", span)
                    .hint("for thousands, write 1000000 or 1_000_000: a point starts the decimals"));
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            let sign = usize::from(matches!(self.peek_at(1), Some('+' | '-')));
            if self.peek_at(1 + sign).is_some_and(|c| c.is_ascii_digit()) {
                is_float = true;
                self.bump_n(1 + sign);
                while self.peek().is_some_and(|c| c.is_ascii_digit() || c == '_') {
                    self.bump();
                }
            }
        }
        if self.peek().is_some_and(is_ident_continue) {
            let c = self.peek().unwrap_or(' ');
            self.eat_word();
            let span = self.span_from(m);
            if int_part == "0" && matches!(c, 'b' | 'o' | 'B' | 'O' | 'X') {
                return Err(Diag::new("V2 has only decimal and 0x hex integer literals", span));
            }
            if self.in_format(m.pos) {
                return Err(self.format_error(span, m.pos));
            }
            return Err(Diag::new("a number can't be followed directly by a letter", span));
        }
        let text = &self.src[start..self.pos];
        let span = self.span_from(m);
        for group in text.split(['.', 'e', 'E', '+', '-']) {
            if !group.is_empty() {
                check_underscores(group).map_err(|msg| Diag::new(msg, span))?;
            }
        }
        if int_part.len() > 1 && int_part.starts_with('0') {
            let before = self.comma_groups_before(m.pos);
            let hint = if before.is_empty() { None } else { decimal_comma_hint(&[before, vec![text], self.comma_groups_after()].concat()) };
            return Err(Diag { hint, ..Diag::new("a number can't start with 0 (leading zeros)", span) });
        }
        let clean = text.replace('_', "");
        if is_float {
            match parse_float(&clean) {
                Ok(x) if x.is_finite() => {
                    self.push(Tok::Float(x), m);
                    Ok(())
                }
                _ => Err(Diag::new("float literal is out of range", span)),
            }
        } else {
            self.push_int(clean.parse::<u64>().ok(), m)
        }
    }

    /// `0,05`, `1,000`: the number literals before byte `at`, each with a `,` after it and no
    /// space between, as written: a decimal comma's whole part, or thousands (2.4). Empty for none.
    fn comma_groups_before(&self, mut at: usize) -> Vec<&str> {
        let mut groups = Vec::new();
        let mut toks = &self.toks[..];
        while let [rest @ .., a, comma] = toks {
            let adjacent = comma.span.hi as usize == at && a.span.hi == comma.span.lo;
            match self.src.get(a.span.lo as usize..a.span.hi as usize) {
                Some(group) if adjacent && matches!((&a.tok, &comma.tok), (Tok::Int(_) | Tok::Float(_), Tok::Op(Op::Comma))) => groups.insert(0, group),
                _ => break,
            }
            at = a.span.lo as usize;
            toks = rest;
        }
        groups
    }

    /// `1,000,000` read up to its first `000`: the literals after it joined the same way, each as
    /// written up to a character no number holds (`,000.50`; `,000e5` and `,0x1F`, which
    /// `decimal_comma_hint` takes as no number) (2.4).
    fn comma_groups_after(&self) -> Vec<&str> {
        let mut groups = Vec::new();
        let mut r = self.rest();
        while let Some(after) = r.strip_prefix(',').filter(|a| a.starts_with(|c: char| c.is_ascii_digit())) {
            let n = after.find(|c: char| !(c == '.' || is_ident_continue(c))).unwrap_or(after.len());
            groups.push(&after[..n]);
            r = &after[n..];
        }
        groups
    }

    fn push_int(&mut self, value: Option<u64>, m: Mark) -> Result<(), Diag> {
        match value {
            Some(v) if v <= 1u64 << 63 => {
                self.push(Tok::Int(v), m);
                Ok(())
            }
            _ => Err(Diag::new("integer literal does not fit in 64 bits", self.span_from(m))),
        }
    }

    fn eat_word(&mut self) {
        while self.peek().is_some_and(is_ident_continue) {
            self.bump();
        }
    }

    // -- strings (3.5) ------------------------------------------------------------------------

    /// A `"…"` or `"""…"""` string fills in `${…}`; `'…'`, raw and bytes strings never do (3.5).
    fn string(&mut self, kind: StrKind, m: Mark) -> Result<(), Diag> {
        let quote = self.peek().unwrap_or('"');
        // Python's: here an empty string and the start of another, which is an error anyway.
        if let Some(after) = self.rest().strip_prefix("'''") {
            let one_line = after.split('\n').next().is_some_and(|line| line.contains("'''"));
            let hint = if one_line { "text on one line goes in '…' or \"…\"".to_string() } else { format!("text over several lines goes in {TRIPLE_STRING}") };
            return Err(Diag::new("V2 has no ''' strings", self.span_here(3)).hint(hint));
        }
        let triple = quote == '"' && self.rest().starts_with("\"\"\"");
        let parts = if triple { self.triple_body(kind, m)? } else { self.one_line_body(kind, quote)? };
        let tok = match &parts[..] {
            // Without a `${…}` the text is one piece.
            [RawPart::Lit(raw)] => match kind {
                StrKind::Raw => Tok::Str(raw.as_str().into()),
                StrKind::Plain => Tok::Str(decode(raw).into()),
                // Its chars are ASCII, or a \xNN's byte.
                StrKind::Bytes => Tok::Bytes(decode(raw).chars().map(|c| c as u8).collect()),
            },
            _ => {
                let mut fparts = Vec::new();
                for p in parts {
                    match p {
                        RawPart::Lit(raw) => {
                            let s = decode(&raw);
                            if !s.is_empty() {
                                fparts.push(FPartTok::Lit(s.into()));
                            }
                        }
                        RawPart::Interp { toks, fixed, span } => fparts.push(FPartTok::Expr { toks, fixed, span }),
                    }
                }
                Tok::FStr(fparts)
            }
        };
        self.push(tok, m);
        Ok(())
    }

    /// Why a one-line string that opens at `open` reached the end of its line (3.2): a curly
    /// quote where it should end, an apostrophe that ended a '…' string early, a path ending in
    /// `\` before its quote, or text that goes on over lines.
    fn unterminated_hint(&self, open: usize, quote: char) -> String {
        let start = self.src[..open].rfind('\n').map_or(0, |i| i + 1);
        let line = &self.src[start..];
        let line = &line[..line.find('\n').unwrap_or(line.len())];
        let rest = &self.src[open + quote.len_utf8()..start + line.len()];
        if let Some(c) = rest.chars().find(|c| matches!(c, '\u{201C}' | '\u{201D}' | '\u{2018}' | '\u{2019}')) {
            return format!("the line has a curly quote {c} where the string should end: V2's strings end with a straight {quote} (editors and chat apps curl them)");
        }
        if quote == '\'' && line.matches('\'').count() >= 3 {
            return "an apostrophe inside '…' ends the string: put the text in \"…\", as in \"it's me\"".into();
        }
        if rest.trim_end().ends_with(&format!("\\{quote}")) {
            return format!("\\{quote} is a quote inside the string, so it goes on: write \\\\ for a backslash, and end a path with /, as in \"notes/\"");
        }
        let mut on_line = (0..self.toks.len()).filter(|&i| self.toks[i].span.line == self.line);
        if let Some(hint) = on_line.find_map(|i| quote_hint(self.src, &self.toks, i)) {
            return hint;
        }
        format!("end the string with {quote} on this line; for text over several lines, write \\n for a line break, or use {TRIPLE_STRING}")
    }

    /// `"…"` / `'…'`: no line breaks inside.
    fn one_line_body(&mut self, kind: StrKind, quote: char) -> Result<Vec<RawPart>, Diag> {
        let q = self.mark(); // the opening quote: where "unterminated string" points
        self.bump();
        let mut parts = Vec::new();
        let mut lit = String::new();
        loop {
            match self.peek() {
                None | Some('\n') => {
                    let d = Diag::new("unterminated string", Span { hi: q.pos as u32 + 1, ..self.span_from(q) });
                    return Err(d.hint(self.unterminated_hint(q.pos, quote)));
                }
                Some(c) if c == quote => {
                    self.bump();
                    break;
                }
                Some('\\') if kind != StrKind::Raw => self.escape(kind, &mut lit)?,
                Some('$') if kind == StrKind::Plain && quote == '"' && self.peek_at(1) == Some('{') => {
                    parts.push(RawPart::Lit(std::mem::take(&mut lit)));
                    parts.push(self.interpolation(false)?);
                }
                Some(c) => {
                    if kind == StrKind::Bytes && !c.is_ascii() {
                        return Err(Diag::new("bytes literals must be ASCII (write \\xNN for other bytes)", self.span_here(1)));
                    }
                    lit.push(c);
                    self.bump();
                }
            }
        }
        parts.push(RawPart::Lit(lit));
        Ok(parts)
    }

    /// `"""…"""` with the closing-line dedent rule (3.5).
    fn triple_body(&mut self, kind: StrKind, m: Mark) -> Result<Vec<RawPart>, Diag> {
        self.bump_n(3);
        self.skip_blanks();
        if self.peek() != Some('\n') {
            return Err(Diag::new(
                "the text of a \"\"\" string starts on the line after the opening \"\"\"",
                Span { hi: m.pos as u32 + 3, ..self.span_from(m) },
            ));
        }
        self.bump();
        // Raw content up to the closing quotes, with interpolations already lexed.
        let mut parts: Vec<RawPart> = Vec::new();
        let mut lit = String::new();
        // Is the line so far only spaces and tabs?
        let mut line_ws_only = true;
        loop {
            if self.rest().starts_with("\"\"\"") {
                if !line_ws_only {
                    return Err(Diag::new("the closing \"\"\" must be on its own line", self.span_here(3)));
                }
                self.bump_n(3);
                break;
            }
            match self.peek() {
                None => {
                    return Err(Diag::new("unterminated \"\"\" string", Span { hi: m.pos as u32 + 3, ..self.span_from(m) }))
                }
                Some('\n') => {
                    lit.push('\n');
                    self.bump();
                    line_ws_only = true;
                }
                Some('\\') if kind != StrKind::Raw => {
                    line_ws_only = false;
                    self.escape(kind, &mut lit)?;
                }
                Some('$') if kind == StrKind::Plain && self.peek_at(1) == Some('{') => {
                    line_ws_only = false;
                    parts.push(RawPart::Lit(std::mem::take(&mut lit)));
                    parts.push(self.interpolation(true)?);
                }
                Some(c) => {
                    if kind == StrKind::Bytes && !c.is_ascii() {
                        return Err(Diag::new("bytes literals must be ASCII (write \\xNN for other bytes)", self.span_here(1)));
                    }
                    if c != ' ' && c != '\t' {
                        line_ws_only = false;
                    }
                    lit.push(c);
                    self.bump();
                }
            }
        }
        parts.push(RawPart::Lit(lit));
        self.dedent_triple(parts, m)
    }

    /// Apply 3.5 rules 2-4 to the raw parts of a triple-quoted string.
    fn dedent_triple(&self, mut parts: Vec<RawPart>, m: Mark) -> Result<Vec<RawPart>, Diag> {
        // W: the whitespace before the closing quotes, at the end of the last part.
        let Some(RawPart::Lit(last)) = parts.last_mut() else { unreachable!("last part is a literal") };
        let w_start = last.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let w = last[w_start..].to_string();
        // Drop W and the line break before the closing line (rule 4).
        last.truncate(w_start);
        if last.ends_with('\n') {
            last.pop();
        }
        // Rule 3: every content line starts with W or is whitespace-only.
        let mut at_line_start = true;
        let mut line_no = m.line + 1;
        let n = parts.len();
        for (pi, part) in parts.iter_mut().enumerate() {
            let text = match part {
                RawPart::Lit(text) => text,
                RawPart::Interp { span, .. } => {
                    // Line breaks inside `${…}` still advance the line count.
                    line_no += self.src[span.lo as usize..span.hi as usize].matches('\n').count() as u32;
                    at_line_start = false;
                    continue;
                }
            };
            let followed_by_interp = pi + 1 < n;
            let mut out = String::with_capacity(text.len());
            let mut rest: &str = text;
            loop {
                if at_line_start {
                    let line_end = rest.find('\n');
                    let line = &rest[..line_end.unwrap_or(rest.len())];
                    let whole_line = line_end.is_some() || !followed_by_interp;
                    if whole_line && line.chars().all(|c| c == ' ' || c == '\t') {
                        rest = &rest[line.len()..];
                    } else if let Some(stripped) = rest.strip_prefix(w.as_str()) {
                        rest = stripped;
                    } else {
                        let lo = self.src.split_inclusive('\n').take(line_no as usize - 1).map(str::len).sum::<usize>() as u32;
                        let span = Span { file: self.file, lo, hi: lo + 1, line: line_no, col: 1 };
                        let start = Span { file: self.file, lo: m.pos as u32, hi: m.pos as u32 + 3, line: m.line, col: m.col };
                        return Err(Diag::new("indented less than the closing \"\"\", or with different tabs/spaces", span)
                            .note("the string starts here", start));
                    }
                }
                match rest.find('\n') {
                    Some(i) => {
                        out.push_str(&rest[..=i]);
                        rest = &rest[i + 1..];
                        at_line_start = true;
                        line_no += 1;
                    }
                    None => {
                        out.push_str(rest);
                        at_line_start = false;
                        break;
                    }
                }
                // A line that begins right before a `${` still gets its indentation checked.
                if rest.is_empty() && !(at_line_start && followed_by_interp) {
                    break;
                }
            }
            *text = out;
        }
        Ok(parts)
    }

    /// Validate one escape at a backslash and copy it raw into `lit` (decoded later, after
    /// dedent). Errors point at the backslash.
    fn escape(&mut self, kind: StrKind, lit: &mut String) -> Result<(), Diag> {
        let at = self.span_here(2);
        self.bump(); // backslash
        const BACKSLASH: &str = "write \\\\ for a backslash, or use a raw string r\"…\"";
        let bad = |what: &str| Diag::new(format!("unknown escape {what}"), at).hint(BACKSLASH);
        match self.peek() {
            Some(c @ ('n' | 't' | 'r' | '\\' | '"' | '\'' | '0' | '$')) => {
                self.bump();
                lit.push('\\');
                lit.push(c);
            }
            Some('x') => {
                self.bump();
                let h: String = self.rest().chars().take(2).collect();
                if h.len() != 2 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
                    // `"C:\xampp\htdocs"`: a Windows path, more likely than an escape.
                    return Err(Diag::new("\\x takes exactly 2 hex digits", at).hint(BACKSLASH));
                }
                self.bump_n(2);
                lit.push_str("\\x");
                lit.push_str(&h);
            }
            Some('u') => {
                if kind == StrKind::Bytes {
                    return Err(Diag::new("\\u{…} is not allowed in bytes literals (use \\xNN)", at));
                }
                self.bump();
                if self.peek() != Some('{') {
                    // `"data\updates.csv"`: a Windows path, more likely than an escape.
                    return Err(Diag::new("\\u must be followed by {hex digits}, as in \\u{1F600}", at).hint(BACKSLASH));
                }
                self.bump();
                let h: String = self.rest().chars().take_while(|c| *c != '}').take(7).collect();
                let ok = (1..=6).contains(&h.len())
                    && h.chars().all(|c| c.is_ascii_hexdigit())
                    && u32::from_str_radix(&h, 16).ok().and_then(char::from_u32).is_some()
                    && self.rest()[h.len()..].starts_with('}');
                if !ok {
                    return Err(Diag::new("\\u{…} must name a Unicode scalar value in 1 to 6 hex digits", at));
                }
                self.bump_n(h.len() + 1);
                lit.push_str("\\u{");
                lit.push_str(&h);
                lit.push('}');
            }
            Some('\n') | None => return Err(bad("\\ before a line break")),
            Some(c) => return Err(bad(&format!("\\{c}"))),
        }
        Ok(())
    }

    /// Lex `${ … }` on a fresh stack whose bottom is `Interp` (3.5).
    fn interpolation(&mut self, allow_newlines: bool) -> Result<RawPart, Diag> {
        let m = self.mark();
        self.bump_n(2); // ${
        let open = self.span_from(m);
        if self.interp_depth >= MAX_INTERP_DEPTH {
            return Err(Diag::new("nested too deeply", open));
        }
        self.interp_depth += 1;
        let saved_toks = std::mem::take(&mut self.toks);
        let saved_stack = std::mem::take(&mut self.stack);
        let saved_nl = self.interp_newlines;
        self.interp_newlines = allow_newlines;
        self.stack.push((Open::Interp, open));
        let result = self.run().map_err(|d| self.unclosed(open, d));
        self.interp_depth -= 1;
        self.interp_newlines = saved_nl;
        self.stack = saved_stack;
        let toks = std::mem::replace(&mut self.toks, saved_toks);
        let fixed = result?;
        let span = self.span_from(m);
        if toks.is_empty() {
            return Err(Diag::new("empty ${} in a string", span));
        }
        Ok(RawPart::Interp { toks, fixed, span })
    }

    /// The error in the `${…}` at `open`, or "`${` is never closed" where its `}` is missing (3.5): then
    /// the quote that ends the string was read as the start of another, or the string's text as code.
    fn unclosed(&self, open: Span, d: Diag) -> Diag {
        let text = &self.src[open.hi as usize..];
        let stop = (d.span.lo.max(open.hi) - open.hi) as usize;
        // (A bracket inside it and `${x // 2}` say so themselves.)
        if d.message.ends_with("is never closed") || text[stop..].starts_with("//") {
            return d;
        }
        let Some(&(inner, span)) = self.stack.last() else { return d };
        if let Some(hint) = self.comment_hint(inner, span) {
            return never_closed(inner, span).hint(hint);
        }
        // `${f({a: 1)}`: the bracket that is still open is another one.
        if d.message.ends_with("is still open") && inner != Open::Interp {
            return d;
        }
        // The string's end: a quote that can't be in the `${…}`, or its closing `"""`, or the quote or
        // the line on which lexing stopped.
        let quote = if inner == Open::Interp { text_end(text) } else { None };
        let end = if quote.is_some() {
            quote
        } else if self.interp_newlines {
            text.find("\"\"\"").filter(|&quotes| self.ends_string(open.hi as usize + quotes))
        } else if text[stop..].starts_with('"') {
            Some(stop)
        } else {
            text.find('\n').or(Some(text.len())).filter(|&end| stop < end)
        };
        match end {
            Some(end) if !closes_more(&text[..end], '{', '}') => never_closed(Open::Interp, open),
            _ => d,
        }
    }

    /// Whether the `"""` at `quotes`, which lexing a `${…}` didn't get past, ends the string around it.
    /// It does right after a value, and at the start of its line, unless it may open a string of the
    /// `${…}` itself: after a `+` or in brackets.
    fn ends_string(&self, quotes: usize) -> bool {
        let own_line = self.src[..quotes].trim_end_matches([' ', '\t']).ends_with('\n');
        let Some(last) = self.toks.last() else { return own_line };
        let Some(between) = self.src.get(last.span.hi as usize..quotes) else { return false };
        let after_value = ends_value(&last.tok) && between.trim().is_empty();
        after_value || (own_line && self.stack.len() == 1 && !matches!(last.tok, Tok::Op(Op::Plus)))
    }
}

const TRIPLE_STRING: &str = "a \"\"\" string: \"\"\" at the end of the line, the text on the lines after it, and \"\"\" alone on the last line";

const DECORATOR_HINT: &str = "V2 has no decorators: @tag starts an embedded block of another language";

/// Where a string stands for a block label (3.7, 4.1).
pub(crate) const LABEL_HINT: &str = "a label is a name, like stats or calc_2";

const FENCE_HINT: &str = "if the block's code has braces V2 can't match, use the fence form: put ``` after the header and close it with ``` on its own line";

/// The never-closed error's hint for a fence whose closing line, line `line`, goes on with
/// `after` (4.2). It names what to move (`the ')'`, `the ', 2]'`, `the comment`) with control and
/// bidi characters escaped, or a first character that can't be seen by its code point
/// (`U+00A0 (a no-break space)`), and has the line, as an imported file's error shows no notes.
fn near_fence_hint(fence: &str, line: u32, after: &str) -> String {
    let head = format!("the closing {fence} on line {line} must stand alone on its line");
    if after.starts_with("//") || after.starts_with("/*") {
        return format!("{head}: put what follows it (the comment) on the next line");
    }
    let first = after.chars().next().unwrap_or(' ');
    let (named, _) = shown_char(first);
    if named.starts_with("U+") {
        let rest = after[first.len_utf8()..].trim_matches([' ', '\t']);
        let more = if rest.is_empty() { "" } else { ", and put what follows it on the next line" };
        return format!("{head}, but {named} follows it: delete that{more}");
    }
    let mut shown: String = after.chars().take(20).collect();
    if after.chars().count() > 20 {
        shown.push('…');
    }
    format!("{head}: put what follows it (the '{}') on the next line", crate::syntax::span::shown_path(&shown))
}

/// Embedded blocks, selectors, directives and `extern` bodies (3.6, 3.7, 3.9).
impl<'a> Lexer<'a> {
    /// `@import`, `@export`, a selector tag, or a block head (3.6).
    fn at_sign(&mut self, m: Mark) -> Result<(), Diag> {
        // `js.@scope/name`: a scoped npm package, which goes in quotes as a whole.
        let n = self.toks.len();
        if n >= 2 && matches!(self.toks[n - 1].tok, Tok::Op(Op::Dot)) && matches!(&self.toks[n - 2].tok, Tok::Ident(w) if matches!(&**w, "js" | "ts")) {
            let name: String = self.rest().chars().take_while(|c| !c.is_whitespace() && !matches!(c, ')' | '{' | ';')).collect();
            let Tok::Ident(lang) = &self.toks[n - 2].tok else { unreachable!("matched above") };
            return Err(Diag::new(format!("a package name that starts with @ goes in quotes: {lang}.\"{name}\""), self.span_here(name.len().max(1))));
        }
        for (word, tok) in [("@import", Tok::DirImport), ("@export", Tok::DirExport)] {
            let r = self.rest();
            if r.starts_with(word) && !r[word.len()..].chars().next().is_some_and(is_ident_continue) {
                self.bump_n(word.len());
                self.push(tok, m);
                return Ok(());
            }
        }
        let after = &self.rest()[1..];
        let tag_len = after
            .char_indices()
            .take_while(|&(i, c)| c == '_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()))
            .count();
        if tag_len == 0 {
            return Err(Diag::new("expected a language tag after @", self.span_here(1)));
        }
        let tag: Rc<str> = after[..tag_len].into();
        // A selector: `from @py.stats`, `import @py…` (and `@import @py…`, refused by the parser).
        if matches!(self.toks.last().map(|t| &t.tok), Some(Tok::Kw(Kw::From | Kw::Import) | Tok::DirImport)) {
            self.bump_n(1 + tag_len);
            self.push(Tok::AtTag(tag), m);
            return Ok(());
        }
        self.bump_n(1 + tag_len);
        self.block_head(m, tag)
    }

    /// `@` TAG [LABEL] [`(` args `)`] then `{` or a fence (3.7).
    fn block_head(&mut self, at: Mark, tag: Rc<str>) -> Result<(), Diag> {
        self.skip_blanks();
        let mut label = None;
        let lm = self.mark();
        match self.peek() {
            Some(c) if is_ident_start(c) => {
                self.eat_word();
                let w = &self.src[lm.pos..self.pos];
                let shown_tag = scan::canonical_tag(&tag);
                if w == "func" {
                    return Err(Diag::new(format!("expected {{ or a ``` fence after @{shown_tag}"), self.span_of_mark(at, 1 + tag.len()))
                        .hint(DECORATOR_HINT));
                }
                if Kw::from_text(w).is_some() {
                    return Err(Diag::new(format!("a block label can't be the keyword `{w}`"), self.span_from(lm)));
                }
                label = Some((Rc::<str>::from(w), self.span_from(lm)));
            }
            // Labels are names (3.7); the string is read only to point at all of it.
            Some(q @ ('"' | '\'')) => {
                self.one_line_body(StrKind::Plain, q)?;
                return Err(Diag::new("a block label can't be a string", self.span_from(lm)).hint(LABEL_HINT));
            }
            _ => {}
        }
        let head = Head { tag: tag.clone(), label: label.as_ref().map(|(l, _)| l.clone()), at };
        self.push(Tok::BlockHead { tag, label }, at);
        self.skip_blanks();
        if self.peek() == Some('(') {
            let m = self.mark();
            self.bump();
            self.push(Tok::Op(Op::LParen), m);
            let span = self.span_from(m);
            self.stack.push((Open::BlockArgs, span));
            self.heads.push(head);
            return Ok(()); // the main loop lexes the args; their `)` calls block_open
        }
        self.block_open(&head)
    }

    /// After the head (and args): a `{` or a fence on the same line, then the raw body.
    fn block_open(&mut self, head: &Head) -> Result<(), Diag> {
        self.skip_blanks();
        let profile = scan::profile_for(&head.tag);
        if self.rest().starts_with("```") {
            let body = self.capture_fence(head, profile)?;
            let span = body.text_span;
            self.toks.push(Token { tok: Tok::BlockBody(Box::new(body)), span });
            return Ok(());
        }
        if self.peek() == Some('{') {
            let body = self.capture_brace(profile, &head.name(), head.at, false)?;
            let span = body.text_span;
            self.toks.push(Token { tok: Tok::BlockBody(Box::new(body)), span });
            return Ok(());
        }
        let shown = match &head.label {
            Some(l) => format!("@{} {l}", head.tag()),
            None => format!("@{}", head.tag()),
        };
        // Brace on the next line?
        if matches!(self.peek(), None | Some('\n')) || self.rest().starts_with("//") || self.rest().starts_with("/*") {
            let header_line = self.line;
            if let Some(target) = self.next_code_line_start() {
                let line = &self.src[target..];
                let head_span = self.span_of_mark(head.at, 1 + head.tag.len());
                if line.starts_with('{') {
                    return Err(Diag::new(
                        format!("the {{ that opens a block must be on the same line as @{}", head.tag()),
                        self.span_at(target, 1),
                    )
                    .note("the block starts here", head_span)
                    .hint(format!("move {{ to the end of line {header_line}")));
                }
                let starts_func = line.strip_prefix("func").is_some_and(|r| !r.chars().next().is_some_and(is_ident_continue));
                if starts_func {
                    return Err(Diag::new(format!("expected {{ or a ``` fence after {shown}"), head_span).hint(DECORATOR_HINT));
                }
            }
        }
        Err(Diag::new(format!("expected {{ or a ``` fence after {shown}"), self.span_here(1)))
    }

    /// Byte offset of the first non-blank char on the next line that isn't blank or a comment.
    fn next_code_line_start(&self) -> Option<usize> {
        let mut i = self.pos + self.rest().find('\n')? + 1;
        loop {
            let line_end = self.src[i..].find('\n').map(|k| i + k).unwrap_or(self.src.len());
            let line = &self.src[i..line_end];
            let trimmed = line.trim_start_matches([' ', '\t']);
            if !trimmed.is_empty() && !trimmed.starts_with("//") {
                return Some(i + (line.len() - trimmed.len()));
            }
            if line_end >= self.src.len() {
                return None;
            }
            i = line_end + 1;
        }
    }

    /// A brace-form body, `{` included; checks guards C1 and C2 (3.7). `is_extern`: an `extern`
    /// body, which has no fence form and is never a value (3.9).
    fn capture_brace(&mut self, profile: Profile, what: &str, at: Mark, is_extern: bool) -> Result<RawBody, Diag> {
        let open = self.span_here(1);
        self.bump();
        let body_start = self.pos;
        let body_mark = self.mark();
        let scanned = match scan::scan_braces(self.src, body_start, profile) {
            Ok(s) => s,
            Err(un) => {
                let mut d = Diag::new(format!("{what} is never closed"), self.span_of_mark(at, 1));
                if !is_extern {
                    d = d.hint(FENCE_HINT);
                }
                if let Some(off) = un.open_brace {
                    d = d.note("this { inside the block is still open", self.span_at(off, 1));
                }
                if let Some((off, name)) = un.open_construct {
                    d = d.note(format!("this {name} never closes"), self.span_at(off, 1));
                }
                return Err(d);
            }
        };
        let close = scanned.close;
        let text = &self.src[body_start..close];
        // C1: a multi-line body closes at a `}` that starts its line. Reported at the opening
        // line (DOCS 4 Errors), with a note at the `}`.
        let what_short = what.split(" '").next().unwrap_or(what);
        if text.contains('\n') {
            // A multi-line block's code starts on the line after its `{` (3.7), so its first line
            // dedents like the others. Checked first: it is the first mistake on the way down.
            let first = text.split('\n').next().unwrap_or("");
            let lead = first.len() - first.trim_start_matches([' ', '\t']).len();
            if !is_extern && !first.trim_matches([' ', '\t', '\r']).is_empty() {
                return Err(Diag::new("a multi-line block starts on the line after its {", self.span_at(body_start + lead, 1))
                    .hint("move this code to the next line, or write the whole block on one line"));
            }
            let line_start = self.src[..close].rfind('\n').map(|i| i + 1).unwrap_or(0);
            if !self.src[line_start..close].trim_matches([' ', '\t']).is_empty() {
                let d = Diag::new(format!("{what_short} closes at a }} that does not start its line"), self.span_of_mark(at, 1))
                    .note("the } that closes it", self.span_at(close, 1));
                // `    print(x)}`: the block's last line, with its } at the end.
                let ends_line = self.src[close + 1..].split('\n').next().is_some_and(|rest| rest.trim().is_empty());
                return Err(if is_extern {
                    d.hint("put the } that closes an extern block on its own line")
                } else if ends_line {
                    d.hint("put the } that ends the block on a line of its own")
                } else {
                    d.hint(FENCE_HINT)
                });
            }
        }
        self.advance_to(close);
        let text_span = self.span_from(body_mark);
        let close_span = self.span_here(1);
        self.bump();
        // C2: only blanks, a comment, or `) ] } , ;` may follow on the closing line.
        let line_rest = self.rest().split('\n').next().unwrap_or("");
        let after = line_rest.trim_start_matches([' ', '\t']);
        let ok = after.is_empty()
            || after.starts_with("//")
            || after.starts_with("/*")
            || after.starts_with([')', ']', '}', ',', ';']);
        if !ok {
            let d = Diag::new(format!("unexpected text after the }} that closes the {what_short}"), close_span);
            return Err(if is_extern {
                d.hint("an extern block is a statement: end the line after its }")
            } else {
                d.hint(format!(
                    "{FENCE_HINT}; to use a block value in an expression, put it in parentheses: ({} {{ 1 }}) + 2",
                    what_short.trim_end_matches(" block")
                ))
            });
        }
        Ok(RawBody {
            text: text.into(),
            text_span,
            open,
            close: close_span,
            delim: Delim::Brace,
            starts_in_code: scanned.starts_in_code,
        })
    }

    /// A fenced body: N >= 3 backticks, then every line up to a line holding exactly N backticks.
    fn capture_fence(&mut self, head: &Head, profile: Profile) -> Result<RawBody, Diag> {
        let n = self.rest().chars().take_while(|c| *c == '`').count();
        let open = self.span_here(n);
        self.bump_n(n);
        let line_rest = self.rest().split('\n').next().unwrap_or("");
        if !line_rest.trim_matches([' ', '\t']).is_empty() {
            return Err(Diag::new("nothing may follow the opening ``` fence on its line", self.span_here(1))
                .hint("the block's tag already names the language"));
        }
        self.advance_to(self.pos + line_rest.len());
        if self.peek().is_none() {
            return Err(Diag::new(format!("{} is never closed", head.name()), self.span_of_mark(head.at, 1)));
        }
        self.bump(); // the line break after the fence
        let body_mark = self.mark();
        let fence = "`".repeat(n);
        let mut line_start = self.pos;
        // A line that starts with the closing fence and goes on (`` ```) ``, a fenced block in an
        // expression): its offset and what follows the fence (4.2). The first whose rest starts
        // as text after a block does (`)`, `,`, a comment) wins over the first other one.
        let mut near: Option<(usize, &str)> = None;
        let mut likely = false;
        loop {
            if line_start >= self.src.len() {
                let mut d = Diag::new(format!("{} is never closed", head.name()), self.span_of_mark(head.at, 1)).note("the fence opens here", open);
                if let Some((at, after)) = near {
                    let span = self.span_at(at, n);
                    d = d.note(format!("this line starts with the closing {fence}, but more follows it"), span).hint(near_fence_hint(&fence, span.line, after));
                }
                return Err(d);
            }
            let line_end = self.src[line_start..].find('\n').map(|i| line_start + i).unwrap_or(self.src.len());
            let line = &self.src[line_start..line_end];
            let lead = line.len() - line.trim_start_matches([' ', '\t']).len();
            if let Some(after) = line.trim_matches([' ', '\t']).strip_prefix(&*fence).map(|a| a.trim_start_matches([' ', '\t'])) {
                // Exactly the fence's backticks: a longer run is another fence's, and a word
                // after them a Markdown fence's language in the code (```python).
                if !after.is_empty() && !after.starts_with('`') && !after.starts_with(char::is_alphabetic) {
                    let closes = after.starts_with([')', ']', '}', ',', ';', '.']) || after.starts_with("//") || after.starts_with("/*");
                    if near.is_none() || (closes && !likely) {
                        near = Some((line_start + lead, after));
                        likely = closes;
                    }
                }
            }
            if line.trim_matches([' ', '\t']) == fence {
                let text = &self.src[body_mark.pos..line_start];
                self.advance_to(line_start);
                let text_span = Span { hi: line_start as u32, ..self.span_from(body_mark) };
                let close_mark = self.mark();
                self.advance_to(line_end);
                let close = self.span_from(close_mark);
                return Ok(RawBody {
                    text: text.into(),
                    text_span,
                    open,
                    close,
                    delim: Delim::Fence,
                    starts_in_code: scan::line_states(text, profile),
                });
            }
            line_start = line_end + 1;
        }
    }

    /// After `extern`: a library string, optional `as NAME`, and `{` on the same line (3.9).
    fn extern_head(&mut self, kw: Mark) -> Result<(), Diag> {
        self.skip_blanks();
        let m = self.mark();
        let quote_next = matches!(self.peek_at(1), Some('"' | '\''));
        match self.peek() {
            Some('"' | '\'') => {
                self.string(StrKind::Plain, m)?;
                if let Some(Token { tok: Tok::FStr(_), span }) = self.toks.last() {
                    return Err(Diag::new("the library name can't have ${…} in it: V2 reads it before the script runs", *span));
                }
            }
            // extern r"/opt/x/libx.so" (16.2).
            Some('r') if quote_next => {
                self.bump();
                self.string(StrKind::Raw, m)?
            }
            Some('f' | 'b') if quote_next => {
                return Err(Diag::new("the library name must be a plain \"…\" or raw r\"…\" string", self.span_here(1)))
            }
            _ => return Err(Diag::new("expected a library name in quotes after extern, as in extern \"m\" { … }", self.span_here(1))),
        }
        self.skip_blanks();
        if self.rest().starts_with("as") && !self.rest()[2..].chars().next().is_some_and(is_ident_continue) {
            let am = self.mark();
            self.bump_n(2);
            self.push(Tok::Kw(Kw::As), am);
            self.skip_blanks();
            let nm = self.mark();
            if !self.peek().is_some_and(is_ident_start) {
                return Err(Diag::new("expected a name after `as`", self.span_here(1)));
            }
            self.eat_word();
            let name = &self.src[nm.pos..self.pos];
            if Kw::from_text(name).is_some() {
                return Err(Diag::new(format!("expected a name after `as`, found keyword `{name}`"), self.span_from(nm)));
            }
            self.push(Tok::Ident(intern(name)), nm);
            self.skip_blanks();
        }
        if self.peek() != Some('{') {
            return Err(Diag::new("expected { on the same line as extern", self.span_here(1)));
        }
        let body = self.capture_brace(Profile::CLike(Dialect::C), "extern block", kw, true)?;
        let span = body.text_span;
        self.toks.push(Token { tok: Tok::ExternBody(Box::new(body)), span });
        Ok(())
    }

    /// Python's floor division, `n // 2`: in V2 the rest of the line is a comment, so it would
    /// silently mean `n` (3.2). A comment that starts with a number and holds no words (`2`,
    /// `2)`, `2, 3)`, `2 - 1`, `2 == 3 {`), right after an operand (a name, a number, a call, an
    /// index, a member, parentheses) with at most one space on each side, is that habit; a result
    /// written after code (`print(x)    // 3`) or a remark (`// 3 retries`) is not. Its `n //= 2`
    /// is one too: in V2 that line holds only `n`, which is an error in any case (4.5).
    fn floor_division(&self, m: Mark) -> Option<Diag> {
        let prev = self.toks.last().filter(|t| t.span.line == m.line)?;
        let start = self.operand_start()?;
        let after = self.rest()[2..].split('\n').next().unwrap_or("");
        let left = &self.src[self.toks[start].span.lo as usize..prev.span.hi as usize];
        // An operand that starts its statement (`print(x) // 2`) has its value unused: the `//`
        // after it is a remark, not a division (in Python too it would compute nothing).
        // (In a `${…}` it starts no statement.)
        if (start == 0 && self.interp_depth == 0) || (start > 0 && matches!(self.toks[start - 1].tok, Tok::Newline | Tok::Semi | Tok::LBrace(_) | Tok::RBrace)) {
            let changed = matches!(prev.tok, Tok::Ident(_) | Tok::Op(Op::RBracket)) && after.strip_prefix('=').is_some_and(|r| !r.starts_with(['=', '>']));
            // A dict's key or an import's name, and what goes on with `.push(4)` on the next line, can have a remark there.
            let goes_on = matches!(self.stack.last(), Some((Open::Dict, _))) || self.next_line_starts_with_dot();
            return (changed && !goes_on).then(|| {
                Diag::new("`//=` starts a comment in V2, so this line doesn't divide", self.span_of_mark(m, 3))
                    .hint(format!("V2 divides rounding down with div(a, b), as in {left} = div({left}, …)"))
            });
        }
        let gap = &self.src[prev.span.hi as usize..m.pos];
        let text = after.strip_prefix(' ').unwrap_or(after).trim_end();
        let number_len = text.find(|c: char| !(c.is_ascii_digit() || c == '_' || c == '.')).unwrap_or(text.len());
        let number = &text[..number_len];
        let literal = matches!(prev.tok, Tok::Int(_) | Tok::Float(_));
        if !matches!(gap, "" | " ") || !number.starts_with(|c: char| c.is_ascii_digit()) || !goes_on_as_code(&text[number_len..], literal) {
            return None;
        }
        // An import divides nothing: `import { serve } from web // 80, 443`.
        let before = self.toks[..start].iter().rposition(|t| matches!(t.tok, Tok::Newline | Tok::Semi | Tok::LBrace(BraceKind::Body)));
        if matches!(self.toks[before.map_or(0, |i| i + 1)].tok, Tok::Kw(Kw::Import)) {
            return None;
        }
        Some(
            Diag::new(format!("`// {number}` starts a comment in V2, so this line doesn't divide"), self.span_of_mark(m, 2))
                .hint(format!("V2 divides rounding down with div(a, b), as in div({left}, {number})")),
        )
    }

    /// The first token of the operand that ends with the last token: a name or a number, with
    /// the calls, indexes and members chained to it (`len(xs)`, `xs[0]`, `d.n`), or a
    /// parenthesized expression; `None` when the last token ends no operand.
    fn operand_start(&self) -> Option<usize> {
        let toks = &self.toks;
        let mut i = toks.len().checked_sub(1)?;
        loop {
            match toks[i].tok {
                Tok::Op(Op::RParen | Op::RBracket) => {
                    let mut depth = 0i32;
                    loop {
                        match toks[i].tok {
                            Tok::Op(Op::RParen | Op::RBracket) => depth += 1,
                            Tok::Op(Op::LParen | Op::LBracket) => depth -= 1,
                            _ => {}
                        }
                        if depth == 0 {
                            break;
                        }
                        i = i.checked_sub(1)?;
                    }
                    // `len(xs)`, `xs[0]`, `f()(x)`: what is called or indexed is part of it.
                    if i > 0 && matches!(toks[i - 1].tok, Tok::Ident(_) | Tok::Op(Op::RParen | Op::RBracket)) {
                        i -= 1;
                        continue;
                    }
                }
                Tok::Ident(_) => {
                    if i >= 2 && matches!(toks[i - 1].tok, Tok::Op(Op::Dot | Op::QDot)) {
                        i -= 2;
                        continue;
                    }
                }
                Tok::Int(_) | Tok::Float(_) => {}
                _ => return None,
            }
            return Some(i);
        }
    }

    fn skip_blanks(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.bump();
        }
    }

    /// Move forward to byte offset `target`, keeping line and column right.
    fn advance_to(&mut self, target: usize) {
        while self.pos < target && self.bump().is_some() {}
    }

    /// A span of `len` chars at byte offset `offset` (at or after the current position, or
    /// anywhere: line and column are computed from the start of the text).
    fn span_at(&self, offset: usize, len: usize) -> Span {
        let before = &self.src[..offset];
        let line = before.matches('\n').count() as u32 + 1;
        let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let col = self.src[line_start..offset].chars().count() as u32 + 1;
        let hi: usize = offset + self.src[offset..].chars().take(len).map(char::len_utf8).sum::<usize>();
        Span { file: self.file, lo: offset as u32, hi: hi as u32, line, col }
    }

    fn span_of_mark(&self, m: Mark, len: usize) -> Span {
        let hi: usize = m.pos + self.src[m.pos..].chars().take(len).map(char::len_utf8).sum::<usize>();
        Span { file: self.file, lo: m.pos as u32, hi: hi as u32, line: m.line, col: m.col }
    }
}

/// A character as `unexpected character …` names it (3.2), with a hint for the ones that come
/// from copying code out of a web page, a chat or a word processor: invisible ones by code point,
/// look-alikes of a quote, a minus or a space with what to type instead, and an input method's
/// full-width forms with their ASCII ones.
pub fn shown_char(c: char) -> (String, Option<String>) {
    let code = format!("U+{:04X}", c as u32);
    let hint = |h: &str| Some(h.to_string());
    match c {
        '\u{00A0}' | '\u{2007}' | '\u{202F}' => (format!("{code} (a no-break space)"), hint("type a plain space instead")),
        '\u{3000}' => (format!("{code} (an ideographic space)"), hint("type a plain space instead")),
        '\u{1680}' | '\u{2000}'..='\u{2006}' | '\u{2008}'..='\u{200A}' | '\u{205F}' => (format!("{code} (a Unicode space)"), hint("type a plain space instead")),
        '\u{200B}'..='\u{200D}' | '\u{2060}' | '\u{FEFF}' => (format!("{code} (an invisible zero-width character)"), hint("delete it")),
        '\u{0000}' => (format!("{code} (a NUL byte)"), hint("is this a text file? V2 scripts are plain UTF-8 text")),
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => {
            (format!("'{c}' (a curly quote)"), hint("use a straight quote: \" or '"))
        }
        '\u{300C}'..='\u{300F}' => (format!("'{c}' (a corner quote)"), hint("use a straight quote: \" or '")),
        '\u{FF01}'..='\u{FF5E}' => {
            let ascii = full_width_run(&c.to_string());
            let name = if c == '\u{FF07}' { "a full-width apostrophe".to_string() } else { format!("a full-width '{ascii}'") };
            (format!("'{c}' ({name} from an input method)"), Some(format!("type {ascii} with the input method off")))
        }
        '\u{2010}'..='\u{2015}' | '\u{2212}' => (format!("'{c}' (a dash)"), hint("use a plain minus sign: -")),
        '\u{00D7}' | '\u{22C5}' | '\u{00B7}' => (format!("'{c}' (a multiplication sign)"), hint("multiply with *: 5 * 3")),
        '\u{00F7}' | '\u{2236}' => (format!("'{c}' (a division sign)"), hint("divide with /: 6 / 3")),
        '`' => ("'`'".to_string(), hint("V2 writes a template string as \"text ${x}\"")),
        // `copy con file` and old editors end a file with Ctrl+Z.
        '\u{001A}' => (format!("{code} (Ctrl+Z, an old end-of-file mark)"), hint("delete it: V2 files end where their text ends")),
        c if c.is_control() || matches!(c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}') => (code, None),
        c => (format!("'{c}'"), None),
    }
}

/// `19,99`, `1,500`, `1,000,000` where one number goes (`let preis = 19,99`, `sleep(0,5)`): the
/// number literals as written, a `,` with no space between each (2.4). Two int groups are a
/// decimal comma, written with a point; a first group of one to three digits that doesn't start
/// with 0, then groups of exactly three, may be thousands, so that hint names both readings (only
/// the thousands one past one comma). A float literal may be the last of those groups
/// (`1,234,567.89`), for the thousands reading alone. `None` for another run (`1,5,0`, `19,99.5`).
pub fn decimal_comma_hint(groups: &[&str]) -> Option<String> {
    let digits = |g: &str| !g.is_empty() && g.bytes().all(|c| c.is_ascii_digit());
    let int = |g: &str| !g.is_empty() && g.bytes().all(|c| c.is_ascii_digit() || c == b'_');
    let (&last, before) = groups.split_last()?;
    // `567.89`: a float's whole part is a group too; `0x1F` and `1e5` are no group.
    let (whole, point) = match last.split_once('.') {
        Some((whole, fraction)) if digits(fraction) => (whole, true),
        Some(_) => return None,
        None => (last, false),
    };
    if !before.iter().all(|g| int(g)) || !int(whole) {
        return None;
    }
    let thousands = match before {
        [first, rest @ ..] => first.len() <= 3 && digits(first) && !first.starts_with('0') && rest.iter().chain([&whole]).all(|g| g.len() == 3 && digits(g)),
        [] => false,
    };
    match groups {
        _ if thousands => {
            let decimal = match groups {
                [whole, fraction] if !point => format!(" (a decimal one has a point: {whole}.{})", match fraction.trim_end_matches('0') {
                    "" => "0",
                    f => f,
                }),
                _ => String::new(),
            };
            Some(format!("numbers are written without thousands commas: {} or {}{decimal}", groups.concat(), groups.join("_")))
        }
        _ if point => None,
        [whole, fraction] => Some(format!("decimal numbers use a point: write {whole}.{fraction}, not {whole},{fraction}")),
        _ => None,
    }
}

/// `sleep(0,5)`, `len(1,234,567.89)`: `decimal_comma_hint` for a call's arguments, of the first run
/// of number literals with a `,` and no space between each that it takes as one number.
pub fn decimal_comma_args(sm: &SourceMap, args: &[Arg]) -> Option<String> {
    let literal = |arg: &Arg| match arg {
        Arg::Pos(x @ Expr { kind: ExprKind::Int(_) | ExprKind::Float(_), .. }) => sm.file(x.span.file).text.get(x.span.lo as usize..x.span.hi as usize).map(|s| (x.span, s)),
        _ => None,
    };
    // Each run of such literals, as written.
    let mut k = 0;
    while k < args.len() {
        let mut groups = Vec::new();
        while let Some((span, s)) = literal(&args[k]) {
            groups.push(s);
            let joined = args.get(k + 1).and_then(literal).is_some_and(|(next, _)| sm.file(span.file).text.get(span.hi as usize..next.lo as usize) == Some(","));
            if !joined {
                break;
            }
            k += 1;
        }
        let hint = decimal_comma_hint(&groups);
        if hint.is_some() {
            return hint;
        }
        k += 1;
    }
    None
}

/// The ASCII form of the full-width forms (U+FF01 to U+FF5E) that start `text`: `１２` is `12`
/// (3.2). Empty when it starts with none.
fn full_width_run(text: &str) -> String {
    text.chars().map_while(|c| matches!(c, '\u{FF01}'..='\u{FF5E}').then(|| char::from_u32(c as u32 - 0xFEE0)).flatten()).collect()
}

/// `_` only between two digits (3.4).
fn check_underscores(digits: &str) -> Result<(), &'static str> {
    if digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") {
        return Err("`_` in a number must sit between two digits");
    }
    Ok(())
}

/// Decode validated escapes in a raw string part.
pub(super) fn decode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('0') => out.push('\0'),
            Some('x') => {
                let h: String = chars.by_ref().take(2).collect();
                out.push(char::from(u8::from_str_radix(&h, 16).unwrap_or(0)));
            }
            Some('u') => {
                let h: String = chars.by_ref().skip(1).take_while(|c| *c != '}').collect();
                out.push(u32::from_str_radix(&h, 16).ok().and_then(char::from_u32).unwrap_or('\u{fffd}'));
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_float_with_a_long_exponent_reads_as_written_short() {
        // 10.7: Rust's parser stops reading an exponent at 655,360; each number here, written with
        // as many digits as its exponent offsets, is the same number written short.
        let zeros = |n: usize| "0".repeat(n);
        for n in [655_359, 655_360, 655_361, 1_000_000] {
            assert_eq!(parse_float(&format!("1{}e-{n}", zeros(n))), Ok(1.0), "{n}");
            assert_eq!(parse_float(&format!("-0.{}25e{}", zeros(n), n + 1)), Ok(-2.5), "{n}");
            assert_eq!(parse_float(&format!("1{}E-{}", zeros(n), n - 2)), Ok(100.0), "{n}");
        }
        // Past the 800 digits kept, a nonzero digit still rounds: 1 + 2^-53 is halfway between
        // 1.0 and the next float (half to even gives 1.0); a 1 far after it rounds up.
        let half = "100000000000000011102230246251565404236316680908203125";
        for (tail, want) in [("", "1.0"), ("1", "1.0000000000000002")] {
            let digits = format!("{half}{}{tail}{}", zeros(900), zeros(700_000));
            let e = digits.len() - 1;
            let short = format!("1.{}{}{tail}", &half[1..], zeros(900));
            assert_eq!(parse_float(&format!("{digits}e-{e}")), short.parse::<f64>(), "{tail:?}");
            assert_eq!(format!("{:?}", parse_float(&format!("{digits}e-{e}")).unwrap()), want);
        }
        // Past any float, under the least one, zero digits, signs, and what isn't a number.
        assert_eq!(parse_float(&format!("1e{}", 700_000)), Ok(f64::INFINITY));
        assert_eq!(parse_float(&format!("-1e{}", 700_000)), Ok(f64::NEG_INFINITY));
        assert_eq!(parse_float("1e-700000").map(|x| x.to_bits()), Ok(0));
        assert_eq!(parse_float("-1e-700000").map(|x| x.to_bits()), Ok((-0.0f64).to_bits()));
        assert_eq!(parse_float("0.000e99999999999999999999"), Ok(0.0));
        assert_eq!(parse_float("+5e99999999999999999999"), Ok(f64::INFINITY));
        for bad in ["e700000", ".e700000", "1e", "1e+", "1x5e700000", "1e70000x0", "--1e700000"] {
            assert!(parse_float(bad).is_err(), "{bad}");
        }
        for plain in ["1.5", "inf", "-NaN", "2e10", ".5", "1."] {
            assert_eq!(parse_float(plain).map(f64::to_bits), plain.parse::<f64>().map(f64::to_bits), "{plain}");
        }
    }
    use std::path::PathBuf;

    fn lex_str(src: &str) -> Result<Vec<Tok>, String> {
        let mut sm = SourceMap::new();
        let id = sm.add(PathBuf::from("t.v2"), "t.v2".into(), src);
        lex(&sm, id).map(|ts| ts.into_iter().map(|t| t.tok).collect()).map_err(|d| d.message)
    }

    fn kinds(src: &str) -> String {
        let toks = lex_str(src).unwrap();
        toks.iter()
            .map(|t| match t {
                Tok::Int(n) => format!("{n}"),
                Tok::Float(x) => format!("{x:?}"),
                Tok::Str(s) => format!("{s:?}"),
                Tok::Bytes(b) => format!("b{b:?}"),
                Tok::FStr(_) => "F".into(),
                Tok::Ident(n) => n.to_string(),
                Tok::Kw(k) => k.as_str().to_uppercase(),
                Tok::Op(o) => o.as_str().into(),
                Tok::LBrace(BraceKind::Body) => "{B".into(),
                Tok::LBrace(BraceKind::Dict) => "{D".into(),
                Tok::RBrace => "}".into(),
                Tok::DirImport => "@import".into(),
                Tok::DirExport => "@export".into(),
                Tok::AtTag(t) => format!("@{t}"),
                Tok::BlockHead { tag, label: Some((l, _)) } => format!("HEAD({tag},{l})"),
                Tok::BlockHead { tag, label: None } => format!("HEAD({tag})"),
                Tok::BlockBody(b) => format!("BODY({:?})", &*b.text),
                Tok::ExternBody(b) => format!("EXTERN({:?})", &*b.text),
                Tok::Newline => "NL".into(),
                Tok::Semi => ";".into(),
                Tok::Eof => "EOF".into(),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn err(src: &str) -> String {
        lex_str(src).unwrap_err()
    }

    /// Message, line and column of a lexer error.
    fn err_at(src: &str) -> (String, u32, u32) {
        let mut sm = SourceMap::new();
        let id = sm.add(PathBuf::from("t.v2"), "t.v2".into(), src);
        let d = lex(&sm, id).unwrap_err();
        let (line, col) = sm.line_col(id, d.span.lo);
        assert_eq!((line, col), (d.span.line, d.span.col), "span lo must match its line/col");
        (d.message, d.span.line, d.span.col)
    }

    #[test]
    fn review_regressions() {
        let dedent = "indented less than the closing \"\"\", or with different tabs/spaces".to_string();
        // Line breaks inside a multi-line ${…} count toward the reported line.
        assert_eq!(err_at("print(\"\"\"\n  ${1 +\n  2}\n  ok\n bad\n  \"\"\")"), (dedent.clone(), 5, 1));
        // A line that starts with ${ at column 1 is still checked against the closing indentation.
        assert_eq!(err_at("print(\"\"\"\n  a\n${1}\n  \"\"\")"), (dedent.clone(), 3, 1));
        assert_eq!(err_at("print(\"\"\"\n  ${1}\n${2}\n  \"\"\")"), (dedent, 3, 1));
        // ...and passes when the closing quotes aren't indented.
        assert!(lex_str("print(\"\"\"\n${1}\n${2}\n\"\"\")").is_ok());
        // "unterminated string" points at the quote, not the prefix.
        assert_eq!(err_at("print(\"abc\n"), ("unterminated string".into(), 1, 7));
        assert_eq!(err_at("print(r'abc"), ("unterminated string".into(), 1, 8));
        // Deeply nested f-strings stop with an error instead of overflowing the stack. V2 lexes
        // on its 256 MiB interpreter thread; test threads are small, so give this one room too.
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                let deep = format!("print({}1{})", "\"${".repeat(300), "}\"".repeat(300));
                assert_eq!(err(&deep), "nested too deeply");
                let ok = format!("print({}1{})", "\"${".repeat(200), "}\"".repeat(200));
                assert!(lex_str(&ok).is_ok());
            })
            .unwrap()
            .join()
            .unwrap();
    }

    fn string_value(src: &str) -> String {
        match &lex_str(src).unwrap()[0] {
            Tok::Str(s) => s.to_string(),
            other => panic!("not a string: {other:?}"),
        }
    }

    #[test]
    fn statements_and_newlines() {
        assert_eq!(kinds("let a = 1\nlet b = 2; let c = 3"), "LET a = 1 NL LET b = 2 ; LET c = 3 EOF");
        // A line ending in an operator continues; open brackets continue.
        assert_eq!(kinds("let t = a +\n  b"), "LET t = a + b EOF");
        assert_eq!(kinds("f(\n1,\n2\n)"), "f ( 1 , 2 ) EOF");
        // A next line starting with `.` or `?.` continues; `..` doesn't.
        assert_eq!(kinds("xs\n  .len()"), "xs . len ( ) EOF");
        assert_eq!(kinds("xs\n // c\n ?.a"), "xs ?. a EOF");
        assert_eq!(kinds("a\n..b"), "a NL .. b EOF");
        // Runs of line breaks collapse; none before the first token.
        assert_eq!(kinds("\n\na\n\n\nb\n"), "a NL b NL EOF");
    }

    /// The DOCS 3.1 example lexes into exactly its six statements.
    #[test]
    fn docs_3_1_example() {
        let src = r#"// line comment
/* block comment */

let a = 1
let b = 2; let c = 3        // `;` is optional; use it to put statements on one line

let total = a +
            b +             // a line ending in an operator continues
            c
let names = [
    "ada",                  // open brackets continue across lines
    "grace",
]
let n = names
    .filter(s => s.starts_with("a"))   // a line starting with `.` continues
    .len()
"#;
        let toks = lex_str(src).unwrap();
        let separators = toks.iter().filter(|t| matches!(t, Tok::Newline | Tok::Semi)).count();
        let lets = toks.iter().filter(|t| matches!(t, Tok::Kw(Kw::Let))).count();
        assert_eq!(lets, 6);
        // One separator after each of the six statements (the last line ends with a newline).
        assert_eq!(separators, 6);
        assert_eq!(
            kinds("let total = a +\n            b +\n            c"),
            "LET total = a + b + c EOF"
        );
    }

    #[test]
    fn block_heads_and_bodies() {
        assert_eq!(kinds("@py { x }"), r#"HEAD(py) BODY(" x ") EOF"#);
        assert_eq!(kinds("@py stats {\n  x\n}\nprint(1)"), r#"HEAD(py,stats) BODY("\n  x\n") NL print ( 1 ) EOF"#);
        assert_eq!(
            kinds("let v = @py(nums, k: 3) { sum(nums) }"),
            r#"LET v = HEAD(py) ( nums , k : 3 ) BODY(" sum(nums) ") EOF"#
        );
        // Args may span lines; the `{` goes after their `)`.
        assert_eq!(kinds("@py(\n  a,\n  b\n) { x }"), r#"HEAD(py) ( a , b ) BODY(" x ") EOF"#);
        assert_eq!(kinds("@py stats{ x }"), r#"HEAD(py,stats) BODY(" x ") EOF"#);
        // Fence form: nothing inside is scanned for its end.
        assert_eq!(kinds("@py ```\nx = '{'\n```\nprint(1)"), r#"HEAD(py) BODY("x = '{'\n") NL print ( 1 ) EOF"#);
        // Block values inside calls end at `,` and `)` (C2 allows them).
        assert_eq!(kinds("f(@py { 1 }, 2)"), r#"f ( HEAD(py) BODY(" 1 ") , 2 ) EOF"#);
        // Selectors and directives.
        assert_eq!(kinds("@import { a } from @py.stats"), "@import {D a } FROM @py . stats EOF");
        assert_eq!(kinds("@import py.numpy as np"), "@import py . numpy AS np EOF");
        // V2's `import` lexes its list and selector as `@import` did (11.8).
        assert_eq!(kinds("import { a } from @py.stats"), "IMPORT {D a } FROM @py . stats EOF");
        assert_eq!(kinds("import @py.stats as s"), "IMPORT @py . stats AS s EOF");
        assert_eq!(kinds("import py.numpy as np"), "IMPORT py . numpy AS np EOF");
        // `@exporter` is not the `@export` directive: it is a block head (with no body here).
        assert_eq!(err("@exporter"), "expected { or a ``` fence after @exporter");
        assert_eq!(err("@import { x } from js.@scope/pkg"), "a package name that starts with @ goes in quotes: js.\"@scope/pkg\"");
        assert_eq!(err("import { x } from js.@scope/pkg"), "a package name that starts with @ goes in quotes: js.\"@scope/pkg\"");
    }

    #[test]
    fn extern_bodies() {
        assert_eq!(
            kinds("extern \"m\" as m { double cos(double x); }"),
            r#"EXTERN "m" AS m EXTERN(" double cos(double x); ") EOF"#
        );
        assert_eq!(kinds("extern 'c' {\n  int puts(const char* s); // }\n}"), "EXTERN \"c\" EXTERN(\"\\n  int puts(const char* s); // }\\n\") EOF");
        assert_eq!(err("extern \"m\"\n{ }"), "expected { on the same line as extern");
        assert_eq!(err("extern m {}"), "expected a library name in quotes after extern, as in extern \"m\" { … }");
        assert_eq!(err("extern \"m\" {\n int f(); }"), "extern block closes at a } that does not start its line");
        assert_eq!(kinds("h.extern"), "h . extern EOF");
        assert_eq!(kinds("{extern: 1, extern : 2}"), "{D extern : 1 , extern : 2 } EOF");
    }

    #[test]
    fn block_errors() {
        assert_eq!(err("@py\n{ x }"), "the { that opens a block must be on the same line as @py");
        assert_eq!(err("@py stats"), "expected { or a ``` fence after @py stats");
        assert_eq!(err("@memo\nfunc f() {}"), "expected { or a ``` fence after @memo");
        assert_eq!(err("@ {"), "expected a language tag after @");
        assert_eq!(err("@py for { }"), "a block label can't be the keyword `for`");
        // Labels are names, never strings (3.7).
        for src in ["@py \"\" { }", "@py \"odd name\" { }", "@py 'stats' { }", "let x = @js \"a\"(n: 1) { n }"] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.hint.as_deref()), ("a block label can't be a string", Some(LABEL_HINT)), "{src}");
        }
        let d = diag("@py \"odd name\" { }");
        assert_eq!((d.span.col, d.span.hi - d.span.lo), (5, 10), "the whole string");
        assert_eq!(err("@py {\n x }"), "@py block closes at a } that does not start its line");
        // Code after the `{` too: that is the first mistake, so it is the one reported (3.7).
        assert_eq!(err("print(@py { import json\n    json.dumps([1]) })"), "a multi-line block starts on the line after its {");
        assert_eq!(err("@py { 1 } + 2"), "unexpected text after the } that closes the @py block");
        assert_eq!(err("@py ```python\n```"), "nothing may follow the opening ``` fence on its line");
        assert_eq!(err("@py stats ```\nx\n"), "@py block 'stats' is never closed");
    }

    #[test]
    fn review_0_4_regressions() {
        // A decorator on the same line as func, or before it with a comment between.
        assert_eq!(err("@memo func f() {}"), "expected { or a ``` fence after @memo");
        assert_eq!(err("@memo\n// note\nfunc f() {}"), "expected { or a ``` fence after @memo");
        let d = diag("@memo func f() {}");
        assert!(d.hint.as_deref().unwrap_or("").contains("no decorators"));
        // Messages print canonical tags; C1 points at the opening line with a note at the `}`.
        let (msg, line, col) = err_at("let x = 1\n@python stats {\n  x = 1 }");
        assert_eq!((msg.as_str(), line, col), ("@py block closes at a } that does not start its line", 2, 1));
        assert_eq!(err("@javascript\n{ 1 }"), "the { that opens a block must be on the same line as @js");
        // extern: raw-string paths (`\l` is no escape in one), no fence advice, no keyword alias.
        assert!(lex_str("extern r\"/opt/my\\libs/libx.so\" { int f(void); }").is_ok());
        assert_eq!(err("extern b\"m\" { }"), "the library name must be a plain \"…\" or raw r\"…\" string");
        assert_eq!(err("extern \"lib${n}\" { }"), "the library name can't have ${…} in it: V2 reads it before the script runs");
        assert_eq!(err("extern \"m\" as for { }"), "expected a name after `as`, found keyword `for`");
        let d = diag("extern \"m\" {\n  double cos(double x); }");
        assert!(!d.hint.as_deref().unwrap_or("").contains("fence"), "extern has no fence form");
        let d = diag("extern \"m\" { double cos(double x); } junk");
        assert!(!d.hint.as_deref().unwrap_or("").contains("parentheses"));
    }

    #[test]
    fn unterminated_block_points_at_the_at_with_notes() {
        let d = diag("print(1)\n\n@py {\n    d = {\n    s = \"\"\"\n");
        assert_eq!(d.message, "@py block is never closed");
        assert_eq!((d.span.line, d.span.col), (3, 1));
        let notes: Vec<&str> = d.notes.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(notes, vec!["this { inside the block is still open", "this string never closes"]);
        assert!(d.hint.as_deref().unwrap_or("").contains("fence form"));
    }

    #[test]
    fn a_fence_closed_with_more_on_its_line_is_pointed_at() {
        // Round 23, 4.2: `` ```) `` doesn't close a fence; the never-closed error points at the
        // first line that starts with the closing backticks and goes on, and says what to move.
        let d = diag("t(() => @js ```\n    \"a{\"\n  ```)\nprint(1)\n```), 2\n");
        assert_eq!(d.message, "@js block is never closed");
        let notes: Vec<(&str, u32, u32)> = d.notes.iter().map(|(t, s)| (t.as_str(), s.line, s.col)).collect();
        assert_eq!(notes, [("the fence opens here", 1, 13), ("this line starts with the closing ```, but more follows it", 3, 3)]);
        assert_eq!(d.hint.as_deref(), Some("the closing ``` on line 3 must stand alone on its line: put what follows it (the ')') on the next line"));
        let hint = |src: &str| diag(src).hint;
        assert_eq!(hint("let xs = [@py ```\n    \"a{\"\n```, 2]\n").as_deref(), Some("the closing ``` on line 3 must stand alone on its line: put what follows it (the ', 2]') on the next line"));
        assert_eq!(hint("let v = @py ```\n    1\n```  // trailing comment\n").as_deref(), Some("the closing ``` on line 3 must stand alone on its line: put what follows it (the comment) on the next line"));
        assert_eq!(hint("@py ````\n````.strip() + another_long_name\n").as_deref(), Some("the closing ```` on line 2 must stand alone on its line: put what follows it (the '.strip() + another_l…') on the next line"));
        // The review: what can't be seen is named by its code point, and what acts on a terminal
        // or reorders the line is escaped.
        assert_eq!(hint("print(@js ```\n    1\n```\u{a0}\n").as_deref(), Some("the closing ``` on line 3 must stand alone on its line, but U+00A0 (a no-break space) follows it: delete that"));
        assert_eq!(hint("print(@js ```\n    1\n```\u{200b})\n").as_deref(), Some("the closing ``` on line 3 must stand alone on its line, but U+200B (an invisible zero-width character) follows it: delete that, and put what follows it on the next line"));
        assert_eq!(hint("print(@py ```\n    1\n```\u{1b}[31mred)\n").as_deref(), Some("the closing ``` on line 3 must stand alone on its line, but U+001B follows it: delete that, and put what follows it on the next line"));
        assert_eq!(hint("print(@py ```\n    1\n```)\u{202e}abc\u{1b}\n").as_deref(), Some("the closing ``` on line 3 must stand alone on its line: put what follows it (the ')\\u{202e}abc\\u{1b}') on the next line"));
        // A word after the backticks is a Markdown fence's language in the code (```python):
        // passed over; and a line whose rest starts as text after a block does wins.
        assert_eq!(hint("let d = @py ```\n    s = \"\"\"\n```python\n\"\"\"\n").as_deref(), None);
        assert_eq!(hint("print(@py ```\n``` # note\n```python\n```)\n").as_deref(), Some("the closing ``` on line 4 must stand alone on its line: put what follows it (the ')') on the next line"));
        assert_eq!(hint("print(@py ```\n``` # note\n").as_deref(), Some("the closing ``` on line 2 must stand alone on its line: put what follows it (the '# note') on the next line"));
        // Only exactly the fence's backticks: a longer or shorter run, or text before them, is
        // code of the block.
        for src in ["@py ```\n````)\n", "@py ````\n```)\n", "@py ```\nx = ```)\n", "@py ```\nx\n"] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.notes.len(), d.hint.as_deref()), ("@py block is never closed", 1, None), "{src}");
        }
    }

    #[test]
    fn braces_body_or_dict() {
        assert_eq!(kinds("if x {\n}"), "IF x {B NL } EOF");
        assert_eq!(kinds("let d = {a: 1}"), "LET d = {D a : 1 } EOF");
        assert_eq!(kinds("if a {\n} else {\n}"), "IF a {B NL } ELSE {B NL } EOF");
        assert_eq!(kinds("f({})"), "f ( {D } ) EOF");
        assert_eq!(kinds("for k, v in {a: 1} {}"), "FOR k , v IN {D a : 1 } {B } EOF");
        // After a line break a `{` is a dict brace (the parser then asks for the body `{`).
        assert_eq!(kinds("if x\n{}"), "IF x NL {D } EOF");
        // `=> {` always starts a function body (3.3), so its line breaks end statements.
        assert_eq!(kinds("x => {\nx\n}"), "x => {B NL x NL } EOF");
        assert_eq!(kinds("x => ({a: 1})"), "x => ( {D a : 1 } ) EOF");
    }

    #[test]
    fn bracket_errors() {
        assert_eq!(err("f(1]"), "found `]` but `(` opened at 1:2 is still open");
        assert_eq!(err("f(1"), "`(` is never closed");
        assert_eq!(err("x)"), "unmatched `)`");
    }

    /// An error's message, its place (line, column) and its hint.
    fn told(src: &str) -> (String, (u32, u32), Option<String>) {
        let d = diag(src);
        (d.message, (d.span.line, d.span.col), d.hint)
    }

    #[test]
    fn a_missing_brace_is_told_where_it_is_missing() {
        // 3.3: the `}` that closes nothing is told only where nothing before it is wrong.
        let line_end = "expected {, found end of line";
        for (src, message, place) in [
            ("let x = 3\nif x > 2\n    print(1)\n}\n", line_end, (2, 9)),
            ("func area(w, h)\n    let a = w * h\n    if a > 3 {\n        print(a)\n    }\n}\n", line_end, (1, 16)),
            ("try {\n    f()\n} catch e\n    print(e)\n}\n", line_end, (3, 10)),
            ("if x {\n    f()\n} else\n    g()\n}\n", line_end, (3, 7)),
            ("func f(x) {\n    while x > 2\n        x -= 1\n    }\n    return x\n}\n", line_end, (2, 16)),
            ("print(\"a\" \"b\"))", "expected `,` or `)`, found string", (1, 11)),
        ] {
            let (m, at, _) = told(src);
            assert_eq!((m.as_str(), at), (message, place), "{src}");
        }
        for (src, place) in [
            ("func f(x) {\n    return x\n}\n}\nprint(f(3))\n", (4, 1)),
            // The mistake after the bracket isn't the first.
            ("print(1)\n}\nlet 5\n", (2, 1)),
            // What the tokens before it leave open could go on.
            ("try {\n    f()\n}\n}\ncatch e {\n}\n", (4, 1)),
            ("let x = 1 +\n}\n", (2, 1)),
            // The names would be read as a module's.
            ("import a, b } from c\n", (1, 13)),
        ] {
            assert_eq!(told(src), ("unmatched `}`".into(), place, None), "{src}");
        }
        assert_eq!(err("if (x > 2)) {\n}"), "unmatched `)`");
        // In a call's `( )` or a list's `[ ]` the `}` too many meets that bracket. It is told, unless a `{` is missing before it.
        for (src, message, place) in [
            ("let ys = xs.map(x => {\n    if x > 1\n        print(x)\n    }\n    return x\n})\n", line_end, (2, 13)),
            ("parallel(names, name => {\n    for i in 0..3\n        print(i)\n    }\n}, workers: 2)\n", line_end, (2, 18)),
            ("let fs = [\n    x => {\n        while x > 2\n            x -= 1\n        }\n    }\n]\n", line_end, (3, 20)),
            ("xs.map(x => {\n    print(x\n    let y = 2\n})\n", "found `}` but `(` opened at 2:10 is still open", (4, 1)),
            ("xs.map(x => {\n    let 5\n    print(x\n})\n", "found `}` but `(` opened at 3:10 is still open", (4, 1)),
            ("print(max(1, 2}\n", "found `}` but `(` opened at 1:10 is still open", (1, 15)),
        ] {
            let (m, at, _) = told(src);
            assert_eq!((m.as_str(), at), (message, place), "{src}");
        }
        // A block that a missing or extra brace of its own ended early: where that was.
        let early = |src: &str| diag(src).notes.into_iter().map(|(text, at)| (text, at.line, at.col)).collect::<Vec<_>>();
        assert_eq!(early("@js m {\n    function f() {\n        return 1\n    }\n    }\n    @export { f }\n}\n"), [("the @js block ended here".to_string(), 5, 5), ("this `}` closes nothing".to_string(), 7, 1)]);
        assert_eq!(early("let r = @go {\n    func half(n int) int\n        return n / 2\n    }\n    func evens(n int) []int {\n    }\n}\n"), [("the @go block ended here".to_string(), 4, 5), ("this `}` closes nothing".to_string(), 7, 1)]);
        assert_eq!(early("@js m {\n    let a = 1\n}\nif x > 2\n    print(1)\n}\n"), [("this `}` closes nothing".to_string(), 6, 1)]);
    }

    /// A program's first error, the lexer's or else the parser's.
    fn first_error(src: &str) -> Option<Diag> {
        let mut sm = SourceMap::new();
        let id = sm.add(PathBuf::from("t.v2"), "t.v2".into(), src);
        lex(&sm, id).and_then(|toks| super::super::parser::parse_program(&sm, toks)).err()
    }

    /// An error in one line: its place and message, its notes with their places, its hint.
    fn shown(src: &str) -> String {
        let d = diag(src);
        let notes: String = d.notes.iter().map(|(text, at)| format!("; {text} {}:{}", at.line, at.col)).collect();
        let hint = d.hint.map_or(String::new(), |h| format!("; hint: {h}"));
        format!("{}:{} {}{notes}{hint}", d.span.line, d.span.col, d.message)
    }

    #[test]
    fn a_bracket_too_many_is_named_and_gets_no_other_hint() {
        // 3.3: these lines declare one name and make no tuple.
        for (src, want) in [
            ("let r = max(len(\"ab\")), 3)", "1:23 expected end of line, found `,`; this `)` closes nothing 1:26"),
            ("let config = {\n    server: {host: \"x\", port: 80}},\n    db: {url: \"y\"}\n}", "2:35 expected end of line, found `,`; this `}` closes nothing 4:1"),
            ("const r = max(\n    len(\"ab\")),\n    3\n)", "2:15 expected end of line, found `,`; this `)` closes nothing 4:1"),
            ("let xs = [3, 1]\nxs.sort((a, b)) => b - a)", "2:11 expected `)`, found `,`; this `)` closes nothing 2:25"),
            ("print(len(\"ab\")), 3)", "1:17 expected end of line, found `,`; this `)` closes nothing 1:20"),
            // The opening one is missing.
            ("show() => twice(-1))", "1:8 expected end of line, found `=>`; this `)` closes nothing 1:20"),
            ("func f() {\n    if x {\n        g()\n    }} else {\n        h()\n    }\n}", "4:8 expected end of line, found keyword `else`; this `}` closes nothing 7:1"),
            // After a function's parameters it is all that is wrong, unless a line before has a mistake too.
            ("let add = (a, b)) => a + b", "1:17 unmatched `)`"),
            ("let one = ()) => 1", "1:13 unmatched `)`"),
            ("let t = 1, 2\nlet add = (a, b)) => a + b", "1:10 expected end of line, found `,`; this `)` closes nothing 2:17; hint: V2 declares one name per let: let a = 1, then let b = 2 (or one list, let ab = [1, 2])"),
        ] {
            assert_eq!(shown(src), want, "{src}");
        }
        // A hint about the code before another bracket stays: here `one list` puts back the `[`.
        let one_name = "hint: V2 declares one name per let: let a = 1, then let b = 2 (or one list, let ab = [1, 2])";
        for (src, error, hint) in [
            ("let primes = 2, 3, 5, 7]", "1:15 expected end of line, found `,`; this `]` closes nothing 1:24", one_name),
            ("let xs = {a: 1}, {a: 2}]", "1:16 expected end of line, found `,`; this `]` closes nothing 1:24", one_name),
            ("let a = 1, b = 2\n}", "1:10 expected end of line, found `,`; this `}` closes nothing 2:1", one_name),
            ("let a = f(1), b = 2\n}", "1:13 expected end of line, found `,`; this `}` closes nothing 2:1", one_name),
            ("let t = (1, 2))", "1:11 expected `)`, found `,`; this `)` closes nothing 1:15", "hint: V2 has no tuples: write a list, as in [1, 2]"),
            ("print\"x\")", "1:6 expected end of line, found string; this `)` closes nothing 1:9", "hint: print is a function in V2: print(\"hello\")"),
        ] {
            assert_eq!(shown(src), format!("{error}; {hint}"), "{src}");
        }
    }

    #[test]
    fn the_rest_of_a_block_that_ended_early_gets_no_hint() {
        // 3.3: V2 reads it as its own code, so a hint would have right C or Python rewritten.
        for (src, want) in [
            // The first statement after it, with the code at the first column.
            ("@js {\nfunction f(n)\n    return n\n}\nfunction g(n) { return n }\n}", "5:10 expected end of line, found name `g`; the @js block ended here 4:1; this `}` closes nothing 6:1"),
            ("extern \"m\" as m {\nstruct p { int x; };\n}\ndouble cos(double x);\n}", "4:8 expected end of line, found name `cos`; the extern ended here 3:1; this `}` closes nothing 5:1"),
            // A later one: the `}` stands further in, or an `@export` comes after it.
            ("@js {\n    if (x)\n        f()\n    }\n    f()\n    var a = 1\n}", "6:9 expected end of line, found name `a`; the @js block ended here 4:5; this `}` closes nothing 7:1"),
            ("@js m {\nfunction f(n)\n    return n\n}\nf(1)\nvar a = 1\n@export { f }\n}", "6:5 expected end of line, found name `a`; the @js block ended here 4:1; this `}` closes nothing 8:1"),
            ("@js {\n    function f(n) {\n        return n\n    }\n}\n    function g(n) { return n }\n}", "6:14 expected end of line, found name `g`; the @js block ended here 5:1; this `}` closes nothing 7:1"),
            ("@js m {\n    if (x)\n        f()\n    }\n    @export { f }\n}", "5:5 @export is only valid inside an embedded block; the @js block ended here 4:5; this `}` closes nothing 6:1"),
            // Nothing is in it, or a remark that Python doesn't take for one.
            ("@py { // }\n    import sys\n}", "2:12 only a package selector (py.name, js.name) can be imported as a whole module; the @py block ended here 1:10; this `}` closes nothing 3:1"),
            ("@py {}\n    def double(x):\n        return x * 2\n}", "2:9 expected end of line, found name `double`; the @py block ended here 1:6; this `}` closes nothing 4:1"),
        ] {
            assert_eq!(shown(src), want, "{src}");
        }
        // After a whole block the code is V2's.
        for (src, want) in [
            ("@js m {\n    let a = 1\n}\nlet x = 3\nif x > 2 and x < 5 {\n}\n}", "5:10 expected {, found name `and`; this `}` closes nothing 7:1; hint: V2 writes and, or and not as &&, || and !"),
            ("@js { f() }\nif x > 2 and x < 5 {\n}\n}", "2:10 expected {, found name `and`; this `}` closes nothing 4:1; hint: V2 writes and, or and not as &&, || and !"),
            // Also in the first statement after it, where the block's code stands further in.
            ("let n = @py {\n    1\n}\n\nif n > 5:\n    print(n)\n}", "5:9 expected {, found `:`; this `}` closes nothing 7:1; hint: V2 puts a block in { }, not after a colon: if x > 1 { ... }"),
            ("extern \"m\" as m {\n    double cos(double x);\n}\nprint\"done\")", "4:6 expected end of line, found string; this `)` closes nothing 4:12; hint: print is a function in V2: print(\"hello\")"),
        ] {
            assert_eq!(shown(src), want, "{src}");
        }
    }

    #[test]
    fn an_export_after_a_brace_too_many_isnt_missing() {
        // 3.3: the block's `@export` is there, after the `}` that ended the block early.
        let block = "@c t {\n    @import { say } from v2\n    void hello(int n)\n        if (n) {\n            say(\"[1]\");\n        }\n    }\n    @export { hello }\n}";
        assert_eq!(shown(block), "8:5 @export is only valid inside an embedded block; the @c block ended here 7:5; this `}` closes nothing 9:1");
        let none = "a compiled block without @export runs as a program and can't @import";
        let hint = "hint: export a function from this block, or call the other language from V2 code";
        assert_eq!(shown("@c t {\n    @import { say } from v2\n}\n}"), format!("2:5 {none}; this `}}` closes nothing 4:1; {hint}"));
    }

    #[test]
    fn a_catch_after_a_brace_too_many_isnt_missing() {
        // 3.3: the try has its catch, and the bracket says what is wrong.
        for src in [
            "func f(x) {\n    try {\n        if x {\n            print(1)\n        }}\n    } catch e {\n        print(e)\n    }\n}",
            "func f(x) {\n    try {\n        if x {\n            print(1)\n        }}\n    } finally {\n        print(2)\n    }\n}",
            "try {\n    if x {\n        print(1)\n    }}\n    print(2)\n    if x {\n        print(3)\n    }\n} catch e {\n    print(e)\n}",
        ] {
            assert_eq!(shown(src), "9:1 unmatched `}`", "{src}");
        }
        let none = "func f(x) {\n    try {\n        print(1)\n    }\n    try {\n        print(2)\n    } catch e {\n    }\n}\n}";
        assert_eq!(shown(none), "2:5 try needs a catch or a finally; this `}` closes nothing 10:1");
    }

    #[test]
    fn the_bracket_left_open_in_a_closed_interpolation_is_named() {
        // 3.5: the `}` of the `${` is there; the dict's or the function's isn't.
        for (src, want) in [
            ("print(\"v ${to_json({a: 1, b: 2)}\")", "1:31 found `)` but `{` opened at 1:20 is still open; `{` opened here 1:20"),
            ("let s = \"Hello ${xs.map(x => { return x + 1 )}\"", "1:45 found `)` but `{` opened at 1:30 is still open; `{` opened here 1:30"),
            ("print(\"v ${[{a: 1, b: 2]}\")", "1:24 found `]` but `{` opened at 1:13 is still open; `{` opened here 1:13"),
            ("print(\"total ${sum(xs\")", "1:14 `${` is never closed"),
        ] {
            assert_eq!(shown(src), want, "{src}");
        }
    }

    #[test]
    fn an_open_interpolation_is_told_in_a_text_with_braces() {
        // 3.5: a `}` after the string's end, or one of the text around, doesn't close the `${`.
        for (src, place) in [
            ("let s = \"\"\"\n    {\"name\": \"${name\", \"age\": ${age}}\n    \"\"\"", "2:15"),
            ("let s = \"\"\"\n    {\n        \"name\": \"${name\",\n        \"age\": ${age}\n    }\n    \"\"\"", "3:18"),
            ("let s = \"{\\\"name\\\": \\\"${name\\\"}\"", "1:23"),
            ("func mine(a, b) { return \"mine ${a ${b}\" }", "1:32"),
            ("try { f() } catch e { print(\"${e.type: ${e.message}\") }", "1:30"),
            ("if x { print(\"${d[\"k\"]\") } else { print(\"none\") }", "1:15"),
        ] {
            assert_eq!(shown(src), format!("{place} `${{` is never closed"), "{src}");
        }
        // Another mistake in a closed one, also beside a string of its code.
        for (src, message) in [
            ("print(\"${x:>10}\")", ONLY_FIXED),
            ("print(\"${x:,}\")", ONLY_FIXED),
            ("print(\"${a + \"b\"} ${5x}\")", "a number can't be followed directly by a letter"),
            ("print(\"${f(\"a\") + 5x} b\")", "a number can't be followed directly by a letter"),
            ("print(\"${f(\"a\\\"c\") + 5x}\")", "a number can't be followed directly by a letter"),
            ("print(\"${x in \"ab\" ? 5x : 1}\")", "a number can't be followed directly by a letter"),
            ("print(\"${r\"\\d\" + 5x}\")", "a number can't be followed directly by a letter"),
            ("print(\"${d['it\"s'] + 5x}\")", "a number can't be followed directly by a letter"),
        ] {
            assert_eq!(first_error(src).unwrap().message, message, "{src}");
        }
    }

    #[test]
    fn a_type_with_a_bar_is_told_like_one_without() {
        // 3.3: what comes after the `|` (a `=>`, a `=`) tells a type from two dicts.
        for src in [
            "let f = (a, b: int | None) => a",
            "let xs = [1]\nprint(xs.map((a, b: str | None) => a))",
            "let f = (b: int | None) => b",
            "let f = (a, b): int | None => a",
            "x: int | None = 5",
            "let x: str | None = \"a\"",
            "func f(a: int | None, b: str | None) {\n}",
            "func f(a) -> int | None {\n}",
        ] {
            let d = first_error(&src.replace(" | None", "")).unwrap();
            assert!(d.hint.as_ref().is_some_and(|h| h.starts_with("V2 has no type annotations")), "{src}: {:?}", d.hint);
            assert_eq!(told(src), (d.message, (d.span.line, d.span.col), d.hint), "{src}");
        }
        for src in ["let c = a | b", "f(1, opts: a | b)", "let d = {k: a | b}", "let c = x ? a : a | b", "print(a |\n    b)", "try { } catch { a | b }"] {
            assert_eq!(told(src).2, Some(format!("to merge two dicts, {MERGE_HINT}")), "{src}");
        }
        // However many there are, the file is read once.
        let start = std::time::Instant::now();
        assert_eq!(told(&"let x: str | null = 1\n".repeat(40_000)).1, (1, 6));
        assert!(start.elapsed().as_secs() < 10, "{:?}", start.elapsed());
        // The first error in the file. (No misspelled keyword: `misspelled` lexes a copy of the file with
        // the right one, which has the `|` too, and would do so again for each such word.)
        for (src, want) in [
            ("let xs = [1 2 | 3", "1:10 `[` is never closed"),
            ("let r = @js {\n    return 1\n    }\nlet x: str | null = null", "4:6 expected end of line, found `:`; hint: V2 has no type annotations: write let x = …"),
            ("whlie x < 3 {\n    x += 1\n}\nlet c = a | b", "1:7 expected end of line, found name `x`"),
        ] {
            assert_eq!(shown(src), want, "{src}");
        }
    }

    #[test]
    fn remarks_that_look_like_code_stay_comments() {
        // 3.2: after a number, a comparison is a remark; an import and a dict's key divide nothing,
        // nor does what goes on with `.push(4)`.
        for src in [
            "let ok = 5 > 2 // 5 > 2",
            "let xs = [\n    6, // 2 * 3 == 6\n    10 // 2 * 5 == 10\n]",
            "let x = 4 // 10 % 6",
            "let ok = a && 1 // 0 || 1",
            "let y = 5 // 5}",
            "import {\n    mean //= the average\n} from py.statistics",
            "import { sqrt } from py.math // 3.11, 3.12",
            "let x = 1\nimport { mean, median // 2 < 3\n} from py.statistics",
            "if x { import py.math as m // 3.11 < 3.12\n}",
            "let d = {\n    mean //= a key\n    : 3\n}",
            "let xs = [1]\nxs //= the list\n    .push(4)",
        ] {
            assert_eq!(first_error(src).map(|d| d.message), None, "{src}");
        }
        for (src, mark) in [
            ("let x = 7 // 2 + 1", "// 2"),
            ("let xs = [10 // 2, 3]", "// 2"),
            ("let ok = n // 2 == 3", "// 2"),
            ("let d = {\n    import: 3,\n    half: n // 2\n}", "// 2"),
            ("import py.math as m\nlet half = n // 2", "// 2"),
            ("if f(7) // 2 == 3 {\n}", "// 2"),
            ("n //= 2", "//="),
            ("if x {\n    n //= 2\n}", "//="),
        ] {
            assert_eq!(err(src), format!("`{mark}` starts a comment in V2, so this line doesn't divide"), "{src}");
        }
    }

    #[test]
    fn a_never_closed_interpolation_is_told_at_its_start() {
        // 3.5: the quote that ends the string was read as the start of one inside the `${`.
        for (src, place) in [
            ("print(\"Hello ${name\")", (1, 14)),
            ("let s = \"Hello ${name\"", (1, 16)),
            ("print(\"${a} and ${b\")", (1, 17)),
            ("let d = {a: \"x ${name\", b: 2}", (1, 16)),
            ("print(\"Hello ${name.\")", (1, 14)),
            ("print(\"\"\"\n    Hello ${name\n    Bye\n    \"\"\")", (2, 11)),
            ("print(\"n: ${@py { 1 + 1 }\")", (1, 11)),
        ] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), (d.span.line, d.span.col), d.hint), ("`${` is never closed", place, None), "{src}");
        }
        // Another mistake in a `${…}` that is closed, or not only the `}` missing.
        for (src, message) in [
            ("print(\"a ${f(1} b\")", "found `}` but `(` opened at 1:13 is still open"),
            ("print(\"a ${5x} b\")", "a number can't be followed directly by a letter"),
            ("print(\"a ${d[\"k]} b\")", "found `)` but `[` opened at 1:13 is still open"),
        ] {
            assert_eq!(err(src), message, "{src}");
        }
    }

    #[test]
    fn keywords_after_dot_are_names() {
        assert_eq!(kinds("h.from"), "h . from EOF");
        assert_eq!(kinds("r?.in"), "r ?. in EOF");
        assert_eq!(kinds("x in xs"), "x IN xs EOF");
    }

    #[test]
    fn comments() {
        assert_eq!(kinds("a // c\nb"), "a NL b EOF");
        assert_eq!(kinds("a /* c */ b"), "a b EOF");
        assert_eq!(kinds("a /* c\n */ b"), "a NL b EOF");
        assert_eq!(err("/* never"), "unterminated /* comment");
        assert_eq!(err("# c"), "unexpected character '#'");
    }

    #[test]
    fn pasted_characters_are_named() {
        // What copying code out of a web page, a chat or a word processor brings in (3.2).
        assert_eq!(err("print(\u{201C}hi\u{201D})"), "unexpected character '\u{201C}' (a curly quote)");
        assert_eq!(err("let\u{A0}x = 1"), "unexpected character U+00A0 (a no-break space)");
        assert_eq!(err("let x = 5 \u{2013} 3"), "unexpected character '\u{2013}' (a dash)");
        assert_eq!(err("x\u{200B}"), "unexpected character U+200B (an invisible zero-width character)");
        assert_eq!(err("\u{0}"), "unexpected character U+0000 (a NUL byte)");
        assert_eq!(err("x = 1\u{1B}[31m"), "unexpected character U+001B");
        assert_eq!(err("\u{202E}"), "unexpected character U+202E");
        assert_eq!(shown_char('\u{201C}').1.as_deref(), Some("use a straight quote: \" or '"));
        assert_eq!(shown_char('\u{A0}').1.as_deref(), Some("type a plain space instead"));
        assert_eq!(shown_char('$'), ("'$'".to_string(), None));
    }

    #[test]
    fn input_method_characters_are_named() {
        // A Japanese or Chinese input method left on (round 20): its space by code point, its
        // full-width forms with their ASCII ones, its corner quotes as quotes (3.2).
        let both = |src: &str| {
            let d = diag(src);
            (d.message, d.hint.unwrap_or_default())
        };
        let pair = |m: &str, h: &str| (m.to_string(), h.to_string());
        assert_eq!(both("let x = 1\u{3000}+ 2"), pair("unexpected character U+3000 (an ideographic space)", "type a plain space instead"));
        assert_eq!(both("let x = 1\u{2003}+ 2"), pair("unexpected character U+2003 (a Unicode space)", "type a plain space instead"));
        assert_eq!(both("print\u{FF08}\"a\"\u{FF09}"), pair("unexpected character '\u{FF08}' (a full-width '(' from an input method)", "type ( with the input method off"));
        assert_eq!(both("print(1\u{FF0C} 2)"), pair("unexpected character '\u{FF0C}' (a full-width ',' from an input method)", "type , with the input method off"));
        assert_eq!(both("let x = \u{FF11}\u{FF12}"), pair("unexpected character '\u{FF11}' (a full-width '1' from an input method)", "type 12 with the input method off"));
        assert_eq!(both("print(\u{300C}hello\u{300D})"), pair("unexpected character '\u{300C}' (a corner quote)", "use a straight quote: \" or '"));
        assert_eq!(both("\"\u{65E5}\" \u{FF0B} 1"), pair("unexpected character '\u{FF0B}' (a full-width '+' from an input method)", "type + with the input method off"));
        // A long run: 20 of its characters, as the excerpt is cut too.
        let ones = |n: usize| format!("let x = {}", "\u{FF11}".repeat(n));
        assert_eq!(both(&ones(300)).1, format!("type {}\u{2026} with the input method off", "1".repeat(20)));
        assert_eq!(both(&ones(21)).1, format!("type {}\u{2026} with the input method off", "1".repeat(20)));
        assert_eq!(both(&ones(20)).1, format!("type {} with the input method off", "1".repeat(20)));
        // `＃`, `｀`, `～` stand for characters V2 doesn't read either: their hints; a run stops
        // before one.
        let fw = |c: char| format!("unexpected character '{c}' (a full-width '{}' from an input method)", char::from_u32(c as u32 - 0xFEE0).unwrap());
        assert_eq!(both("\u{FF03} comment"), (fw('\u{FF03}'), "comments start with //".into()));
        assert_eq!(both("\u{FF03}\u{FF03} comment"), (fw('\u{FF03}'), "comments start with //".into()));
        assert_eq!(both("print(\u{FF40}\u{FF41}\u{FF40})"), (fw('\u{FF40}'), "V2 writes a template string as \"text ${x}\"".into()));
        assert_eq!(both("print(1 \u{FF5E} 2)"), (fw('\u{FF5E}'), "V2 has no bitwise operators".into()));
        assert_eq!(both("let x = \u{FF11}\u{FF12}\u{FF03}").1, "type 12 with the input method off");
        assert_eq!(both("print(\u{FF07}a\u{FF07})"), pair("unexpected character '\u{FF07}' (a full-width apostrophe from an input method)", "type ' with the input method off"));
    }

    #[test]
    fn operators() {
        assert_eq!(kinds("a ** b ?? c ?. d ... e"), "a ** b ?? c ?. d ... e EOF");
        assert_eq!(kinds("x += 1"), "x += 1 EOF");
        assert_eq!(err("a & b"), "V2 has no bitwise operators");
        assert_eq!(err("a << 1"), "V2 has no bitwise operators");
        // `^` is Python's and JavaScript's xor, and a power in other languages.
        assert_eq!(diag("print(2 ^ 3)").hint.as_deref(), Some("V2 writes a power as 2 ** 3"));
        assert_eq!(kinds("a && b || c"), "a && b || c EOF");
    }

    fn diag(src: &str) -> Diag {
        let mut sm = SourceMap::new();
        let id = sm.add(PathBuf::from("t.v2"), "t.v2".into(), src);
        lex(&sm, id).unwrap_err()
    }

    #[test]
    fn a_format_gets_the_hint_that_fits_it() {
        // 3.5, round 17: a width or an alignment is padded; another format is done in a block,
        // as written, with the expression passed in.
        for spec in [">8", "<5", "10", "^10", "*^10", "£>8", "<<5", "=10", " >5", ">10s", "5d", "8.3", "8.3d", "8.100f"] {
            assert_eq!(format_hint(spec, "x"), PAD_HINT, "{spec}");
        }
        // A width with places pads the number as `:.Nf` writes it, the expression as written.
        let pad = |text: &str| PAD_HINT.replacen("str(x)", text, 1);
        for (spec, expr, text) in [
            ("8.3f", "x", "\"${x:.3f}\""),
            ("8.2f", " price ", "\"${price:.2f}\""),
            (">10.1f", "d.rate * 100", "\"${d.rate * 100:.1f}\""),
            ("05.2f", "x", "\"${x:.2f}\""),
            ("*^12.10f", "x", "\"${x:.10f}\""),
            ("8.2f", "xs[0] + xs[1] + xs[2] + xs[3] + xs[4] + xs[5]", "\"${x:.2f}\""),
        ] {
            assert_eq!(format_hint(spec, expr), pad(text), "{spec}");
        }
        assert_eq!(format_hint("8.3f", "x"), "pad with \" \" * n, as in let s = \"${x:.3f}\", then \" \" * (5 - len(s)) + s for 5 wide");
        let long = "xs[0] + xs[1] + xs[2] + xs[3] + xs[4] + xs[5]";
        for (spec, expr, hint) in [
            (".3e", "loss", "format it in a block, as in @py(loss) { f\"{loss:.3e}\" }"),
            (",", " n ", "format it in a block, as in @py(n) { f\"{n:,}\" }"),
            (".2%", "d.rate", "format it in a block, as in @py(x: d.rate) { f\"{x:.2%}\" }"),
            ("+.2f", "x", "format it in a block, as in @py(x) { f\"{x:+.2f}\" }"),
            (">8.2e", "x", "format it in a block, as in @py(x) { f\"{x:>8.2e}\" }"),
            (".100f", "x", "format it in a block, as in @py(x) { f\"{x:.100f}\" }"),
            ("x", long, "format it in a block, as in @py(x) { f\"{x:x}\" }"),
            (".2f ", "x", "write the format without spaces: ${x:.2f}"),
        ] {
            assert_eq!(format_hint(spec, expr), hint, "{spec}");
        }
        // The lexer's own: a letter after a number, an alignment, a fill or `#` in a format.
        for (src, hint) in [
            ("print(\"${x:.3e}\")", "format it in a block, as in @py(x) { f\"{x:.3e}\" }"),
            ("print(\"${x:^10}\")", PAD_HINT),
            ("print(\"${x:*^10}\")", PAD_HINT),
            ("print(\"${x:~^10}\")", PAD_HINT),
            ("print(\"${x:#x}\")", "format it in a block, as in @py(x) { f\"{x:#x}\" }"),
            ("print(\"${x: .2f}\")", "write the format without spaces: ${x:.2f}"),
            // Round 17's second review: a nested string with `${…}` or a "\${" in a string inside
            // the expression isn't taken for its start.
            ("print(\"${float(\"${a}\") * 2:8.2f}\")", &PAD_HINT.replacen("str(x)", "\"${x:.2f}\"", 1)),
            ("print(\"${d[\"\\${\"]:8.2f}\")", &PAD_HINT.replacen("str(x)", "\"${x:.2f}\"", 1)),
        ] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.hint.as_deref()), (ONLY_FIXED, Some(hint)), "{src}");
        }
        for (src, text) in [("print(\"${x:8.3f}\")", "\"${x:.3f}\""), ("print(\"${ price :>8.2f}\")", "\"${price:.2f}\"")] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.hint), (ONLY_FIXED, Some(pad(text))), "{src}");
        }
        // Outside a format, they are what they are elsewhere.
        assert_eq!(diag("print(\"${x ^ 2}\")").message, "V2 has no bitwise operators");
        assert_eq!(diag("print(\"${a ? b : ^c}\")").message, "V2 has no bitwise operators");
        assert_eq!(diag("print(\"${x # y}\")").message, "unexpected character '#'");
    }

    #[test]
    fn dict_merges_and_dollar_names_get_v2s_ways() {
        // 3.2, round 17: Python's `a | b` of two dicts, and JavaScript's `$x` in an import list.
        assert_eq!(diag("let c = a | b").hint.as_deref(), Some("to merge two dicts, copy and set keys: let c = a.copy(), then for k, v in b { c[k] = v }"));
        // Between two types it is the types that are wrong.
        for (src, place) in [("let x: str | None = null", (1, 6)), ("const y: int | str = 5", (1, 8)), ("func f(a: int | str) {\n}", (1, 9)), ("func f(a) -> int | None {\n}", (1, 11))] {
            let (_, at, hint) = told(src);
            assert!(at == place && hint.as_deref().is_some_and(|h| h.starts_with("V2 has no type annotations")), "{src}: {at:?} {hint:?}");
        }
        assert_eq!(diag("a |= b").hint.as_deref(), Some("to add one dict's keys to another, set them: for k, v in b { a[k] = v }"));
        // Rust's and Ruby's `|x| x * 2`; a `|` that is neither gets no hint.
        for src in ["let f = |x| x * 2", "xs.map(|x| x * 2)", "xs.sort(|a, b| b - a)", "let f = |x| { return x }", "xs.each { |x| print(x) }"] {
            assert_eq!(diag(src).hint.as_deref(), Some("V2 writes an anonymous function as x => x * 2"), "{src}");
        }
        for src in ["let n = |x|", "if |x| > 1 {\n}", "f(| 1)"] {
            assert_eq!(diag(src).hint, None, "{src}");
        }
        let quote = "write a name that isn't a V2 name in quotes, with a V2 name after as:";
        for (src, hint) in [
            ("import { $x as dx } from d", format!("{quote} \"$x\" as dx")),
            ("import $x as dx from d", format!("{quote} \"$x\" as dx")),
            ("import { $x } from d", format!("{quote} \"$x\" as x")),
            ("import { a,\n    $ } from d", format!("{quote} \"$\" as other")),
            ("import { show as $s } from d", "after as goes a plain name, without $: as s".to_string()),
        ] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.hint.as_deref()), ("unexpected character '$'", Some(hint.as_str())), "{src}");
        }
        // Elsewhere a `$` has no such hint.
        assert_eq!(diag("let $x = 1").hint, None);
        assert_eq!(diag("let d = {$x: 1}").hint, None);
    }

    #[test]
    fn copied_markdown_and_ctrl_z_say_what_they_are() {
        assert_eq!(diag("```v2\nprint(1)\n```\n").hint.as_deref(), Some("```v2 and ``` mark an example in a Markdown file: copy only the lines between them"));
        assert_eq!(diag("print(`x`)").hint.as_deref(), Some("V2 writes a template string as \"text ${x}\""));
        let z = diag("print(1)\n\u{1A}");
        assert_eq!((z.message.as_str(), z.hint.as_deref()), ("unexpected character U+001A (Ctrl+Z, an old end-of-file mark)", Some("delete it: V2 files end where their text ends")));
    }

    #[test]
    fn an_unterminated_string_says_why() {
        // 3.2: the cause on the line itself, before the advice for text over several lines.
        let hint = |src: &str| diag(src).hint.unwrap_or_default();
        assert!(hint("print(\"hello\u{201D})").starts_with("the line has a curly quote \u{201D} where the string should end"));
        assert!(hint("print('it's me')").starts_with("an apostrophe inside '…' ends the string"));
        assert_eq!(hint("let p = \"C:\\temp\\\""), "\\\" is a quote inside the string, so it goes on: write \\\\ for a backslash, and end a path with /, as in \"notes/\"");
        assert!(hint("print(\"hello)").starts_with("end the string with \" on this line; for text over several lines"));
        // A quote that is missing, or one inside the text without its \: letters after a string are no prefix.
        for (src, word) in [("let xs = [\"a, \"b\", \"dog\"]", "b"), ("let xs = [\"a, \"bb\", \"dog\"]", "bb"), ("print(\"He said \"hi\")", "hi"), ("print(\"5\"6\")", "6")] {
            assert_eq!(diag(src).message, "unterminated string", "{src}");
            assert_eq!(hint(src), format!("the \" before {word} ends a string: write \\\" for a quote inside the text, or add the one that is missing"), "{src}");
        }
        assert_eq!(err("print(\"a\", bb\"c\")"), "unknown string prefix `bb`");
    }

    #[test]
    fn three_single_quotes_are_no_string() {
        // 3.2: Python's `'''…'''`.
        let lines = "text over several lines goes in a \"\"\" string: \"\"\" at the end of the line, the text on the lines after it, and \"\"\" alone on the last line";
        let line = "text on one line goes in '…' or \"…\"";
        for (src, col, hint) in [("let s = '''\nhello\n'''", 9, lines), ("let s = r'''hello\nthere'''", 10, lines), ("let s = '''hello'''", 9, line)] {
            assert_eq!(told(src), ("V2 has no ''' strings".into(), (1, col), Some(hint.into())), "{src}");
        }
        assert_eq!(kinds("f('', 'a')"), "f ( \"\" , \"a\" ) EOF");
        assert!(lex_str("@py { '''text''' }").is_ok());
    }

    #[test]
    fn numbers() {
        assert_eq!(kinds("0 42 1_000_000 0xff 3.14 1e-3 2.0 1E5"), "0 42 1000000 255 3.14 0.001 2.0 100000.0 EOF");
        assert_eq!(kinds("0..3"), "0 .. 3 EOF");
        assert_eq!(kinds("1.len()"), "1 . len ( ) EOF");
        assert_eq!(kinds("9223372036854775808"), "9223372036854775808 EOF");
        assert_eq!(err("9223372036854775809"), "integer literal does not fit in 64 bits");
        assert_eq!(err("007"), "a number can't start with 0 (leading zeros)");
        // `0,05`: a decimal comma before it (2.4).
        let hint = |src: &str| diag(src).hint;
        assert_eq!(hint("let rabatt = 0,05").as_deref(), Some("decimal numbers use a point: write 0.05, not 0,05"));
        assert_eq!(hint("sleep(0,05)").as_deref(), Some("decimal numbers use a point: write 0.05, not 0,05"));
        assert_eq!(hint("f(0, 05)"), None);
        assert_eq!(hint("f(x,05)"), None);
        // Round 20: `1,000` may be thousands, which a point would make 1.0; `1,000,000` is.
        let thousands = "numbers are written without thousands commas";
        assert_eq!(hint("let x = 1,000").unwrap(), format!("{thousands}: 1000 or 1_000 (a decimal one has a point: 1.0)"));
        assert_eq!(hint("print(1,000)").unwrap(), format!("{thousands}: 1000 or 1_000 (a decimal one has a point: 1.0)"));
        assert_eq!(hint("let x = 1,050").unwrap(), format!("{thousands}: 1050 or 1_050 (a decimal one has a point: 1.05)"));
        assert_eq!(hint("let n = 1,000,000").unwrap(), format!("{thousands}: 1000000 or 1_000_000"));
        assert_eq!(hint("let n = 1,500,000").unwrap(), format!("{thousands}: 1500000 or 1_500_000"));
        assert_eq!(hint("print(1,000, 2)").unwrap(), format!("{thousands}: 1000 or 1_000 (a decimal one has a point: 1.0)"));
        // A first group that starts with 0, or one of four digits, isn't thousands; nor are other runs.
        assert_eq!(hint("let x = 0,050").as_deref(), Some("decimal numbers use a point: write 0.050, not 0,050"));
        assert_eq!(hint("let x = 1234,050").as_deref(), Some("decimal numbers use a point: write 1234.050, not 1234,050"));
        assert_eq!(hint("print(1,05,2)"), None);
        // Round 20: a float literal ends a run as its last group, for the thousands reading
        // alone; a run that goes on past one, or ends in another literal, is no number.
        assert_eq!(hint("let total = 1,000,000.50").unwrap(), format!("{thousands}: 1000000.50 or 1_000_000.50"));
        assert_eq!(hint("let x = 1,500,000.50").unwrap(), format!("{thousands}: 1500000.50 or 1_500_000.50"));
        assert_eq!(hint("print(1,000.5)").unwrap(), format!("{thousands}: 1000.5 or 1_000.5"));
        for no_number in ["let x = 1,05.5", "let x = 1,000.5,000", "let x = 1,000e5", "let x = 1,000,000e5", "let x = 1,000,0x1F", "let x = 1.5,000", "let x = 1.5,234,000"] {
            assert_eq!(hint(no_number), None, "{no_number}");
        }
        assert_eq!(err("0b101"), "V2 has only decimal and 0x hex integer literals");
        assert_eq!(err("0o17"), "V2 has only decimal and 0x hex integer literals");
        assert_eq!(err("12abc"), "a number can't be followed directly by a letter");
        assert_eq!(err("1f"), "a number can't be followed directly by a letter");
        assert_eq!(err("0x"), "`0x` must be followed by hex digits");
        assert_eq!(err("0X1"), "V2 has only decimal and 0x hex integer literals");
        assert_eq!(err("1__0"), "`_` in a number must sit between two digits");
        assert_eq!(err("1e999"), "float literal is out of range");
    }

    #[test]
    fn plain_strings_and_escapes() {
        assert_eq!(string_value(r#""double quotes""#), "double quotes");
        assert_eq!(string_value("'single quotes'"), "single quotes");
        assert_eq!(string_value(r#""a\tb\n\\\"\'\0\$""#), "a\tb\n\\\"'\0$");
        assert_eq!(string_value(r#""\x41\u{1F600}""#), "A\u{1F600}");
        assert_eq!(string_value(r#"r"C:\Users\ada\data.csv""#), r"C:\Users\ada\data.csv");
        assert_eq!(err(r#""\d""#), "unknown escape \\d");
        assert_eq!(err(r#""\x4""#), "\\x takes exactly 2 hex digits");
        assert_eq!(err(r#""\u{110000}""#), "\\u{…} must name a Unicode scalar value in 1 to 6 hex digits");
        assert_eq!(err("\"abc\nx\""), "unterminated string");
        // Python's `n // 2` (3.2), and the comments that are not that habit.
        assert_eq!(err("let half = n // 2"), "`// 2` starts a comment in V2, so this line doesn't divide");
        assert_eq!(err("let x = 7//2\n"), "`// 2` starts a comment in V2, so this line doesn't divide");
        // The other operands of Python's habit: calls, parentheses, indexes, members, floats, and
        // a number with closers or arithmetic after it.
        for (src, left) in [
            ("let h = len(xs) // 2", "len(xs)"),
            ("let h = (a + b) // 2", "(a + b)"),
            ("let h = xs[0] // 2", "xs[0]"),
            ("let h = d.n // 2", "d.n"),
            ("let h = 7.5 // 2", "7.5"),
            ("print(n // 2)", "n"),
            ("f(len(xs) // 2, 3)", "len(xs)"),
            ("let h = n // 2 - 1", "n"),
        ] {
            let d = diag(src);
            assert_eq!(d.message, "`// 2` starts a comment in V2, so this line doesn't divide", "{src}");
            assert_eq!(d.hint.as_deref(), Some(&*format!("V2 divides rounding down with div(a, b), as in div({left}, 2)")), "{src}");
        }
        for src in ["print(x)    // 3", "let n = count    // 3", "let n = 3 // 3 retries", "let d = n // half", "let a = n\n// 2", "let p = x // 100%", "foo() // 2 things", "print(\"a\") // 2", "n // 2", "if x { f(y) // 2\n}"] {
            assert!(lex_str(src).is_ok(), "{src}");
        }
        // Where a comparison, a sign or a body's `{` follows the number; and `n //= 2`.
        for (src, place, code, instead) in [
            ("if x // 2 == 3 {\n}", (1, 6), "`// 2`", "div(x, 2)"),
            ("while n // 2 > 0 {\n}", (1, 9), "`// 2`", "div(n, 2)"),
            ("if a {\n} elif len(xs) // 2 {\n}", (2, 16), "`// 2`", "div(len(xs), 2)"),
            ("for i in 0..n // 2 {\n}", (1, 15), "`// 2`", "div(n, 2)"),
            ("let odd = x // 2 != -1", (1, 13), "`// 2`", "div(x, 2)"),
            ("let d = n // 10 % 10", (1, 11), "`// 10`", "div(n, 10)"),
            ("print(\"half: ${x // 2}\")", (1, 18), "`// 2`", "div(x, 2)"),
            ("n //= 2", (1, 3), "`//=`", "n = div(n, …)"),
            ("f()\nd.n //= k", (2, 5), "`//=`", "d.n = div(d.n, …)"),
            ("xs[0] //=2", (1, 7), "`//=`", "xs[0] = div(xs[0], …)"),
        ] {
            let want = (format!("{code} starts a comment in V2, so this line doesn't divide"), place, Some(format!("V2 divides rounding down with div(a, b), as in {instead}")));
            assert_eq!(told(src), want, "{src}");
        }
        for remark in ["2 of them are spare", "1: fast, 5: slow", "0 = off, 5 = on", "1 <= x <= 5", "5 -> 6", "100%", "3 > two", "2 {a: 1}", "2 == half"] {
            assert!(lex_str(&format!("let x = n // {remark}")).is_ok(), "{remark}");
        }
        for src in ["n //==== part 2", "n //=> 3", "f() //= 2"] {
            assert!(lex_str(src).is_ok(), "{src}");
        }
        // With a name after the `//`, the comment is told where it took code with it (3.3): a body's `{`, a bracket's end.
        for (src, message) in [
            ("if x // y == 3 {\n    f()\n}", "expected {, found end of line"),
            ("print(7 // half)", "`(` is never closed"),
            ("print(xs.map(x => x // k))", "`(` is never closed"),
            ("let xs = [1, n // k]", "`[` is never closed"),
            ("print(\"${n // k}\")", "`${` is never closed"),
            ("for i in range(n // k) {\n}", "found `}` but `(` opened at 1:15 is still open"),
        ] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.hint.as_deref()), (message, Some(DIVISION_HINT)), "{src}");
        }
        // A comment that took nothing with it isn't the reason.
        for (src, message) in [
            ("func f(a) {    // adds one\n    return a + 1\n", "`{` is never closed"),
            ("print(\"Hello, \" + str(n)    // greet the user\n", "`(` is never closed"),
            ("print(\"Hello\"    // the text (in English)\n", "`(` is never closed"),
            ("let xs = [1, 2, 3    // the numbers\nprint(xs)\n", "`[` is never closed"),
            ("if x > 2 // it is big\n    f()\n}", "expected {, found end of line"),
        ] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.hint), (message, None), "{src}");
        }
        assert_eq!(err("rf\"x\""), "unknown string prefix `rf`");
        assert_eq!(err("B\"x\""), "unknown string prefix `B`");
    }

    #[test]
    fn bytes_literals() {
        assert_eq!(kinds(r#"b"\x00\xffA""#), "b[0, 255, 65] EOF");
        assert_eq!(err("b\"\u{e9}\""), "bytes literals must be ASCII (write \\xNN for other bytes)");
        assert_eq!(err(r#"b"\u{41}""#), "\\u{…} is not allowed in bytes literals (use \\xNN)");
    }

    #[test]
    fn triple_quoted() {
        // DOCS 3.5: indentation up to the closing """ is removed; no trailing newline.
        let src = "let poem = \"\"\"\n    Roses are red,\n    V2 glues them all.\n    \"\"\"";
        match &lex_str(src).unwrap()[3] {
            Tok::Str(s) => assert_eq!(&**s, "Roses are red,\nV2 glues them all."),
            other => panic!("{other:?}"),
        }
        // An empty line before the closing quotes gives a trailing newline.
        assert_eq!(string_value("\"\"\"\n  a\n\n  \"\"\""), "a\n");
        // Whitespace-only lines become empty; deeper indentation is kept.
        assert_eq!(string_value("\"\"\"\n  a\n      \n    b\n  \"\"\""), "a\n\n  b");
        // Escapes are decoded after dedent.
        assert_eq!(string_value("\"\"\"\n  a\\nb\n  \"\"\""), "a\nb");
        assert_eq!(string_value("\"\"\"\n\"\"\""), "");
        assert_eq!(err("\"\"\"text\n\"\"\""), "the text of a \"\"\" string starts on the line after the opening \"\"\"");
        assert_eq!(err("\"\"\"\n  a \"\"\""), "the closing \"\"\" must be on its own line");
        assert_eq!(err("\"\"\"\n a\n  \"\"\""), "indented less than the closing \"\"\", or with different tabs/spaces");
        assert_eq!(err("\"\"\"\n a\n"), "unterminated \"\"\" string");
    }

    #[test]
    fn interpolation() {
        let toks = lex_str(r#""Hello, ${name}! 2 + 2 = ${2 + 2}""#).unwrap();
        let Tok::FStr(parts) = &toks[0] else { panic!("{:?}", toks[0]) };
        assert_eq!(parts.len(), 4);
        assert!(matches!(&parts[0], FPartTok::Lit(s) if &**s == "Hello, "));
        assert!(matches!(&parts[1], FPartTok::Expr { toks, fixed: None, .. } if toks.len() == 1));
        // :.Nf format spec
        let toks = lex_str(r#""${19.999:.2f}""#).unwrap();
        let Tok::FStr(parts) = &toks[0] else { panic!() };
        assert!(matches!(&parts[0], FPartTok::Expr { fixed: Some(2), .. }));
        // A ternary's `:` is an ordinary token.
        let toks = lex_str(r#""${a ? b : c}""#).unwrap();
        let Tok::FStr(parts) = &toks[0] else { panic!() };
        assert!(matches!(&parts[0], FPartTok::Expr { fixed: None, toks, .. } if toks.len() == 5));
        // Nested strings with the same quote work.
        assert!(lex_str(r#""${d["k"]}""#).is_ok());
        assert!(lex_str(r#""a ${"b ${c}"} d""#).is_ok());
        // `$` without `{` and `\$` are literal.
        let toks = lex_str(r#""cost: $5 \${x}""#).unwrap();
        assert!(matches!(&toks[0], Tok::Str(s) if &**s == "cost: $5 ${x}"), "{:?}", toks[0]);
        assert_eq!(err(r#""${}""#), "empty ${} in a string");
        assert_eq!(err("\"${a\n}\""), "a line break inside ${…} is only allowed in a \"\"\" string");
        assert!(lex_str("\"\"\"\n  ${a +\n  b}\n  \"\"\"").is_ok());
        // ROADMAP 11.3: "…" and """…""" fill in ${…} without an f; '…', raw and bytes strings never.
        let filled = |src: &str| matches!(&lex_str(src).unwrap()[0], Tok::FStr(_));
        assert!(filled(r#""a ${b}""#) && filled("\"\"\"\n  a ${b}\n  \"\"\""));
        for (src, text) in [(r#"'a ${b}'"#, "a ${b}"), (r#"r"a ${b}""#, "a ${b}"), ("r\"\"\"\n  ${b}\n  \"\"\"", "${b}"), (r#""{n} {{n}} {\"a\": 1}""#, "{n} {{n}} {\"a\": 1}"), (r#""$x $ {y}""#, "$x $ {y}"), (r#""""#, "")] {
            assert!(matches!(&lex_str(src).unwrap()[0], Tok::Str(s) if &**s == text), "{src}");
        }
        assert!(matches!(&lex_str(r#"b"${b}""#).unwrap()[0], Tok::Bytes(b) if &**b == b"${b}"));
        // An `f` prefix is an error that says what changed; other prefixes are unknown.
        let at = |src: &str| {
            let d = diag(src);
            (d.message, d.span.col, d.span.hi - d.span.lo, d.hint)
        };
        let drop = "strings fill in ${...} by themselves now: drop the f".to_string();
        assert_eq!(at(r#"print(f"x ${y}")"#), (drop.clone(), 7, 1, None));
        assert_eq!(at("print(f\"\"\"\n  x\n  \"\"\")"), (drop.clone(), 7, 1, None));
        assert_eq!(at(r#"print(f'x')"#), (drop, 7, 1, Some("a '…' string keeps ${…} as text: write \"…\"".into())));
        for src in [r#"F"x""#, r#"rf"x""#, r#"fr"x""#] {
            assert_eq!(at(src).3.as_deref(), Some("a string takes at most one prefix: r or b (lower-case)"), "{src}");
        }
        assert!(lex_str("let f = 1\nprint(f, \"x\")").is_ok(), "a name f stays a name");
    }
}
