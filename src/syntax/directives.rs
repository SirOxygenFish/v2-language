//! Block bodies: lines, `@export`/`@import` directives and dedent (INTERNALS 4.4).
//!
//! A raw body becomes what the engine receives: the code as written, with directive lines blanked
//! (so foreign line numbers never shift) and the common indentation removed, plus a `UnitLoc` for
//! mapping foreign positions back to the `.v2` file and the parsed directives.

use std::rc::Rc;

use super::ast::{Directives, EngineImport, ExportItem, Exports, ImportItem, ImportItems, Name, Selector};
use super::lexer::LABEL_HINT;
use super::scan::{canonical_tag, profile_for, Profile};
use super::span::{FileId, SourceMap, Span, UnitLoc};
use super::token::{BraceKind, Delim, Kw, Op, RawBody, Tok};
use super::Diag;

/// The processed body of one block.
pub struct Processed {
    pub body: Rc<str>,
    pub loc: UnitLoc,
    pub directives: Directives,
}

/// The fixed compiled tags: no block args, exports by function name only (4.4, 4.5, 15.2).
pub(crate) fn compiled_tag(tag: &str) -> bool {
    matches!(canonical_tag(tag), "c" | "cpp" | "rust" | "zig" | "go")
}

struct Line {
    text: String,
    /// File offset of `text`'s first byte.
    offset: usize,
    /// Starts in code (not inside a multi-line foreign string or comment, 3.8).
    in_code: bool,
    /// Body line 1 taken from the header line: trimmed, never dedented.
    header_line: bool,
}

/// Turn a raw body into body text, location and directives (4.4 steps 1-3).
pub fn process(sm: &SourceMap, raw: &RawBody, tag: &str) -> Result<Processed, Diag> {
    let file = raw.text_span.file;
    let base = raw.text_span.lo as usize;
    let text: &str = &raw.text;
    let mut pieces: Vec<(usize, &str)> = Vec::new();
    let mut off = 0;
    for piece in text.split('\n') {
        pieces.push((off, piece));
        off += piece.len() + 1;
    }
    let state = |i: usize| raw.starts_in_code.get(i).copied().unwrap_or(true);
    let blank = |s: &str| s.chars().all(|c| c == ' ' || c == '\t');
    let lead_of = |s: &str| s.len() - s.trim_start_matches([' ', '\t']).len();

    // Step 1: lines.
    let mut lines: Vec<Line> = Vec::new();
    let first_line;
    let mut header_col = None;
    match raw.delim {
        Delim::Brace if !text.contains('\n') => {
            first_line = raw.open.line;
            let lead = lead_of(text);
            header_col = Some(raw.open.col + 1 + text[..lead].chars().count() as u32);
            let t = text.trim_matches([' ', '\t']);
            if !t.is_empty() {
                lines.push(Line { text: t.into(), offset: base + lead, in_code: true, header_line: true });
            }
        }
        Delim::Brace => {
            let (o0, l1) = pieces[0];
            if blank(l1) {
                first_line = raw.open.line + 1;
            } else {
                first_line = raw.open.line;
                let lead = lead_of(l1);
                header_col = Some(raw.open.col + 1 + l1[..lead].chars().count() as u32);
                let t = l1.trim_matches([' ', '\t']);
                lines.push(Line { text: t.into(), offset: base + o0 + lead, in_code: true, header_line: true });
            }
            // The last piece is the (blank, C1) text before the closing `}`: dropped.
            for (i, &(o, l)) in pieces.iter().enumerate().take(pieces.len() - 1).skip(1) {
                lines.push(Line { text: l.into(), offset: base + o, in_code: state(i), header_line: false });
            }
        }
        Delim::Fence => {
            first_line = raw.open.line + 1;
            let n = if text.is_empty() || text.ends_with('\n') { pieces.len() - 1 } else { pieces.len() };
            for (i, &(o, l)) in pieces.iter().enumerate().take(n) {
                lines.push(Line { text: l.into(), offset: base + o, in_code: state(i), header_line: false });
            }
        }
    }

    // Step 2: directives.
    let compiled = compiled_tag(tag);
    let mut directives = Directives::default();
    let mut escapes = Vec::new(); // (line index, byte where the `@` was)
    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].text.trim_start_matches([' ', '\t']);
        let lead = lines[i].text.len() - t.len();
        if is_directive(t, "@export") || is_directive(t, "@import") {
            let mut p = DirParser::new(sm, file, &lines, i, lead);
            // A line that doesn't parse may be the block's own code: a decorator, or a CSS @import in a
            // template literal or a docstring (4.4). One with a list, or with nothing missing, is V2's.
            let plain = p.is_v2s();
            let (word, form, example) = if is_directive(t, "@export") { ("@export", "@export f", "") } else { ("@import", "@import f from @py", " (a CSS @import in a string)") };
            let escape = |d: Diag| match d.hint {
                None if !plain => d.hint(match exported_definition(t) {
                    Some(name) => format!("@export only names what the block defines: write @export {name} on a line of its own"),
                    None => format!("a line that starts with {word} is V2's, as in {form}; for code of the block's own language that starts with {word}{example}, write @{word}"),
                }),
                _ => d,
            };
            let last = p.directive(&mut directives, tag, compiled).map_err(escape)?;
            for line in &mut lines[i..=last] {
                line.text.clear();
            }
            i = last + 1;
            continue;
        }
        if is_directive(t, "@@export") || is_directive(t, "@@import") {
            lines[i].text.remove(lead); // the escape loses one `@`
            escapes.push((i, lead));
        } else if let Some((at, word)) = stray_directive(t, profile_for(tag)).filter(|_| lines[i].in_code) {
            // Indented with no-break spaces (code copied from a web page): name that character,
            // as the lexer does (3.2), rather than the directive's place.
            let before = &t[..at];
            let blank = |c: char| c.is_whitespace() || matches!(c, '\u{200B}' | '\u{FEFF}');
            if let Some((k, c)) = before.char_indices().next().filter(|_| before.chars().all(blank)) {
                let lo = (lines[i].offset + lead + k) as u32;
                let (shown, hint) = super::lexer::shown_char(c);
                return Err(Diag { hint, ..Diag::new(format!("unexpected character {shown}"), sm.span(file, lo, lo + c.len_utf8() as u32)) });
            }
            let lo = (lines[i].offset + lead + at) as u32;
            return Err(Diag::new(format!("{word} goes on a line of its own"), sm.span(file, lo, lo + word.len() as u32)));
        }
        i += 1;
    }
    if compiled {
        compiled_directives(&directives, tag)?;
    }
    let mut bound: Vec<(&Rc<str>, Span)> = Vec::new();
    for import in &directives.imports {
        let ImportItems::Names(items) = &import.items else { continue };
        for item in items {
            let local = item.alias.as_ref().map_or(&item.name, |a| &a.text);
            if let Some((_, first)) = bound.iter().find(|(n, _)| *n == local) {
                return Err(Diag::new(format!("'{local}' is imported twice"), item.span).note("first imported here", *first));
            }
            bound.push((local, item.span));
        }
    }

    // A no-break space (or another Unicode space) pasted from a web page into a Python line's
    // indentation: Python rejects it, and may report another line (4.4). JavaScript takes it as
    // a space. Python's own indentation is spaces, tabs and form feeds.
    let python = matches!(profile_for(tag), Profile::Python);
    for line in lines.iter().filter(|l| python && !l.header_line && l.in_code) {
        let lead = line.text.find(|c: char| !c.is_whitespace()).unwrap_or(line.text.len());
        if let Some((i, c)) = line.text[..lead].char_indices().find(|&(_, c)| !matches!(c, ' ' | '\t' | '\x0c')) {
            let (name, hint) = super::lexer::shown_char(c);
            let at = line.offset as u32 + i as u32;
            return Err(Diag { hint, ..Diag::new(format!("unexpected character {name} in the block's indentation"), sm.span(file, at, at + c.len_utf8() as u32)) });
        }
    }

    // Step 3: dedent the code lines. A line that is only a comment doesn't set the indentation:
    // the language doesn't care where it starts.
    let profile = profile_for(tag);
    let comment = |t: &str| {
        let t = t.trim_start_matches([' ', '\t']);
        match profile {
            Profile::Python => t.starts_with('#'),
            Profile::CLike(_) => t.starts_with("//") || t.starts_with("/*"),
            Profile::Lua => t.starts_with("--"),
            Profile::Plain => false,
        }
    };
    let code: Vec<usize> = (0..lines.len())
        .filter(|&k| !lines[k].header_line && lines[k].in_code && !blank(&lines[k].text) && !comment(&lines[k].text))
        .collect();
    for line in lines.iter_mut() {
        if !line.header_line && line.in_code && blank(&line.text) {
            line.text.clear();
        }
    }
    // With no code line `m` is 0, and nothing is cut.
    let m = code.iter().map(|&k| lead_of(&lines[k].text)).min().unwrap_or(0);
    let prefix = code.first().map_or(String::new(), |&k| lines[k].text[..m].to_string());
    for &k in &code {
        if lines[k].text[..m] != prefix {
            // The shown lines don't show their indentation: say what each starts with.
            let first = code[0];
            let lead = |t: &str| indent_words(&t[..lead_of(t)]);
            let hint = format!(
                "this line starts with {}, the block's first code line with {}: indent every line the same way",
                lead(&lines[k].text),
                lead(&lines[first].text)
            );
            return Err(Diag::new("block indentation mixes tabs and spaces", sm.span(file, lines[k].offset as u32, lines[k].offset as u32 + 1))
                .note("the first code line of the block", sm.span(file, lines[first].offset as u32, lines[first].offset as u32 + 1))
                .hint(hint));
        }
    }
    let mut kept = Vec::new();
    for (k, line) in lines.iter_mut().enumerate() {
        if line.header_line || line.text.is_empty() {
            continue;
        }
        if line.text.starts_with(&prefix) {
            line.text.drain(..m);
        } else {
            kept.push(k as u32 + 1);
        }
    }
    let escaped = escapes.iter().map(|&(k, lead)| (k as u32 + 1, if kept.contains(&(k as u32 + 1)) { lead + 1 } else { lead - m + 1 } as u32)).collect();
    let line_count = lines.len() as u32;
    let body: String = if lines.iter().all(|l| l.text.is_empty()) {
        String::new()
    } else {
        let mut s = lines.into_iter().map(|l| l.text).collect::<Vec<_>>().join("\n");
        s.push('\n');
        s
    };
    Ok(Processed {
        body: body.into(),
        loc: UnitLoc { body_first_line: first_line, body_col: header_col.unwrap_or(m as u32 + 1), dedent_width: m as u32, line_count, kept: kept.into(), escaped },
        directives,
    })
}

/// `@export {`, `@export f`, `@import {` or `@import f from` after code on a line, where it would reach the other language as
/// code. Past a quote, a `#` or `/` that can start a comment or a regex, a `\` (Zig's `\\`
/// line strings), or Lua's `--` and `[[`, the text may not be code, so it is left alone (DOCS 6.1). In a language V2 doesn't
/// know, words may be code (Ruby's `if @export then`) or stand in a comment, so there only a list counts.
fn stray_directive(t: &str, profile: Profile) -> Option<(usize, &'static str)> {
    let lua = ["--", "[[", "[="].into_iter().filter(|_| profile == Profile::Lua).filter_map(|c| t.find(c));
    let code = &t[..t.find(['"', '\'', '`', '#', '/', '\\']).into_iter().chain(lua).min().unwrap_or(t.len())];
    let names = |word: &str, rest: &str| match rest.split_whitespace().collect::<Vec<_>>()[..] {
        _ if profile == Profile::Plain => false,
        [name] => word == "@export" && matches!(name.trim_end_matches(';'), n if n == "*" || n.chars().all(|c| c == '_' || c.is_alphanumeric())),
        [_, "from", ..] | [_, "as", _, "from", ..] => word == "@import",
        _ => false,
    };
    ["@export", "@import"].into_iter().find_map(|word| {
        let (at, _) = code.match_indices(word).find(|&(i, _)| {
            let rest = &code[i + word.len()..];
            i > 0 && code.as_bytes()[i - 1] != b'@' && (rest.trim_start().starts_with('{') || is_directive(&code[i..], word) && names(word, rest))
        })?;
        Some((at, word))
    })
}

/// `@export` (or `@import`, `@@export`, …) as an exact token: followed by a space, a tab, `{`
/// or the end of the line. `@exporter` and `@import_hook` are foreign code.
fn is_directive(t: &str, word: &str) -> bool {
    t.strip_prefix(word).is_some_and(|rest| matches!(rest.chars().next(), None | Some(' ' | '\t' | '{')))
}

/// `@export function shout(n) {`, `@export const shout = …`, `@export int add(int a)`: what a line defines that @export only
/// names; `f` when it has no name (`@export default function () {`).
fn exported_definition(t: &str) -> Option<&str> {
    let rest = t.strip_prefix("@export")?;
    let word = |s: &str| !s.is_empty() && s.chars().all(|c| c == '_' || c.is_alphanumeric());
    let head = &rest[..rest.find(['(', '=', ':', '{', ';']).unwrap_or(rest.len())];
    let defines = |w: &&str| matches!(*w, "function" | "async" | "def" | "class" | "const" | "let" | "var" | "fn" | "func" | "pub" | "local" | "default");
    let called = rest[head.len()..].starts_with('(') && head.ends_with(|c: char| c == '_' || c.is_alphanumeric());
    (called || head.split_whitespace().next().filter(defines).is_some()).then(|| head.split_whitespace().last().filter(|w| word(w) && !defines(w)).unwrap_or("f"))
}

// ---------------------------------------------------------------------------------------------
// Directive-mode lexing and parsing (4.4 step 2)

struct DTok {
    /// A `Newline` is a line break outside `{ }`: the directive ends.
    kind: Tok,
    span: Span,
    /// Index of the body line the token is on.
    line: usize,
}

struct DirParser {
    toks: Vec<DTok>,
    pos: usize,
    lex_error: Option<Diag>,
}

impl DirParser {
    /// Lex one directive starting at `lines[first]`, byte `start`. Inside `{ }` it continues over
    /// line breaks; outside, the first line break ends it. `#` and `//` start a comment.
    fn new(sm: &SourceMap, file: FileId, lines: &[Line], first: usize, start: usize) -> DirParser {
        let mut toks = Vec::new();
        let mut depth = 0i32;
        let mut lex_error = None;
        let mut li = first;
        let mut col = start;
        'lines: while li < lines.len() {
            let text = &lines[li].text;
            let base = lines[li].offset;
            let span = |lo: usize, hi: usize| sm.span(file, (base + lo) as u32, (base + hi) as u32);
            while col < text.len() {
                let rest = &text[col..];
                let c = rest.chars().next().unwrap_or(' ');
                let len = c.len_utf8();
                let (kind, n) = match c {
                    ' ' | '\t' => {
                        col += 1;
                        continue;
                    }
                    '#' => break,
                    '/' if rest.starts_with("//") => break,
                    '{' => {
                        depth += 1;
                        (Tok::LBrace(BraceKind::Dict), 1)
                    }
                    '}' => {
                        depth -= 1;
                        (Tok::RBrace, 1)
                    }
                    ',' => (Tok::Op(Op::Comma), 1),
                    '*' => (Tok::Op(Op::Star), 1),
                    '.' => (Tok::Op(Op::Dot), 1),
                    '@' => {
                        // TAG is [A-Za-z_][A-Za-z0-9_]* (3.6).
                        let starts_ok = rest[1..].chars().next().is_some_and(|c| c == '_' || c.is_ascii_alphabetic());
                        let word: String = if starts_ok {
                            rest[1..].chars().take_while(|c| *c == '_' || c.is_ascii_alphanumeric()).collect()
                        } else {
                            String::new()
                        };
                        match word.as_str() {
                            "export" => (Tok::DirExport, 7),
                            "import" => (Tok::DirImport, 7),
                            "" => {
                                lex_error.get_or_insert(Diag::new("expected a language tag after @", span(col, col + 1)));
                                break 'lines;
                            }
                            w => (Tok::AtTag(w.into()), 1 + w.len()),
                        }
                    }
                    '"' | '\'' => match dir_string(rest, false) {
                        Ok((s, n)) => (Tok::Str(s.into()), n),
                        Err((msg, at)) => {
                            lex_error.get_or_insert(Diag::new(msg, span(col + at, col + at + 1)));
                            break 'lines;
                        }
                    },
                    'r' if matches!(rest[1..].chars().next(), Some('"' | '\'')) => match dir_string(&rest[1..], true) {
                        Ok((s, n)) => (Tok::Str(s.into()), n + 1),
                        Err((msg, at)) => {
                            lex_error.get_or_insert(Diag::new(msg, span(col + 1 + at, col + 2 + at)));
                            break 'lines;
                        }
                    },
                    c if c == '_' || c.is_alphabetic() => {
                        let n: usize = rest.chars().take_while(|c| *c == '_' || c.is_alphanumeric()).map(char::len_utf8).sum();
                        let w = &rest[..n];
                        if matches!(rest[n..].chars().next(), Some('"' | '\'')) {
                            lex_error.get_or_insert(
                                Diag::new(format!("unknown string prefix `{w}` in a directive"), span(col, col + n))
                                    .hint("directive names are plain \"…\" or raw r\"…\" strings"),
                            );
                            break 'lines;
                        }
                        let after_dot = matches!(toks.last(), Some(DTok { kind: Tok::Op(Op::Dot), .. }));
                        let kind = match Kw::from_text(w) {
                            Some(k) if !after_dot => Tok::Kw(k),
                            _ => Tok::Ident(w.into()),
                        };
                        (kind, n)
                    }
                    other => {
                        // `@export { f， g }`: once the directive's `{` is read, a space, a
                        // zero-width character or a quote is a slip, with its hint (3.2), and so
                        // is an input method's form whose ASCII fits where it stands; `;` in the
                        // list gets the comma. Any other character, or one before the `{` (a
                        // docstring's `@export – marks it`), gets the @@export one: the line may
                        // be the block's own text.
                        let opened = depth > 0 || toks.iter().any(|t| matches!(t.kind, Tok::LBrace(_)));
                        let after = &rest[len..];
                        let (shown, hint) = crate::syntax::lexer::shown_char(other);
                        let whole = match toks.first().map(|t| &t.kind) {
                            Some(Tok::DirExport) => toks.len() == 2 || matches!(toks.last(), Some(DTok { kind: Tok::RBrace, .. })),
                            _ => toks.iter().any(|t| matches!(t.kind, Tok::Kw(Kw::From))),
                        };
                        let next = after.trim_start();
                        let hint = match other {
                            ';' | '\u{FF1B}' if depth > 0 => Some(COMMA_HINT.to_string()),
                            // JavaScript's `export { f };`.
                            ';' if whole && (next.is_empty() || next.starts_with(['#', '/'])) => Some("the line ends without ;".to_string()),
                            ';' if whole => Some("a directive has a line of its own: what follows the ; goes on the next one".to_string()),
                            // Lua's comment.
                            '-' if whole && after.starts_with('-') => Some("a comment after a directive starts with # or //".to_string()),
                            // `@export { f() }`, `{ f: g }`.
                            '!'..='~' if depth > 0 && other != '`' => {
                                let import = matches!(toks.first().map(|t| &t.kind), Some(Tok::DirImport));
                                Some(if import { IMPORT_LIST_HINT } else { EXPORT_LIST_HINT }.to_string())
                            }
                            // `@export ｛f， g｝`: a brace block's braces are ASCII ones, so both go.
                            '\u{FF5B}' if toks.len() == 1 && after.contains('\u{FF5D}') => Some("type { and } with the input method off".to_string()),
                            '\u{FF01}'..='\u{FF5E}' => hint.filter(|_| char::from_u32(other as u32 - 0xFEE0).is_some_and(|ascii| fits(ascii, &toks, depth, after))),
                            '\u{00A0}' | '\u{1680}' | '\u{2000}'..='\u{200D}' | '\u{202F}' | '\u{205F}' | '\u{2060}' | '\u{3000}' | '\u{FEFF}' => hint.filter(|_| opened || whole),
                            '\u{2018}'..='\u{201F}' | '\u{300C}'..='\u{300F}' => hint.filter(|_| opened),
                            _ => None,
                        };
                        let d = Diag { hint, ..Diag::new(format!("unexpected character {shown} in a directive"), span(col, col + len)) };
                        // JavaScript's `$x` as a directive's name goes in quotes.
                        let after_as = matches!(toks.last(), Some(DTok { kind: Tok::Kw(Kw::As), .. }));
                        let named = other == '$' && (depth > 0 || toks.len() == 1 || after_as);
                        let d = match toks.first().map(|t| &t.kind) {
                            Some(Tok::DirImport) if named => d.hint(crate::syntax::lexer::quote_import_hint(rest, after_as, false)),
                            // `@export { show as $s }`: a rename, which @export can't do.
                            Some(Tok::DirExport) if named && after_as => d.hint(rename_hint(toks.len().checked_sub(2).map(|i| &toks[i].kind))),
                            Some(Tok::DirExport) if named => {
                                let name: String = rest.chars().take_while(|c| *c == '$' || *c == '_' || c.is_alphanumeric()).collect();
                                d.hint(format!("write a name that isn't a V2 name in quotes: {name:?}"))
                            }
                            _ => d,
                        };
                        lex_error.get_or_insert(d);
                        break 'lines;
                    }
                };
                toks.push(DTok { kind, span: span(col, col + n), line: li });
                col += n;
            }
            if depth <= 0 {
                let end = span(text.len(), text.len());
                toks.push(DTok { kind: Tok::Newline, span: end, line: li });
                break;
            }
            li += 1;
            col = 0;
        }
        if !matches!(toks.last(), Some(DTok { kind: Tok::Newline, .. })) {
            let (line, span) = toks.last().map(|t| (t.line, t.span)).unwrap_or((first, sm.span(file, lines[first].offset as u32, lines[first].offset as u32)));
            toks.push(DTok { kind: Tok::Newline, span: Span { lo: span.hi, ..span }, line });
        }
        DirParser { toks, pos: 0, lex_error }
    }

    /// Whether the line is V2's whatever is wrong with it: every character was read, and it has a list, an @export's one name
    /// or an @import's `from`.
    fn is_v2s(&self) -> bool {
        self.lex_error.is_none()
            && match &self.toks[..] {
                [_, DTok { kind: Tok::LBrace(_), .. }, ..] | [DTok { kind: Tok::DirExport, .. }, _, DTok { kind: Tok::Newline, .. }] => true,
                [DTok { kind: Tok::DirImport, .. }, _, rest @ ..] => rest.iter().any(|t| matches!(t.kind, Tok::Kw(Kw::From))),
                _ => false,
            }
    }

    fn peek(&self) -> &Tok {
        &self.toks[self.pos].kind
    }

    fn span(&self) -> Span {
        self.toks[self.pos].span
    }

    fn bump(&mut self) -> &DTok {
        let i = self.pos;
        if self.pos + 1 < self.toks.len() {
            self.pos += 1;
        }
        &self.toks[i]
    }

    /// Parse one directive of a `tag` block; returns the index of its last body line.
    fn directive(&mut self, out: &mut Directives, tag: &str, compiled: bool) -> Result<usize, Diag> {
        if let Some(d) = self.lex_error.take() {
            return Err(d);
        }
        let start = self.span();
        match self.peek().clone() {
            Tok::DirExport => {
                self.bump();
                let exports = out.exports.get_or_insert_with(Exports::default);
                exports.at.get_or_insert(start);
                self.export_list(exports, compiled)?;
            }
            _ => {
                self.bump();
                let import = self.import(start, tag)?;
                out.imports.push(import);
            }
        }
        if !matches!(self.peek(), Tok::Newline) {
            let renames = matches!(self.peek(), Tok::Kw(Kw::As)) && out.imports.last().is_some_and(|i| i.span.line == start.line);
            let hint = if renames { "a new name comes right after the old one, as in @import f as g from …" } else { "only a comment (# or //) may follow a directive on its line" };
            return Err(Diag::new("unexpected text after the directive", self.span()).hint(hint));
        }
        Ok(self.toks[self.pos].line)
    }

    /// `@export f`, `@export { f, g }`, `@export { * }`.
    fn export_list(&mut self, exports: &mut Exports, compiled: bool) -> Result<(), Diag> {
        if !matches!(self.peek(), Tok::LBrace(_)) {
            if matches!(self.peek(), Tok::Newline) {
                // (A Python decorator named `export`, on a line of its own.)
                return Err(Diag::new("expected a name after @export", self.span()));
            }
            let item = self.export_item(exports, compiled)?;
            return match self.peek() {
                Tok::Newline => Ok(()),
                Tok::Op(Op::Comma) => Err(Diag::new("expected the end of the line after @export's name, found `,`", self.span()).hint("several names go in braces: @export { f, g }")),
                Tok::Kw(Kw::As) => Err(Diag::new("expected the end of the line after @export's name, found keyword `as`", self.span()).hint(rename_hint(Some(&item)))),
                other => Err(Diag::new(format!("expected the end of the line after @export's name, found {other}"), self.span())),
            };
        }
        let open = self.bump().span;
        if matches!(self.peek(), Tok::RBrace) {
            return Err(Diag::new("an @export list can't be empty", open).hint("name what the block gives, as in @export f, or write @export * for every function it defines"));
        }
        loop {
            if matches!(self.peek(), Tok::Newline) {
                return Err(Diag::new("unterminated @export list", open).hint(UNCLOSED_LIST_HINT));
            }
            let item = self.export_item(exports, compiled)?;
            match self.peek().clone() {
                Tok::Op(Op::Comma) => {
                    self.bump();
                    if matches!(self.peek(), Tok::RBrace) {
                        self.bump();
                        return Ok(());
                    }
                }
                Tok::RBrace => {
                    self.bump();
                    return Ok(());
                }
                Tok::Newline => return Err(Diag::new("unterminated @export list", open).hint(UNCLOSED_LIST_HINT)),
                // JavaScript's `export { show as pyshow }`.
                Tok::Kw(Kw::As) => {
                    return Err(Diag::new("expected `,` or `}` in the @export list, found keyword `as`", self.span()).hint(rename_hint(Some(&item))))
                }
                other => return Err(Diag::new(format!("expected `,` or `}}` in the @export list, found {other}"), self.span()).hint(after_item_hint(&other, EXPORT_LIST_HINT))),
            }
        }
    }

    /// One thing an `@export` names.
    fn export_item(&mut self, exports: &mut Exports, compiled: bool) -> Result<Tok, Diag> {
        let t = self.bump();
        let (item, span) = (t.kind.clone(), t.span);
        match item.clone() {
            Tok::Op(Op::Star) => {
                exports.star.get_or_insert(span);
            }
            // Keywords are accepted bare here: they name foreign functions (4.4).
            Tok::Ident(n) => push_export(exports, n, span)?,
            Tok::Kw(k) => push_export(exports, k.as_str().into(), span)?,
            // Compiled blocks export functions by name (15.2).
            Tok::Str(_) if compiled => {
                return Err(Diag::new("compiled blocks export functions by name", span)
                    .hint("export a wrapper function with a plain signature"))
            }
            Tok::Str(s) => push_export(exports, s, span)?,
            other => return Err(Diag::new(format!("expected a name in the @export list, found {other}"), span).hint(EXPORT_LIST_HINT)),
        }
        Ok(item)
    }

    /// `@import f from SELECTOR`, `@import { f, g as h } from SELECTOR`.
    fn import(&mut self, start: Span, tag: &str) -> Result<EngineImport, Diag> {
        let mut items = Vec::new();
        let none = |at: Span| Err(Diag::new("@import needs a list of names", at).hint("list the names: @import { mean, median } from …"));
        const FROM_WHERE: &str = "say where the names come from: from @py, from a block's label, or from py.module";
        let word = |t: Option<&DTok>| matches!(t.map(|t| &t.kind), Some(Tok::Ident(_) | Tok::Kw(_)));
        // `js.path as from`: a package. `f as g form calc`: a name, and what should be `from`.
        let package = matches!(self.toks.get(2), Some(DTok { kind: Tok::Op(Op::Dot), .. }));
        let after = if matches!(self.toks.get(2), Some(DTok { kind: Tok::Kw(Kw::As), .. })) { 4 } else { 2 };
        if matches!(self.peek(), Tok::Op(Op::Star)) {
            return none(self.span());
        }
        if matches!(self.peek(), Tok::LBrace(_)) {
            let open = self.bump().span;
            if matches!(self.peek(), Tok::Op(Op::Star) | Tok::RBrace) {
                return none(self.span());
            }
            loop {
                if matches!(self.peek(), Tok::Newline) {
                    return Err(Diag::new("unterminated @import list", open).hint(UNCLOSED_LIST_HINT));
                }
                items.push(self.import_item()?);
                match self.peek().clone() {
                    Tok::Op(Op::Comma) => {
                        self.bump();
                        if matches!(self.peek(), Tok::RBrace) {
                            break;
                        }
                    }
                    Tok::RBrace => break,
                    Tok::Newline => return Err(Diag::new("unterminated @import list", open).hint(UNCLOSED_LIST_HINT)),
                    other => return Err(Diag::new(format!("expected `,` or `}}` in the @import list, found {other}"), self.span()).hint(after_item_hint(&other, IMPORT_LIST_HINT))),
                }
            }
            self.bump();
            if !matches!(self.peek(), Tok::Kw(Kw::From)) {
                return Err(Diag::new("expected `from` after the @import list", self.span()).hint(FROM_WHERE));
            }
        } else if matches!(self.peek(), Tok::Str(_) | Tok::Newline) || !package && (word(self.toks.get(after)) || self.toks.iter().skip(2).any(|t| matches!(t.kind, Tok::Kw(Kw::From)))) {
            // (A string alone is a stylesheet's `@import "a.css"`.)
            items.push(self.import_item()?);
            let d = |found: &Tok| Diag::new(format!("expected `from` after @import's name, found {found}"), self.span());
            match self.peek() {
                Tok::Kw(Kw::From) => {}
                Tok::Op(Op::Comma) => return Err(d(&Tok::Op(Op::Comma)).hint("several names go in braces: @import { f, g } from …")),
                other if word(self.toks.get(self.pos)) => return Err(d(other).hint(FROM_WHERE)),
                other => return Err(d(other)),
            }
        } else {
            // Inside a block a whole module comes from the language's own import (13.7).
            let hint = self.whole_module_hint(tag);
            return Err(Diag::new("the whole-module form, import PACKAGE as NAME, is only valid in V2 code", start).hint(hint));
        }
        self.bump();
        let selector = self.selector()?;
        Ok(EngineImport { items: ImportItems::Names(items), selector, span: start.to(self.toks[self.pos.saturating_sub(1)].span) })
    }

    /// `f`, `f as g`, `"$x" as x`, `from`: a V2 keyword is a name here, as in `@export`.
    fn import_item(&mut self) -> Result<ImportItem, Diag> {
        let t = self.bump();
        let span = t.span;
        let name = match t.kind.clone() {
            Tok::Ident(n) | Tok::Str(n) => n,
            Tok::Kw(k) => k.as_str().into(),
            Tok::Newline => return Err(Diag::new("expected a name after @import", span)),
            other => return Err(Diag::new(format!("expected a name in the @import list, found {other}"), span).hint(IMPORT_LIST_HINT)),
        };
        let mut alias = None;
        if matches!(self.peek(), Tok::Kw(Kw::As)) {
            self.bump();
            alias = Some(self.name("a name after `as`")?);
        }
        Ok(ImportItem { name, alias, span })
    }

    /// For `@import SEL as NAME` in a block: the block language's own import of that module,
    /// else the names form.
    fn whole_module_hint(&mut self, tag: &str) -> String {
        let names = "import names instead: @import NAME from …".to_string();
        let Ok(Selector::Module { lang, path }) = self.selector() else { return names };
        if !matches!(self.peek(), Tok::Kw(Kw::As)) {
            return names;
        }
        self.bump();
        let Ok(alias) = self.name("") else { return names };
        let module = path.iter().map(|n| &*n.text).collect::<Vec<_>>().join(".");
        // ts runs in the js session, and `ts.pkg` is `js.pkg` (13.5).
        fn family(t: &str) -> &str {
            match canonical_tag(t) {
                "ts" => "js",
                other => other,
            }
        }
        let block = canonical_tag(tag);
        match (family(tag), family(&lang.text)) {
            ("py", "py") if module == *alias.text => format!("use import {module} inside @py blocks"),
            ("py", "py") => format!("use import {module} as {} inside @py blocks", alias.text),
            ("js", "js") => format!("use const {} = require({module:?}) inside @{block} blocks", alias.text),
            _ => names,
        }
    }

    /// `@tag`, `@tag.label`, `label`, `lang.seg.seg`, `v2` (4.1).
    fn selector(&mut self) -> Result<Selector, Diag> {
        let t = self.bump();
        let span = t.span;
        match t.kind.clone() {
            Tok::AtTag(tag) => {
                let tag = Name::new(tag, span);
                if matches!(self.peek(), Tok::Op(Op::Dot)) {
                    self.bump();
                    if matches!(self.peek(), Tok::Str(_)) {
                        return Err(Diag::new("a block label can't be a string", self.span()).hint(LABEL_HINT));
                    }
                    let label = self.segment()?;
                    Ok(Selector::Exact { tag, label })
                } else {
                    Ok(Selector::Union { tag })
                }
            }
            Tok::Ident(n) => {
                if matches!(self.peek(), Tok::Op(Op::Dot)) {
                    let lang = Name::new(n, span);
                    let mut path = Vec::new();
                    while matches!(self.peek(), Tok::Op(Op::Dot)) {
                        self.bump();
                        path.push(self.segment()?);
                    }
                    Ok(Selector::Module { lang, path })
                } else if &*n == "v2" {
                    Ok(Selector::V2 { span })
                } else {
                    Ok(Selector::Label { label: Name::new(n, span) })
                }
            }
            Tok::Str(_) => Err(Diag::new("a block label can't be a string", span).hint(LABEL_HINT)),
            other => Err(Diag::new(format!("expected a selector (@py, a block label, or py.module), found {other}"), span)),
        }
    }

    fn segment(&mut self) -> Result<Name, Diag> {
        let t = self.bump();
        match t.kind.clone() {
            Tok::Ident(n) | Tok::Str(n) => Ok(Name::new(n, t.span)),
            other => Err(Diag::new(format!("expected a name after `.`, found {other}"), t.span)),
        }
    }

    fn name(&mut self, what: &str) -> Result<Name, Diag> {
        let t = self.bump();
        match t.kind.clone() {
            Tok::Ident(n) => Ok(Name::new(n, t.span)),
            other => Err(Diag::new(format!("expected {what}, found {other}"), t.span)),
        }
    }
}

/// Whether `ascii`, an input method's form typed with the method off (3.2), fits where the
/// directive's lexer stopped, after `toks`, `depth` braces deep, with `after` left on the line:
/// so typing it gets the directive further. In the list a name's `_`, a quote, `,`, `$` (its own
/// hint says to quote it), `}`, and @export's `*`; the list's `{` or the `*` right after the word; after an
/// @import's names `from`'s `@`, then a selector's `.` and `_`, and a quote after a module path's
/// dot (`py."os.path"`); `#` where the comment leaves the directive whole.
fn fits(ascii: char, toks: &[DTok], depth: i32, after: &str) -> bool {
    let last = toks.last().map(|t| &t.kind);
    let from = |k: &Tok| matches!(k, Tok::Kw(Kw::From));
    let export = matches!(toks, [DTok { kind: Tok::DirExport, .. }, ..]);
    let selector = depth <= 0 && matches!(toks, [DTok { kind: Tok::DirImport, .. }, ..]) && toks.iter().any(|t| from(&t.kind));
    let segment = matches!(last, Some(Tok::Ident(_) | Tok::AtTag(_) | Tok::Str(_)));
    let dot = matches!(last, Some(Tok::Op(Op::Dot)));
    match ascii {
        '{' => toks.len() == 1,
        ',' | '}' | '$' => depth > 0,
        '*' => export && (depth > 0 || toks.len() == 1),
        '_' => depth > 0 || selector && (last.is_some_and(from) || dot),
        // A quoted part only after a module path's dot: `py."os.path"`, not `from "x"` or `@py."x"`.
        '"' | '\'' => depth > 0 || selector && dot && toks.len() >= 2 && matches!(toks[toks.len() - 2].kind, Tok::Ident(_)),
        '@' => selector && last.is_some_and(from),
        '.' => selector && segment,
        // In a list that goes on below, after an @export's name or list, after an @import's selector.
        '#' if depth > 0 => !after.contains(['}', '\u{FF5D}']),
        '#' => export && (toks.len() == 2 || matches!(last, Some(Tok::RBrace))) || selector && segment,
        _ => false,
    }
}

const UNCLOSED_LIST_HINT: &str = "end the list with }";
const COMMA_HINT: &str = "separate names with a comma: ,";
const EXPORT_LIST_HINT: &str = "the list has names alone, as in { f, g }";
const IMPORT_LIST_HINT: &str = "the list has names, as in { f, g as h }";

/// What to do about `found` where a directive's list has an item already; `list` is what that list holds.
fn after_item_hint(found: &Tok, list: &'static str) -> &'static str {
    match found {
        Tok::Ident(_) | Tok::Kw(_) | Tok::Str(_) | Tok::Op(Op::Star) => COMMA_HINT,
        _ => list,
    }
}

/// JavaScript's `export { show as pyshow }`: the hint, with the item as it is written: a quoted name keeps its quotes (`"$x"`).
fn rename_hint(item: Option<&Tok>) -> String {
    let name = match item {
        Some(Tok::Ident(n)) => n.to_string(),
        Some(Tok::Kw(k)) => k.as_str().to_string(),
        Some(Tok::Str(n)) => format!("{:?}", &**n),
        _ => "name".to_string(),
    };
    format!("@export can't rename: export {name} and rename it where it is imported, as in import {name} as other from …")
}

fn push_export(exports: &mut Exports, text: Rc<str>, span: Span) -> Result<(), Diag> {
    if let Some(prev) = exports.items.iter().find(|e| e.text == text) {
        return Err(Diag::new(format!("'{text}' is exported twice"), span).note("first exported here", prev.span));
    }
    exports.items.push(ExportItem { text, span });
    Ok(())
}

/// A one-line string literal at the start of `rest` (which begins with its quote), with the
/// escape rules of 3.5; `raw` strings have none. Returns (decoded text, byte length), or an
/// error message and the byte offset it points at.
fn dir_string(rest: &str, raw: bool) -> Result<(String, usize), (String, usize)> {
    let quote = rest.chars().next().unwrap_or('"');
    let number = |digits: &str| u32::from_str_radix(digits, 16).ok();
    let mut chars = rest.char_indices().skip(1);
    while let Some((i, c)) = chars.next() {
        if c == quote {
            let text = &rest[1..i];
            return Ok((if raw { text.to_string() } else { super::lexer::decode(text) }, i + 1));
        }
        if c != '\\' || raw {
            continue;
        }
        let after = &rest[i + 1..];
        let len = match after.chars().next() {
            Some('n' | 't' | 'r' | '0' | '\\' | '"' | '\'' | '$') => 1,
            Some('x') if after.get(1..3).and_then(number).is_some() => 3,
            Some('x') => return Err(("\\x takes exactly 2 hex digits".into(), i)),
            Some('u') => {
                let hex = after[1..].strip_prefix('{').and_then(|t| t.split_once('}')).map_or("", |(hex, _)| hex);
                if !(1..=6).contains(&hex.len()) || number(hex).and_then(char::from_u32).is_none() {
                    return Err(("\\u{…} must name a Unicode scalar value in 1 to 6 hex digits".into(), i));
                }
                hex.len() + 3
            }
            Some(e) => return Err((format!("unknown escape \\{e}"), i)),
            None => break,
        };
        chars.nth(len - 1);
    }
    Err(("unterminated string".into(), 0))
}

/// Compiled blocks' directive rules (4.5, 15.2), checked statically so `v2 check` finds them: a
/// block without `@export` runs as a program and can't import; imports name functions, never
/// `*`; every local name must be an identifier of the block's language, because V2 generates a
/// function with that name (15.4).
fn compiled_directives(d: &Directives, tag: &str) -> Result<(), Diag> {
    let lang = match canonical_tag(tag) {
        "c" => "C",
        "cpp" => "C++",
        "zig" => "Zig",
        "go" => "Go",
        _ => "Rust",
    };
    for import in &d.imports {
        if d.exports.is_none() {
            return Err(Diag::new("a compiled block without @export runs as a program and can't @import", import.span)
                .hint("export a function from this block, or call the other language from V2 code"));
        }
        for (local, span) in import.names() {
            if !native_ident(lang, &local) {
                return Err(Diag::new(format!("'{local}' is not a valid {lang} identifier — rename it with 'as'"), span));
            }
        }
    }
    if let Some(ex) = &d.exports {
        for item in &ex.items {
            if !native_ident(lang, &item.text) {
                return Err(Diag::new(format!("'{}' is not a valid {lang} identifier", item.text), item.span)
                    .hint("rename the function, or export a wrapper with a plain name"));
            }
        }
    }
    Ok(())
}

/// Indentation in words: `1 tab`, `4 spaces`, `1 tab and 2 spaces`.
fn indent_words(lead: &str) -> String {
    let count = |c: char, one: &str, many: &str| match lead.chars().filter(|&x| x == c).count() {
        0 => None,
        1 => Some(format!("1 {one}")),
        n => Some(format!("{n} {many}")),
    };
    let parts: Vec<String> = [count('\t', "tab", "tabs"), count(' ', "space", "spaces")].into_iter().flatten().collect();
    if parts.is_empty() { "no indentation".to_string() } else { parts.join(" and ") }
}

/// An ASCII identifier that is not a keyword of `lang` (C11, C++17, Rust 2021 strict and
/// reserved keywords, Zig's keywords and the primitive type names it won't let a name shadow, Go's
/// keywords, `init`, which Go reserves, and the predeclared types its generated code names).
fn native_ident(lang: &str, name: &str) -> bool {
    const C: &[&str] = &[
        "auto", "break", "case", "char", "const", "continue", "default", "do", "double", "else", "enum", "extern",
        "float", "for", "goto", "if", "inline", "int", "long", "register", "restrict", "return", "short", "signed",
        "sizeof", "static", "struct", "switch", "typedef", "union", "unsigned", "void", "volatile", "while", "_Alignas",
        "_Alignof", "_Atomic", "_Bool", "_Complex", "_Generic", "_Imaginary", "_Noreturn", "_Static_assert",
        "_Thread_local",
    ];
    const RUST: &[&str] = &[
        "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern", "false", "fn",
        "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return", "self", "Self",
        "static", "struct", "super", "trait", "true", "type", "unsafe", "use", "where", "while", "abstract", "become",
        "box", "do", "final", "macro", "override", "priv", "try", "typeof", "unsized", "virtual", "yield",
    ];
    const ZIG: &[&str] = &[
        "addrspace", "align", "allowzero", "and", "anyframe", "anytype", "asm", "async", "await", "break", "callconv",
        "catch", "comptime", "const", "continue", "defer", "else", "enum", "errdefer", "error", "export", "extern", "fn",
        "for", "if", "inline", "linksection", "noalias", "noinline", "nosuspend", "opaque", "or", "orelse", "packed",
        "pub", "resume", "return", "struct", "suspend", "switch", "test", "threadlocal", "try", "union", "unreachable",
        "usingnamespace", "var", "volatile", "while", "anyerror", "anyopaque", "bool", "comptime_float", "comptime_int",
        "false", "isize", "noreturn", "null", "true", "type", "undefined", "usize", "void", "c_char", "c_short",
        "c_ushort", "c_int", "c_uint", "c_long", "c_ulong", "c_longlong", "c_ulonglong", "c_longdouble", "f16", "f32",
        "f64", "f80", "f128",
    ];
    // Go's keywords, `init`, and the predeclared types the generated code names (numbers, bool,
    // string, error: a package-level function of that name would hide one from it); its builtin
    // functions (`max`, `copy`, `delete`) and `any` are names a package may take, which the
    // generated code doesn't use.
    const GO: &[&str] = &[
        "break", "case", "chan", "const", "continue", "default", "defer", "else", "fallthrough", "for", "func", "go",
        "goto", "if", "import", "interface", "map", "package", "range", "return", "select", "struct", "switch", "type",
        "var", "init", "bool", "byte", "error", "float32", "float64", "int", "int8", "int16", "int32", "int64", "rune",
        "string", "uint", "uint8", "uint16", "uint32", "uint64", "uintptr",
    ];
    let mut chars = name.chars();
    let ident = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    // Zig's integer types are `i` or `u` and a width: `i7`, `u64`.
    let zig_int = |n: &str| n.len() > 1 && n.starts_with(['i', 'u']) && n[1..].bytes().all(|b| b.is_ascii_digit());
    let keyword = match lang {
        "C" => C.contains(&name),
        "C++" => C.contains(&name) || crate::ffi::cdecl::CPP_KEYWORDS.contains(&name),
        "Zig" => ZIG.contains(&name) || zig_int(name),
        "Go" => GO.contains(&name),
        _ => RUST.contains(&name),
    };
    ident && !keyword && name != "_"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::lexer::lex;
    use std::path::PathBuf;

    /// Lex `src`, take its first block (tag, raw body) and process it.
    fn processed(src: &str) -> Result<(Processed, SourceMap), Diag> {
        let mut sm = SourceMap::new();
        let id = sm.add(PathBuf::from("t.v2"), "t.v2".into(), src);
        let toks = lex(&sm, id)?;
        let tag = toks.iter().find_map(|t| if let Tok::BlockHead { tag, .. } = &t.tok { Some(tag.clone()) } else { None }).expect("a block head");
        let raw = toks.iter().find_map(|t| if let Tok::BlockBody(b) = &t.tok { Some(b.clone()) } else { None }).expect("a block body");
        let p = process(&sm, &raw, &tag)?;
        Ok((p, sm))
    }

    fn run(src: &str) -> Result<(Processed, SourceMap), String> {
        processed(src).map_err(|d| d.message)
    }

    /// The diagnostic for the first block in `src`.
    fn diag(src: &str) -> Diag {
        processed(src).err().unwrap_or_else(|| panic!("expected an error for {src:?}"))
    }

    fn err(src: &str) -> String {
        diag(src).message
    }

    #[test]
    fn docs_example_from_4_4() {
        let src = "\n\n\n\n\n\n\n\n\n@py stats {\n    def spread(xs):\n        return max(xs) - min(xs)\n    @export { spread }\n}\n";
        let (p, _) = run(src).unwrap();
        assert_eq!(&*p.body, "def spread(xs):\n    return max(xs) - min(xs)\n\n");
        assert_eq!(p.loc.body_first_line, 11);
        assert_eq!(p.loc.body_col, 5);
        assert_eq!(p.loc.dedent_width, 4);
        assert_eq!(p.loc.line_count, 3);
        assert!(p.loc.kept.is_empty());
        let ex = p.directives.exports.unwrap();
        assert_eq!(ex.items.len(), 1);
        assert_eq!(&*ex.items[0].text, "spread");
    }

    #[test]
    fn one_line_and_header_line_bodies() {
        let (p, _) = run("let x = @py(data) { sum(data) / len(data) }").unwrap();
        assert_eq!(&*p.body, "sum(data) / len(data)\n");
        assert_eq!((p.loc.body_first_line, p.loc.body_col), (1, 21));
        assert!(p.directives.exports.is_none());
        // A multi-line block's code starts on the line after its `{` (3.7); blanks may follow it.
        assert_eq!(run("@py { x = 1\n    y = 2\n}").err().as_deref(), Some("a multi-line block starts on the line after its {"));
        assert_eq!(&*run("@py {   \r\n    y = 2\n}").unwrap().0.body, "y = 2\n");
        let (p, _) = run("@py {}").unwrap();
        assert_eq!(&*p.body, "");
    }

    #[test]
    fn fence_bodies() {
        let (p, _) = run("@py report ```\n    template = \"{ unbalanced\"\n    @export { render }\n```\n").unwrap();
        assert_eq!(&*p.body, "template = \"{ unbalanced\"\n\n");
        assert_eq!(p.loc.body_first_line, 2);
        assert_eq!(p.directives.exports.unwrap().items[0].text.as_ref(), "render");
    }

    #[test]
    fn directives_are_exact_tokens_and_escapes_lose_one_at() {
        let src = "@py {\n    @exporter\n    @export_json\n    def f(): pass\n    s = '''\n@@export { x }\n@@import y\n'''\n}";
        let (p, _) = run(src).unwrap();
        assert!(p.directives.exports.is_none(), "decorators are foreign code");
        assert_eq!(&*p.body, "@exporter\n@export_json\ndef f(): pass\ns = '''\n@export { x }\n@import y\n'''\n");
        assert_eq!(p.loc.kept.as_ref(), &[5, 6, 7]);
    }

    #[test]
    fn multi_line_export_lists_keep_line_numbers() {
        let src = "@py {\n    def a(): pass\n    @export {\n        a,\n        b, # comment\n    }  // trailing\n    def b(): pass\n}";
        let (p, _) = run(src).unwrap();
        assert_eq!(&*p.body, "def a(): pass\n\n\n\n\ndef b(): pass\n");
        let ex = p.directives.exports.unwrap();
        let names: Vec<&str> = ex.items.iter().map(|e| &*e.text).collect();
        assert_eq!(names, vec!["a", "b"]);
    }

    #[test]
    fn imports_inside_blocks() {
        let src = "@js {\n  @import { square, \"odd-name\" as odd } from @py.calc\n  @import { mean } from py.statistics\n  @import { log } from v2\n  @import { format } from js.\"date-fns\"\n}";
        let (p, _) = run(src).unwrap();
        let imps = &p.directives.imports;
        assert_eq!(imps.len(), 4);
        assert!(matches!(&imps[0].selector, Selector::Exact { tag, label } if &*tag.text == "py" && &*label.text == "calc"));
        assert!(matches!(&imps[0].items, ImportItems::Names(v) if v.len() == 2 && v[1].alias.as_ref().unwrap().text.as_ref() == "odd"));
        assert!(matches!(&imps[1].selector, Selector::Module { lang, path } if &*lang.text == "py" && path.len() == 1));
        assert!(matches!(&imps[2].selector, Selector::V2 { .. }));
        assert!(matches!(&imps[3].selector, Selector::Module { path, .. } if &*path[0].text == "date-fns"), "quoted package segments stay");
        // Every line was a directive, so no line has text: the body is "" (4.4).
        assert_eq!(&*p.body, "");
        assert_eq!(p.loc.line_count, 4);
    }

    #[test]
    fn directive_errors() {
        assert_eq!(err("@py {\n @export {}\n}"), "an @export list can't be empty");
        assert_eq!(err("@py {\n @export { f, f }\n}"), "'f' is exported twice");
        // In a brace block, an unclosed `@export {` also leaves the block open; a fence shows the
        // directive's own error.
        assert_eq!(err("@py {\n @export { f\n}"), "@py block is never closed");
        assert_eq!(err("@py ```\n @export { f\n```\n"), "unterminated @export list");
        assert_eq!(err("@py {\n @export { f } g\n}"), "unexpected text after the directive");
        assert_eq!(err("@py {\n @import calc as c\n}"), "the whole-module form, import PACKAGE as NAME, is only valid in V2 code");
        assert_eq!(err("@py {\n @import { a }\n}"), "expected `from` after the @import list");
    }

    /// The exported names of the first block in `src`.
    fn exported(src: &str) -> Vec<String> {
        let (p, _) = run(src).unwrap();
        p.directives.exports.map(|e| e.items.iter().map(|i| i.text.to_string()).collect()).unwrap_or_default()
    }

    #[test]
    fn review_0_4_regressions() {
        // Quoted directive items follow the V2 string rules (3.5).
        assert_eq!(exported("@js {\n  @export { \"n\\n\", \"nn\" }\n}"), vec!["n\n", "nn"]);
        assert_eq!(err("@js {\n  @export { \"a\\x41\", \"aA\" }\n}"), "'aA' is exported twice");
        assert_eq!(err("@js {\n  @export { \"a\\d\" }\n}"), "unknown escape \\d");
        assert_eq!(exported("@js {\n  @export { \"\\u{24}helper\" }\n}"), vec!["$helper"]);
        assert_eq!(exported("@js {\n  @export { r\"a\\b\" }\n}"), vec!["a\\b"]);
        assert_eq!(err("@js {\n  @export { b\"x\" }\n}"), "unknown string prefix `b` in a directive");
        // Tags start with a letter or `_`.
        assert_eq!(err("@js {\n  @import { a } from @1py\n}"), "expected a language tag after @");
        // Keywords are names to a directive, and after a `.`; not as an alias.
        assert_eq!(exported("@py {\n  @export { for }\n}"), vec!["for"]);
        assert!(run("@js {\n  @import { from, in as within } from @py\n}").is_ok());
        assert_eq!(err("@js {\n  @import { a } from for\n}"), "expected a selector (@py, a block label, or py.module), found keyword `for`");
        assert_eq!(err("@js {\n  @import { a as for } from @py\n}"), "expected a name after `as`, found keyword `for`");
        assert!(run("@js {\n  @import { a } from py.import\n}").is_ok());
        assert!(run("@js {\n  @import { \"from\" } from @py\n}").is_ok());
        // The first @export's own span is recorded.
        let (p, sm) = run("@py {\n    def f(): pass\n    @export { f }\n}").unwrap();
        let at = p.directives.exports.unwrap().at.unwrap();
        assert_eq!(sm.line_col(at.file, at.lo), (3, 5));
    }

    #[test]
    fn a_whole_module_is_imported_by_the_blocks_own_language() {
        // 4.4, 4.5, 13.7: a block's `@import` takes names only; the hint names the language's
        // own import when the module is the block's language.
        for (src, hint) in [
            ("@py {\n  @import py.numpy as np\n}", "use import numpy as np inside @py blocks"),
            ("@python {\n  @import py.os.path as p\n}", "use import os.path as p inside @py blocks"),
            ("@py {\n  @import py.os as os\n}", "use import os inside @py blocks"),
            ("@js {\n  @import js.\"date-fns\" as dfns\n}", "use const dfns = require(\"date-fns\") inside @js blocks"),
            ("@ts {\n  @import ts.lodash as _\n}", "use const _ = require(\"lodash\") inside @ts blocks"),
            ("@js {\n  @import py.numpy as np\n}", "import names instead: @import NAME from …"),
            ("@c {\n  @import py.numpy as np\n}", "import names instead: @import NAME from …"),
            ("@py {\n  @import calc as c\n}", "import names instead: @import NAME from …"),
            ("@py {\n  @import py.numpy\n}", "import names instead: @import NAME from …"),
        ] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.hint.as_deref()), ("the whole-module form, import PACKAGE as NAME, is only valid in V2 code", Some(hint)), "{src}");
            assert_eq!((d.span.line, d.span.col), (2, 3), "at the @import: {src}");
        }
    }

    #[test]
    fn a_slip_in_a_directives_list_has_a_hint_of_its_own() {
        // 4.4: a line with a list is V2's, so what is wrong with it is never answered with @@export.
        let block = |line: &str| format!("@py ```\n def f(): pass\n def g(): pass\n {line}\n```\n");
        let (comma, alone, unclosed) = ("separate names with a comma: ,", "the list has names alone, as in { f, g }", "end the list with }");
        // (An `@import` may rename.)
        let names = "the list has names, as in { f, g as h }";
        let from = "say where the names come from: from @py, from a block's label, or from py.module";
        for (line, message, hint) in [
            ("@export { f g }", "expected `,` or `}` in the @export list, found name `g`", Some(comma)),
            ("@export { f \"g\" }", "expected `,` or `}` in the @export list, found string", Some(comma)),
            ("@export { f * }", "expected `,` or `}` in the @export list, found `*`", Some(comma)),
            ("@export { f.g }", "expected `,` or `}` in the @export list, found `.`", Some(alone)),
            ("@export { , f }", "expected a name in the @export list, found `,`", Some(alone)),
            ("@export { f() }", "unexpected character '(' in a directive", Some(alone)),
            ("@export { f: g }", "unexpected character ':' in a directive", Some(alone)),
            ("@export { f; g }", "unexpected character ';' in a directive", Some(comma)),
            ("@export { f", "unterminated @export list", Some(unclosed)),
            ("@export { f,", "unterminated @export list", Some(unclosed)),
            ("@export { }", "an @export list can't be empty", Some("name what the block gives, as in @export f, or write @export * for every function it defines")),
            ("@import { f g } from calc", "expected `,` or `}` in the @import list, found name `g`", Some(comma)),
            ("@import { f() } from calc", "unexpected character '(' in a directive", Some(names)),
            ("@import { f, * } from calc", "expected a name in the @import list, found `*`", Some(names)),
            ("@import { f", "unterminated @import list", Some(unclosed)),
            ("@import { } from calc", "@import needs a list of names", Some("list the names: @import { mean, median } from …")),
            ("@import { f }", "expected `from` after the @import list", Some(from)),
            ("@import { f } form calc", "expected `from` after the @import list", Some(from)),
            ("@import { f as for } from calc", "expected a name after `as`, found keyword `for`", None),
        ] {
            let d = diag(&block(line));
            assert_eq!((d.message.as_str(), d.hint.as_deref()), (message, hint), "{line}");
        }
        let twice = diag(&block("@export { f, f }"));
        assert_eq!((twice.message.as_str(), twice.hint), ("'f' is exported twice", None), "the note shows the first");
    }

    #[test]
    fn only_an_import_list_has_renames() {
        // DOCS 6.2: `@import { name [as alias], … }`; an @export can't rename.
        let block = |line: &str| format!("@js {{\n    {line}\n    f()\n}}");
        for (item, message) in [
            ("sq: s", "unexpected character ':' in a directive"),
            ("sq = s", "unexpected character '=' in a directive"),
            ("sq => s", "unexpected character '=' in a directive"),
            ("sq.s", "expected `,` or `}` in the @import list, found `.`"),
            (", sq", "expected a name in the @import list, found `,`"),
        ] {
            for (line, message, hint) in [
                (format!("@import {{ {item} }} from calc"), message.to_string(), "the list has names, as in { f, g as h }"),
                (format!("@export {{ {item} }}"), message.replace("@import", "@export"), "the list has names alone, as in { f, g }"),
            ] {
                let d = diag(&block(&line));
                assert_eq!((d.message, d.hint.as_deref()), (message, Some(hint)), "{line}");
            }
        }
        assert!(crate::syntax::parser::parse_str(&block("@import { f, g as h } from calc")).is_ok());
    }

    #[test]
    fn a_directive_line_that_doesnt_parse_says_how_to_escape_it() {
        // 4.4: a CSS @import in a template literal or a docstring is read as V2's line; the
        // error says how to write the block's own.
        let hint = "a line that starts with @import is V2's, as in @import f from @py; for code of the block's own language that starts with @import (a CSS @import in a string), write @@import";
        for src in ["@js {\n  const css = `\n@import url(\"theme.css\");\n`\n}", "@py {\n  s = '''\n@import \"theme.css\";\n'''\n}"] {
            assert_eq!(diag(src).hint.as_deref(), Some(hint), "{src}");
        }
        assert_eq!(
            diag("@py {\n  def show(): pass\n  @export { show as pyshow }\n}").hint.as_deref(),
            Some("@export can't rename: export show and rename it where it is imported, as in import show as other from …")
        );
        // The line escaped is the block's own.
        let (p, _) = run("@js {\n  const css = `\n@@import url(\"theme.css\");\n`\n}").unwrap();
        assert!(p.body.contains("\n@import url(\"theme.css\");\n"), "{:?}", p.body);
        // Round 20: an input method's comma or space in a list is its slip, with the lexer's hint
        // (3.2); a backtick keeps this one.
        let both = |src: &str| {
            let d = diag(src);
            (d.message, d.hint.unwrap_or_default())
        };
        assert_eq!(
            both("@py {\n    @export { f\u{FF0C} g }\n    def f(): pass\n}"),
            ("unexpected character '\u{FF0C}' (a full-width ',' from an input method) in a directive".into(), "type , with the input method off".into())
        );
        assert_eq!(both("@py {\n    @export { f\u{3000}}\n    def f(): pass\n}"), ("unexpected character U+3000 (an ideographic space) in a directive".into(), "type a plain space instead".into()));
        assert_eq!(both("@py {\n    @export { f\u{200B}}\n    def f(): pass\n}").1, "delete it");
        assert_eq!(both("@py {\n    @export { \u{201C}f\u{201D} }\n    def f(): pass\n}").1, "use a straight quote: \" or '");
        assert_eq!(both("@js {\n  @import { `a` } from @py\n}").1, hint);
        // Any other character, or one outside the list, keeps it: a docstring's line is the
        // block's own text, and `｀` or `～` typed as ASCII is no better.
        let export = "a line that starts with @export is V2's, as in @export f; for code of the block's own language that starts with @export, write @@export";
        let doc = "@py {\n    def f():\n        \"\"\"Shown.\n        @export \u{2013} marks it\n        \"\"\"\n}";
        assert_eq!(both(doc), ("unexpected character '\u{2013}' (a dash) in a directive".into(), export.into()));
        for c in ['\u{2013}', '\u{D7}', '\u{F7}', '\u{FF40}', '\u{FF5E}'] {
            assert_eq!(both(&format!("@py {{\n    @export {{ f{c} }}\n    def f(): pass\n}}")).1, export, "{c}");
        }
        // Round 20d: a slip after the list is one too (`from　@py`); an input method's form only
        // where its ASCII fits, and `；` in a list gets the comma. Each hint, followed, parses.
        let in_js = |line: &str| format!("@js {{\n  {line}\n}}");
        let in_py = |line: &str| format!("@py {{\n    def f(): pass\n    def g(): pass\n    def _g(): pass\n    {line}\n}}");
        let in_fence = |line: &str| format!("@py ```\n    def f(): pass\n    {line}\n```\n");
        let space = "type a plain space instead";
        let input = |c: char| format!("type {c} with the input method off");
        for (src, said, followed) in [
            (in_js("@import { f }\u{3000}from @py"), space.to_string(), in_js("@import { f } from @py")),
            (in_js("@import { f } from\u{3000}@py"), space.to_string(), in_js("@import { f } from @py")),
            (in_js("@import { f } from\u{A0}@py"), space.to_string(), in_js("@import { f } from @py")),
            (in_js("@import { f } from \u{FF20}py"), input('@'), in_js("@import { f } from @py")),
            (in_js("@import { f } from @py\u{200B}"), "delete it".to_string(), in_js("@import { f } from @py")),
            (in_js("@import { join } from py.\u{201C}os.path\u{201D}"), "use a straight quote: \" or '".to_string(), in_js("@import { join } from py.\"os.path\"")),
            (in_js("@import { join } from py\u{FF0E}os.path"), input('.'), in_js("@import { join } from py.os.path")),
            (in_js("@import { join } from py.\u{FF02}os.path\""), input('"'), in_js("@import { join } from py.\"os.path\"")),
            (in_js("@import { f } from @py \u{FF03} the function"), input('#'), in_js("@import { f } from @py # the function")),
            (in_py("@export { f } \u{FF03} x"), input('#'), in_py("@export { f } # x")),
            (in_py("@export {\n        f, \u{FF03} the function\n        g\n    }"), input('#'), in_py("@export {\n        f, # the function\n        g\n    }")),
            (in_py("@export { f\u{FF1B} g }"), "separate names with a comma: ,".to_string(), in_py("@export { f, g }")),
            (in_py("@export { f, \u{FF3F}g }"), input('_'), in_py("@export { f, _g }")),
            (in_py("@export { f\u{FF0C} g }"), input(','), in_py("@export { f, g }")),
            (in_py("@export {f\u{FF0C} g}"), input(','), in_py("@export {f, g}")),
            (in_fence("@export { \u{FF02}f\" }"), input('"'), in_fence("@export { \"f\" }")),
            (in_py("@export { \u{FF0A} }"), input('*'), in_py("@export { * }")),
            // A brace block's own braces are ASCII ones, so the list's two go together; a fence
            // doesn't count them.
            (in_py("@export \u{FF5B}f\u{FF0C} g\u{FF5D}"), "type { and } with the input method off".to_string(), in_py("@export {f\u{FF0C} g}")),
            (in_fence("@export \u{FF5B} f }"), input('{'), in_fence("@export { f }")),
            (in_fence("@export { f \u{FF5D}"), input('}'), in_fence("@export { f }")),
        ] {
            assert_eq!(both(&src).1, said, "{src:?}");
            if let Err(e) = run(&followed) {
                assert_eq!(said, "type { and } with the input method off", "{followed:?}: {e}");
            }
        }
        // A form whose ASCII doesn't fit where it stands (a `(`, a `.` or a digit in the list, a
        // `#` that would hide the `}`), and a slip before the `{`: the @@export hint.
        for src in [
            in_py("@export { f\u{FF08}\u{FF09} }"),
            in_py("@export { f\u{FF0E}g }"),
            in_py("@export { f, \u{FF11} }"),
            in_py("@export { f \u{FF03} x }"),
            in_py("@export { f } \u{FF20}py"),
            in_py("@export { f } \u{FF1B}"),
            in_py("@export \u{3000}{ f }"),
        ] {
            assert_eq!(both(&src).1, export, "{src:?}");
        }
        assert_eq!(both(&in_js("@import { f } \u{FF20}py")).1, hint);
        assert_eq!(both(&in_js("@import { f } from py.\u{FF03}")).1, hint);
        // The fourth review: `＄` in a list leads to `$`'s own hint, which says to quote it; `＊`
        // is @export's only, and a quote only after a module path's dot.
        let quote = "write a name that isn't a V2 name in quotes";
        assert_eq!(both(&in_js("@import { \u{FF04}x } from @py")).1, input('$'));
        assert!(both(&in_js("@import { $x } from @py")).1.starts_with(quote));
        assert_eq!(both(&in_py("@export { \u{FF04}x }")).1, input('$'));
        assert!(both(&in_py("@export { $x }")).1.starts_with(quote));
        for line in ["@import { \u{FF0A} } from @py", "@import { f } from \u{FF02}x\"", "@import { f } from @py.\u{FF02}x\""] {
            assert_eq!(both(&in_js(line)).1, hint, "{line:?}");
        }
    }

    #[test]
    fn names_that_arent_v2_names_are_quoted_in_hints() {
        // 4.4, round 17: the rename hint keeps the item as each list writes it, so its import
        // works when copied, and a bare `$x` in a list gets the list's quoted form.
        let hint = |src: &str| diag(src).hint.unwrap_or_else(|| panic!("no hint for {src:?}"));
        let rename = |name: &str| format!("@export can't rename: export {name} and rename it where it is imported, as in import {name} as other from …");
        assert_eq!(hint("@js d {\n  const $x = 1\n  @export { \"$x\" as dx }\n}"), rename("\"$x\""));
        assert_eq!(hint("@js d {\n  @export \"$x\" as dx\n}"), rename("\"$x\""));
        assert_eq!(hint("@js d {\n  @export { from as f }\n}"), rename("from"));
        assert_eq!(hint("@js d {\n  @export { show as $s }\n}"), rename("show"));
        for list in ["{ $x }", "$x"] {
            assert_eq!(hint(&format!("@js d {{\n  @export {list}\n}}")), "write a name that isn't a V2 name in quotes: \"$x\"", "{list}");
        }
        // A block's own list gets the alias form, which Python needs (it binds an imported name
        // only as a Python name): the alias written, else the name without its `$` when that is
        // a V2 and a Python name, else `other`. After `as` goes a plain name.
        let quoted = |item: &str| format!("write a name that isn't a V2 name in quotes, with a plain name after as: {item}");
        assert_eq!(hint("@py u {\n  @import $x from d\n}"), quoted("\"$x\" as x"));
        for (tag, list, item) in [
            ("py", "$x", "\"$x\" as x"),
            ("js", "$x", "\"$x\" as x"),
            ("ts", "a, $el", "\"$el\" as el"),
            ("py", "$x as dx", "\"$x\" as dx"),
            ("py", "$class", "\"$class\" as other"),
            ("py", "$None", "\"$None\" as other"),
            ("js", "$lambda", "\"$lambda\" as other"),
            ("py", "$from", "\"$from\" as other"),
            // An alias every adapter takes (round 17's second review): not js.js's words or a dunder.
            ("js", "$this", "\"$this\" as other"),
            ("ts", "$delete", "\"$delete\" as other"),
            ("py", "$__x__", "\"$__x__\" as other"),
            ("py", "$", "\"$\" as other"),
            ("py", "$$", "\"$$\" as other"),
        ] {
            assert_eq!(hint(&format!("@{tag} u {{\n  @import {{ {list} }} from d\n}}")), quoted(item), "@{tag} {list}");
        }
        assert_eq!(hint("@py u {\n  @import { show as $s } from d\n}"), "after as goes a plain name, without $: as s");
        assert_eq!(hint("@py u {\n  @import { show as $class } from d\n}"), "after as goes a plain name, without $: as other");
    }

    #[test]
    fn one_name_needs_no_braces() {
        // 4.4: `@export f`, `@import f from SELECTOR` are the lists of one.
        let (p, _) = run("@js {\n  @import mean from py.statistics // the mean\n  @import \"$x\" as dx from @js.d\n  @import from as start from @py\n  @export trim\n  @export \"$y\"   # and this\n  @export default\n  @export *\n}").unwrap();
        let imports: Vec<(String, u32)> = p.directives.imports.iter().flat_map(|i| i.names().into_iter().map(|(n, at)| (n.to_string(), at.line))).collect();
        assert_eq!(imports, [("mean".to_string(), 2), ("dx".to_string(), 3), ("start".to_string(), 4)]);
        assert!(matches!(&p.directives.imports[0].selector, Selector::Module { lang, .. } if &*lang.text == "py"));
        let ex = p.directives.exports.unwrap();
        assert_eq!(ex.items.iter().map(|i| &*i.text).collect::<Vec<_>>(), ["trim", "$y", "default"]);
        assert!(ex.star.is_some());
        assert_eq!(&*p.body, "", "each line is V2's");
        // What isn't one name says what it is.
        let (one, several) = ("expected the end of the line after @export's name, found `,`", "several names go in braces: @export { f, g }");
        let from = "say where the names come from: from @py, from a block's label, or from py.module";
        for (line, message, hint) in [
            ("@export f, g", one, several),
            ("@import f, g from @py", "expected `from` after @import's name, found `,`", "several names go in braces: @import { f, g } from …"),
            ("@export f as g", "expected the end of the line after @export's name, found keyword `as`", "@export can't rename: export f and rename it where it is imported, as in import f as other from …"),
            ("@import calc as c", "the whole-module form, import PACKAGE as NAME, is only valid in V2 code", "import names instead: @import NAME from …"),
            ("@import f from @py as g", "unexpected text after the directive", "a new name comes right after the old one, as in @import f as g from …"),
            ("@export f;", "unexpected character ';' in a directive", "the line ends without ;"),
            ("@export { f, g };", "unexpected character ';' in a directive", "the line ends without ;"),
            ("@import f from @py;", "unexpected character ';' in a directive", "the line ends without ;"),
            ("@export f; // all of it", "unexpected character ';' in a directive", "the line ends without ;"),
            ("@export f; f()", "unexpected character ';' in a directive", "a directive has a line of its own: what follows the ; goes on the next one"),
            ("@export f -- all of it", "unexpected character '-' in a directive", "a comment after a directive starts with # or //"),
            ("@import * from calc", "@import needs a list of names", "list the names: @import { mean, median } from …"),
            // A misspelled or missing `from` isn't the whole-module form.
            ("@import f form calc", "expected `from` after @import's name, found name `form`", from),
            ("@import f as g form calc", "expected `from` after @import's name, found name `form`", from),
            ("@import f py.math", "expected `from` after @import's name, found name `py`", from),
            ("@import js.path as from", "the whole-module form, import PACKAGE as NAME, is only valid in V2 code", "import names instead: @import NAME from …"),
            // The list form's hints, where the line is V2's already.
            ("@import f from\u{A0}@py", "unexpected character U+00A0 (a no-break space) in a directive", "type a plain space instead"),
            ("@import f from @py\u{200B}", "unexpected character U+200B (an invisible zero-width character) in a directive", "delete it"),
            ("@export f \u{FF03} all of it", "unexpected character '\u{FF03}' (a full-width '#' from an input method) in a directive", "type # with the input method off"),
            ("@export \u{FF0A}", "unexpected character '\u{FF0A}' (a full-width '*' from an input method) in a directive", "type * with the input method off"),
            ("@import f as $g from calc", "unexpected character '$' in a directive", "after as goes a plain name, without $: as g"),
            ("@export f as $g", "unexpected character '$' in a directive", "@export can't rename: export f and rename it where it is imported, as in import f as other from …"),
        ] {
            let d = diag(&format!("@py {{\n  {line}\n}}"));
            assert_eq!((d.message.as_str(), d.hint.as_deref()), (message, Some(hint)), "{line}");
        }
        for list in ["f", "{ f }"] {
            let twice = diag(&format!("@py {{\n  @export f\n  @export {list}\n}}"));
            assert_eq!((twice.message.as_str(), twice.hint), ("'f' is exported twice", None), "the note shows the first");
        }
        assert_eq!(diag("@py {\n  @import f from\n}").hint, None, "nothing of the block's own reads so");
        assert_eq!(err("@c {\n  @export \"f\"\n}"), "compiled blocks export functions by name");
        // A definition after @export: the name it gives is what goes there.
        for (tag, line, name) in [
            ("js", "@export function shout(n) {}", "shout"),
            ("js", "@export async function shout() {}", "shout"),
            ("js", "@export const shout = (n) => n", "shout"),
            ("js", "@export default shout;", "shout"),
            ("js", "@export default function () {}", "f"),
            ("ts", "@export class Shout {}", "Shout"),
            ("ts", "@export let loud: number = 1", "loud"),
            ("py", "@export def shout(n): pass", "shout"),
            ("lua", "@export local function shout(n) end", "shout"),
            ("rust", "@export pub fn shout(n: i64) {}", "shout"),
            ("go", "@export func Shout(n int64) {}", "Shout"),
            ("c", "@export int shout(int n) { return n; }", "shout"),
            ("py", "@export shout()", "shout"),
        ] {
            let hint = format!("@export only names what the block defines: write @export {name} on a line of its own");
            assert_eq!(diag(&format!("@{tag} {{\n  {line}\n}}")).hint, Some(hint), "{line}");
        }
    }

    #[test]
    fn the_blocks_own_at_lines_are_told_from_v2s() {
        // DOCS 4.1: what a language writes with `@import` and `@export` is its own code, or an error that names `@@`; never a
        // directive nobody asked for.
        for (tag, code) in [
            ("zig", "const std = @import(\"std\");"),
            ("zig", "@export(&f, .{ .name = \"f\" });"),
            ("py", "@export(\"f\")\ndef f(): pass"),
            ("py", "@export.route\ndef f(): pass"),
            ("py", "m = a @exported"),
            ("ruby", "puts @export if @import"),
            ("ruby", "if @export then\n  puts 1\nend"),
            ("ruby", "x = @export"),
            ("objc", "x = @import_table"),
            // In a comment or a string of its own, in a language that V2 doesn't know anywhere.
            ("lua", "-- @export pad"),
            ("lua", "-- @export { pad }"),
            ("lua", "function trim(s) return s end   -- the same as @export trim"),
            ("lua", "print([[in a block: @import f from m]])"),
            ("lua", "s = [==[ @export f ]==]"),
            ("js", "f() // @export f"),
            ("py", "f() # @import f from m"),
            ("sh", "echo or @import f from m"),
            ("sql", "select 1; -- see @import foo from bar"),
            ("ruby", "x = 1; @import f from @js"),
        ] {
            let (p, _) = run(&format!("@{tag} {{\n{code}\n}}")).unwrap_or_else(|e| panic!("{code}: {e}"));
            assert!(p.directives.exports.is_none() && p.directives.imports.is_empty(), "{code}");
            assert_eq!(&*p.body, format!("{code}\n"));
        }
        for (tag, code) in [
            ("py", "@export\ndef f(): pass"),
            ("js", "const css = `\n@import 'a.css';\n`"),
            ("js", "const css = `\n@import 'a.css'\n`"),
            ("js", "const css = `\n@import url(a.css);\n`"),
            ("ruby", "@export = 5"),
            ("ruby", "@import << 5"),
            ("ruby", "@export if x"),
            ("objc", "@import Foundation;"),
        ] {
            let d = diag(&format!("@{tag} {{\n{code}\n}}"));
            let word = if code.contains("@export") { "@@export" } else { "@@import" };
            assert!(d.hint.as_deref().is_some_and(|h| h.ends_with(&format!("write {word}"))), "{code}: {} {:?}", d.message, d.hint);
        }
        // After code on its line it is V2's in a place it can't be in.
        for (tag, code) in [
            ("js", "const f = (x) => x * 2; @export f"),
            ("js", "const f = (x) => x * 2; @export f;"),
            ("py", "x = 1; @export x"),
            ("py", "x = 1; @import f from @js"),
            ("js", "let x = 1; @import f as g from calc"),
            ("lua", "x = 1 @export x"),
            ("py", "f = lambda: 1; @export *"),
            ("c", "int f(int n) { return n + 1; } @export *"),
            ("ruby", "x = 1; @import { f } from @js"),
        ] {
            let word = if code.contains("@export") { "@export" } else { "@import" };
            assert_eq!(err(&format!("@{tag} {{ {code} }}")), format!("{word} goes on a line of its own"), "{code}");
        }
    }

    #[test]
    fn labels_in_selectors_are_names() {
        // 3.7, 4.1: a string where a block label would be is an error; quoted package segments stay.
        for src in ["@js {\n  @import { f } from \"odd name\"\n}", "@js {\n  @import { f } from @py.\"odd name\"\n}"] {
            let d = diag(src);
            assert_eq!((d.message.as_str(), d.hint.as_deref()), ("a block label can't be a string", Some(LABEL_HINT)), "{src}");
        }
        assert!(run("@js {\n  @import { f } from py.\"my_mod\"\n}").is_ok());
        assert!(run("@js {\n  @import { f } from @py.calc\n}").is_ok());
    }

    #[test]
    fn compiled_directive_rules_are_static() {
        // 4.5, 15.2: v2 check finds these; they are no longer BuildErrors at load.
        let err = |src: &str| run(src).err().unwrap_or_default();
        assert_eq!(err("@c {\n    @import { mean } from py.statistics\n    int main(void) { return 0; }\n}"),
            "a compiled block without @export runs as a program and can't @import");
        assert_eq!(err("@rust {\n    @import { * } from stats\n    fn f() {}\n    @export { f }\n}"), "@import needs a list of names");
        assert_eq!(err("@cpp {\n    @import { delete } from stats\n    void f() {}\n    @export { f }\n}"),
            "'delete' is not a valid C++ identifier — rename it with 'as'");
        assert_eq!(err("@rust {\n    @import { mean as fn } from stats\n    fn f() {}\n    @export { f }\n}"),
            "'fn' is not a valid Rust identifier — rename it with 'as'");
        assert_eq!(err("@c {\n    @import { café } from stats\n    void f(void) {}\n    @export { f }\n}"),
            "'café' is not a valid C identifier — rename it with 'as'");
        assert_eq!(err("@c {\n    int größe(void) { return 1; }\n    @export { größe }\n}"), "'größe' is not a valid C identifier");
        // Zig: its keywords and the primitive types a name can't shadow, `u64` and `i7` among them.
        assert_eq!(err("@zig {\n    @import { mean as error } from stats\n    fn f() void {}\n    @export { f }\n}"),
            "'error' is not a valid Zig identifier — rename it with 'as'");
        assert_eq!(err("@zig {\n    @import { i7 } from stats\n    fn f() void {}\n    @export { f }\n}"),
            "'i7' is not a valid Zig identifier — rename it with 'as'");
        assert!(run("@zig {\n    @import { mean, delete, int, i7x as x } from stats\n    fn f() void {}\n    @export { f }\n}").is_ok());
        // Fine: an alias fixes the name; delete is no keyword in C; py blocks take any name.
        assert!(run("@cpp {\n    @import { delete as remove } from stats\n    void f() {}\n    @export { f }\n}").is_ok());
        assert!(run("@c {\n    @import { delete } from stats\n    void f(void) {}\n    @export { f }\n}").is_ok());
        assert_eq!(err("@py {\n    @import { * } from stats\n}"), "@import needs a list of names");
    }

    #[test]
    fn compiled_exports_are_names() {
        // 4.4, 4.5: a quoted item in a compiled block is an error; in py/js/ts blocks it is a name.
        for tag in ["c", "cpp", "cxx", "rust", "rs", "zig"] {
            let d = diag(&format!("@{tag} {{\n    @export {{ f, \"int g(int a)\" }}\n}}"));
            assert_eq!(d.message, "compiled blocks export functions by name", "{tag}");
            assert_eq!(d.hint.as_deref(), Some("export a wrapper function with a plain signature"));
            assert_eq!((d.span.line, d.span.col), (2, 18), "at the string");
        }
        assert_eq!(exported("@c {\n    @export { f, g }\n}"), vec!["f", "g"]);
        assert_eq!(err("@c {\n    @export { f, f }\n}"), "'f' is exported twice");
        for tag in ["py", "js", "ts"] {
            assert_eq!(exported(&format!("@{tag} {{\n    @export {{ \"odd-name\" }}\n}}")), vec!["odd-name"], "{tag}");
        }
    }

    #[test]
    fn mixed_indentation_is_an_error_but_deeper_tabs_are_fine() {
        assert_eq!(err("@py {\n    a = 1\n\tb = 2\n}"), "block indentation mixes tabs and spaces");
        // A no-break space pasted into the indentation, reported at its own line (4.4).
        assert_eq!(err("@py {\n    a = 1\n\u{a0}   b = 2\n}"), "unexpected character U+00A0 (a no-break space) in the block's indentation");
        assert!(run("@py {\n\ta = 1\n\tb = 2\n}").is_ok(), "tabs alone are fine");
        assert!(run("@py {\na = 1\n\x0c\nb = 2\n}").is_ok(), "Python takes a form feed");
        assert_eq!(err("@py {\n    a = 1\n\u{a0}\n    b = 2\n}"), "unexpected character U+00A0 (a no-break space) in the block's indentation");
        let (p, _) = run("@py {\n\tif x:\n\t\ty = 1\n}").unwrap();
        assert_eq!(&*p.body, "if x:\n\ty = 1\n");
        // NBSP is content, not indentation, for a language that takes it, and doesn't panic.
        assert!(run("@js {\n  a\n  \u{a0}b\n}").is_ok());
        assert_eq!(err("@py {\n  a\n  \u{a0}b\n}"), "unexpected character U+00A0 (a no-break space) in the block's indentation");
    }

    #[test]
    fn unit_loc_columns() {
        let (p, _) = run("@py {\n    x = 1\n    y = 2\n}").unwrap();
        assert_eq!(p.loc.col(1, 1), Some(5));
        assert_eq!(p.loc.col(2, 3), Some(7));
        // A worker's column can be anything: past every line is no column, not an overflow.
        assert_eq!(p.loc.col(2, u32::MAX), None);
        assert_eq!(p.loc.col(1, u32::MAX), None);
        // An `@@export` escape loses one `@`; columns after it move back by one (4.4).
        let (p, _) = run("@py {\n    x = 1\n    @@export (1/0)\n}").unwrap();
        assert_eq!(&*p.body, "x = 1\n@export (1/0)\n");
        assert_eq!((p.loc.col(2, 1), p.loc.col(2, 2)), (Some(6), Some(7)), "the kept `@`, then `e`");
    }
}
